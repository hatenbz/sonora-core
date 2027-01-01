//! The open connection to the account, over which it tells at once what other devices do.

use std::collections::{BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};
use reqwest::header::CACHE_CONTROL;
use reqwest::{Method, StatusCode};
use tokio::sync::Notify;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::time::{Instant, sleep, timeout};
use wire::{Device, Elsewhere, Order, Ordered};

use crate::connect::About;
use crate::{Member, PATIENCE, Refusal, http, send, signed};

/// How long the server may stay silent before the connection counts as broken. It sends something
/// every twenty seconds.
const SILENCE: Duration = Duration::from_secs(50);
/// How often the server sends something to a device that rests. Every pulse wakes the radio of a phone. Cloudflare ends a
/// connection that is silent for about two minutes, so it cannot be much longer.
const REST: Duration = Duration::from_secs(90);
/// How long the first try to connect anew waits. Every further one waits twice as long.
const SOON: Duration = Duration::from_secs(1);
/// The longest wait before a try, which is also how often a server without open connections is asked.
const EVERY: Duration = Duration::from_secs(60);
/// The longest wait before a try with a server that has open connections. It is soon back when it was restarted,
/// and until then the listener's devices are out of each other's sight.
const NEAR: Duration = Duration::from_secs(8);
/// How long a connection has to last before the next one is opened soon again. One that ends at once
/// would otherwise be opened every second, with a sync each time.
const LASTING: Duration = Duration::from_secs(10);
/// How long the connection may be gone before the other devices count as gone too. A server that is
/// restarted is back by then, and the music on another device plays on in the meantime.
const GONE: Duration = Duration::from_secs(30);
/// A connection may stay open for as long as it likes.
const FOREVER: Duration = Duration::from_secs(365 * 24 * 60 * 60);
/// The longest event that is read, in bytes.
const LONGEST: usize = 1 << 20;

/// What the account tells of.
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    /// The connection is there. The history may have changed before it was, and the account may have
    /// forgotten what plays here.
    Open,
    /// The history may hold other plays by now, so it is time to sync.
    History,
    /// What another device plays or paused, or that there is nothing to go on with.
    Elsewhere(Option<Box<Elsewhere>>),
    /// Another device goes on with the music, so this one pauses.
    Taken,
    /// The other devices that are connected and take orders.
    Devices(Vec<Device>),
    /// Another device has this one do something.
    Order(Box<Order>),
    /// The friends, what they asked or an invitation of theirs changed.
    Friends,
    /// A friend plays something else.
    Activity,
}

/// Tells the news of the account for as long as `member` is signed in on this `kind` of device, and comes back once
/// the device was signed out from elsewhere. Without `remote` the device takes no part in Sonora Remote: the others
/// neither see it nor what it plays, and it only hears of the history and of friends. A device that `rests` hears of
/// everything as soon, but finds out later that the connection broke. To switch either, drop this and follow anew. A
/// connection that breaks is opened anew. So is one that stands, or a try to open one, at once when `hurry` is
/// notified, since it may lead through a network that is gone. [`reconnect`](crate::reconnect) goes first then.
/// Without a connection the history is synced every minute.
pub async fn follow(
    member: &Member,
    kind: &str,
    remote: bool,
    rests: bool,
    hurry: &Notify,
    mut tell: impl FnMut(News),
) {
    let mut wait = SOON;
    let mut there = Instant::now();
    let mut said = None;
    loop {
        // a call from before this connection is not about it
        tokio::select! {
            biased;
            () = hurry.notified() => {}
            () = std::future::ready(()) => {}
        }
        let mut opened = None;
        let connection = listen(member, kind, remote, rests, |news| {
            opened.get_or_insert_with(Instant::now);
            tell(news);
        });
        let ended = tokio::select! {
            ended = connection => Some(ended),
            () = hurry.notified() => None,
        };
        if opened.is_some() {
            there = Instant::now();
        }
        match ended {
            None => {
                wait = SOON;
                continue;
            }
            Some(Err(error)) if Refusal::of(&error) == Some(Refusal::SignedOut) => return,
            Some(Err(error)) => {
                // a server that refuses every try is told of once
                let why = format!("{error:#}");
                if opened.is_some() || said.as_ref() != Some(&why) {
                    log::info!("account: the connection ended: {why}");
                }
                said = Some(why);
            }
            Some(Ok(())) => {}
        }
        if opened.is_none() {
            tell(News::History);
        }
        wait = match opened.is_some_and(|since: Instant| since.elapsed() >= LASTING) {
            true => SOON,
            false if is_old(&member.server) => (wait * 2).min(EVERY),
            false => (wait * 2).min(NEAR),
        };
        let waited = async {
            // one pause, in which the devices count as gone only from the moment the gap got too long
            let left = GONE.saturating_sub(there.elapsed());
            sleep(left.min(wait)).await;
            if left <= wait {
                // in this order, since a device that is out of reach may well play on
                tell(News::Devices(Vec::new()));
                tell(News::Elsewhere(None));
            }
            sleep(wait.saturating_sub(left)).await;
        };
        tokio::select! {
            () = waited => {}
            () = hurry.notified() => wait = SOON,
        }
    }
}

/// Opens one connection and tells its news until it ends. Without `remote` nothing plays elsewhere and no other device is
/// there, whatever an older server tells.
async fn listen(
    member: &Member,
    kind: &str,
    remote: bool,
    rests: bool,
    mut tell: impl FnMut(News),
) -> Result<()> {
    let pulse = rests.then_some(REST);
    let silence = pulse.map_or(SILENCE, |pulse| pulse + SILENCE);
    let asked = http()
        .get(format!("{}/api/live", member.server))
        .bearer_auth(&member.token)
        .query(&[("kind", kind)])
        .query(&[("remote", remote)])
        .query(&[("pulse", pulse.map(|pulse| pulse.as_secs()))])
        // a proxy that compresses the events may hold them back until the connection ends
        .header(CACHE_CONTROL, "no-transform")
        .timeout(FOREVER);
    let asked = send(asked, |status| {
        note(&member.server, status != StatusCode::NOT_FOUND);
        (status == StatusCode::UNAUTHORIZED).then_some(Refusal::SignedOut)
    });
    let mut answer = timeout(PATIENCE, asked)
        .await
        .context("the server does not answer")??;
    note(&member.server, true);
    log::info!(
        "account: connected, with sonora remote {}",
        if remote { "on" } else { "off" }
    );
    tell(News::Open);
    let mut events = Events::default();
    loop {
        let bytes = timeout(silence, answer.chunk())
            .await
            .context("the server went silent")?
            .context("the connection broke")?;
        let Some(bytes) = bytes else {
            return Ok(());
        };
        for (name, data) in events.read(&bytes)? {
            match name.as_str() {
                "history" => tell(News::History),
                "taken" | "order" if !remote => {}
                "taken" => tell(News::Taken),
                "friends" => tell(News::Friends),
                "activity" => tell(News::Activity),
                "playing" => {
                    let elsewhere: Option<Box<Elsewhere>> =
                        serde_json::from_str(&data).context("cannot read what plays elsewhere")?;
                    tell(News::Elsewhere(elsewhere.filter(|_| remote)));
                }
                "devices" => {
                    let mut devices: Vec<Device> =
                        serde_json::from_str(&data).context("cannot read the other devices")?;
                    devices.retain(|_| remote);
                    log::info!("account: {} other devices are connected", devices.len());
                    tell(News::Devices(devices));
                }
                "order" => match serde_json::from_str(&data) {
                    Ok(order) => tell(News::Order(Box::new(order))),
                    Err(error) => log::warn!("account: cannot read an order: {error}"),
                },
                _ => {}
            }
        }
    }
}

/// The servers that turned out to be from before devices could see each other.
static OLD: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Keeps whether `server` has open connections at all.
fn note(server: &str, connects: bool) {
    let mut old = OLD.lock().unwrap_or_else(PoisonError::into_inner);
    match connects {
        true => old.remove(server),
        false => old.insert(server.to_owned()),
    };
}

/// Whether `server` is too old to know of paused songs, as far as the last try to connect told.
pub(crate) fn is_old(server: &str) -> bool {
    let old = OLD.lock().unwrap_or_else(PoisonError::into_inner);
    old.contains(server)
}

/// Passes `orders` on one after another, each to the device it names, until the sender is gone. Of the steps
/// of a slider only the last one goes out when they pile up. `failed` hears of a device that an order did not
/// reach.
pub async fn pass_orders(
    mut orders: UnboundedReceiver<(i64, Order)>,
    member: impl Fn() -> Option<Arc<Member>>,
    mut failed: impl FnMut(i64),
) {
    let mut waiting = VecDeque::new();
    loop {
        if waiting.is_empty() {
            match orders.recv().await {
                Some(asked) => waiting.push_back(asked),
                None => return,
            }
        }
        while let Ok(asked) = orders.try_recv() {
            waiting.push_back(asked);
        }
        let Some((to, asked)) = waiting.pop_front() else {
            continue;
        };
        if waiting
            .front()
            .is_some_and(|(next, later)| *next == to && replaces(later, &asked))
        {
            continue;
        }
        let Some(member) = member() else {
            continue;
        };
        if let Err(error) = order(&member, to, asked).await {
            log::warn!("account: cannot reach the other device: {error:#}");
            failed(to);
        }
    }
}

/// Whether nothing of `before` is left to do once `later` is done.
fn replaces(later: &Order, before: &Order) -> bool {
    matches!(
        (later, before),
        (Order::Volume { .. }, Order::Volume { .. }) | (Order::Seek { .. }, Order::Seek { .. })
    )
}

/// Has the device `to` do something. It fails with [`Refusal::Away`] when that device is not connected
/// any more.
pub async fn order(member: &Member, to: i64, order: Order) -> Result<()> {
    let ordered = Ordered { to, order };
    let request = http()
        .post(format!("{}/api/playing/order", member.server))
        .bearer_auth(&member.token)
        .json(&ordered);
    send(request, |status| match status {
        StatusCode::UNAUTHORIZED => Some(Refusal::SignedOut),
        StatusCode::NOT_FOUND => Some(Refusal::Away),
        _ => None,
    })
    .await?;
    Ok(())
}

/// Tells the listener's other devices about this one, which has to be connected. The account forgets it with
/// the connection.
pub async fn introduce(member: &Member, about: &About) -> Result<()> {
    signed(member, Method::PUT, "/api/live", |request| {
        request.json(about)
    })
    .await?;
    Ok(())
}

/// Has every other device of the listener pause, since this one goes on with their music.
pub async fn take(member: &Member) -> Result<()> {
    signed(member, Method::POST, "/api/playing/take", |request| request).await?;
    Ok(())
}

/// Reads server-sent events out of the pieces they arrive in.
#[derive(Default)]
struct Events {
    /// What came after the last whole event.
    rest: Vec<u8>,
}

impl Events {
    /// The names and data of the events that `bytes` complete.
    fn read(&mut self, bytes: &[u8]) -> Result<Vec<(String, String)>> {
        self.rest.extend_from_slice(bytes);
        let mut events = Vec::new();
        while let Some(end) = self.rest.windows(2).position(|pair| pair == b"\n\n") {
            let event: Vec<u8> = self.rest.drain(..end + 2).collect();
            let event = String::from_utf8_lossy(&event);
            let field = |name: &str| {
                let value = event.lines().find_map(|line| line.strip_prefix(name))?;
                Some(value.trim_start().to_owned())
            };
            if let (Some(name), Some(data)) = (field("event:"), field("data:")) {
                events.push((name, data));
            }
        }
        if self.rest.len() > LONGEST {
            bail!("an event is too long");
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    /// A server that waits for the test to answer its connections, and somebody signed in there.
    async fn server() -> (TcpListener, Member) {
        rustls::crypto::ring::default_provider()
            .install_default()
            .ok();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let member = Member {
            server: format!("http://{}", listener.local_addr().unwrap()),
            token: "token".into(),
            name: "ada".into(),
            email: "ada@example.com".into(),
            face: None,
        };
        (listener, member)
    }

    /// Answers the next request with `answer` and leaves the connection open.
    async fn answer(listener: &TcpListener, answer: &str) -> TcpStream {
        let (mut stream, _) = listener.accept().await.unwrap();
        assert!(stream.read(&mut [0; 4096]).await.unwrap() > 0);
        stream.write_all(answer.as_bytes()).await.unwrap();
        stream
    }

    #[tokio::test]
    async fn a_network_that_changed_has_a_standing_connection_opened_again() {
        const LIVE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (listener, member) = server().await;
        let (hurry, opened) = (Notify::new(), Notify::new());
        // from before the first connection, which it does not break
        hurry.notify_one();
        let following = follow(&member, "phone", true, false, &hurry, |news| {
            if news == News::Open {
                opened.notify_one();
            }
        });
        let serving = async {
            let first = answer(&listener, LIVE).await;
            opened.notified().await;
            let early = timeout(Duration::from_millis(200), listener.accept()).await;
            assert!(early.is_err(), "the first connection was given up");
            hurry.notify_one();
            let second = timeout(Duration::from_secs(10), answer(&listener, LIVE)).await;
            assert!(second.is_ok(), "the old connection was held on to");
            drop(first);
        };
        tokio::select! {
            () = following => panic!("nobody was signed out"),
            () = serving => {}
        }
    }

    #[tokio::test]
    async fn proxies_are_asked_to_leave_the_events_as_they_are() {
        let (listener, member) = server().await;
        let serving = async {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = Vec::new();
            while !asked.ends_with(b"\r\n\r\n") {
                assert!(stream.read_buf(&mut asked).await.unwrap() > 0);
            }
            String::from_utf8(asked).unwrap().to_lowercase()
        };
        let (_, asked) = tokio::join!(listen(&member, "phone", true, false, |_| {}), serving);
        assert!(asked.contains("\r\ncache-control: no-transform\r\n"));
    }

    #[tokio::test]
    async fn a_device_without_sonora_remote_only_hears_of_the_history_and_friends() {
        let events = [
            ("devices", r#"[{"id":1,"name":"Desk","kind":"computer"}]"#),
            ("order", r#"{"do":"pause"}"#),
            ("taken", "{}"),
            ("history", "{}"),
            ("activity", "{}"),
        ]
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .concat();
        let live =
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n";
        for (remote, count) in [(true, 6), (false, 4)] {
            let (listener, member) = server().await;
            let mut heard = Vec::new();
            let serving = async { drop(answer(&listener, &format!("{live}{events}")).await) };
            let (ended, ()) = tokio::join!(
                listen(&member, "phone", remote, false, |news| heard.push(news)),
                serving
            );
            ended.unwrap();
            assert_eq!(heard.len(), count, "{heard:?}");
            assert_eq!(heard.contains(&News::Devices(Vec::new())), !remote);
        }
    }

    #[tokio::test]
    async fn a_new_network_gets_a_new_connection_for_every_request() {
        const DONE: &str = "HTTP/1.1 204 No Content\r\n\r\n";
        let (listener, member) = server().await;
        let (taken, _old) = tokio::join!(take(&member), answer(&listener, DONE));
        taken.unwrap();
        crate::reconnect();
        // nobody answers on the old connection, which is still open
        let again = async { tokio::join!(take(&member), answer(&listener, DONE)).0 };
        let again = timeout(Duration::from_secs(10), again).await;
        assert!(again.is_ok_and(|taken| taken.is_ok()));
    }

    #[tokio::test]
    async fn only_a_long_gap_leaves_no_device_to_rely_on() {
        const LIVE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (listener, member) = server().await;
        let (hurry, opened, told) = (Notify::new(), Notify::new(), Notify::new());
        let mut gone = false;
        let following = follow(&member, "phone", true, false, &hurry, |news| match news {
            News::Open => opened.notify_one(),
            News::Devices(devices) => gone = devices.is_empty(),
            News::Elsewhere(None) => {
                assert!(gone, "a device that is out of reach counts as silent");
                told.notify_one();
            }
            _ => {}
        });
        let serving = async {
            drop(answer(&listener, LIVE).await);
            opened.notified().await;
            // from here on every try fails
            drop(listener);
            tokio::time::pause();
            let broke = Instant::now();
            told.notified().await;
            broke.elapsed()
        };
        let gap = tokio::select! {
            () = following => panic!("nobody was signed out"),
            gap = serving => gap,
        };
        let expected = GONE - SOON..GONE + SOON;
        assert!(expected.contains(&gap), "gone after {gap:?}");
    }

    #[tokio::test]
    async fn a_server_that_just_went_away_is_asked_with_pauses() {
        const LIVE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (listener, member) = server().await;
        let (hurry, opened) = (Notify::new(), Notify::new());
        let tries = Cell::new(0);
        let following = follow(&member, "phone", true, false, &hurry, |news| match news {
            News::Open => opened.notify_one(),
            // told after every try that failed
            News::History => tries.set(tries.get() + 1),
            _ => {}
        });
        let serving = async {
            drop(answer(&listener, LIVE).await);
            opened.notified().await;
            drop(listener);
            sleep(Duration::from_secs(5)).await;
        };
        tokio::select! {
            () = following => panic!("nobody was signed out"),
            () = serving => {}
        }
        let tries = tries.get();
        assert!((1..=3).contains(&tries), "{tries} tries in five seconds");
    }

    #[tokio::test]
    async fn a_short_gap_goes_unnoticed_and_a_new_network_ends_it_at_once() {
        const LIVE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (listener, member) = server().await;
        let address = listener.local_addr().unwrap();
        let (hurry, opened, tried) = (Notify::new(), Notify::new(), Notify::new());
        let following = follow(&member, "phone", true, false, &hurry, |news| match news {
            News::Open => opened.notify_one(),
            News::History => tried.notify_one(),
            news => panic!("told of a short gap: {news:?}"),
        });
        let serving = async {
            drop(answer(&listener, LIVE).await);
            opened.notified().await;
            drop(listener);
            tokio::time::pause();
            let broke = Instant::now();
            while broke.elapsed() < GONE / 2 {
                tried.notified().await;
            }
            assert!(broke.elapsed() < GONE, "the gap was not short");
            // the pause after this try has only begun
            let listener = TcpListener::bind(address).await.unwrap();
            tokio::time::resume();
            let returned = Instant::now();
            hurry.notify_one();
            let _stream = answer(&listener, LIVE).await;
            opened.notified().await;
            assert!(returned.elapsed() < SOON, "a pause was waited out");
        };
        tokio::select! {
            () = following => panic!("nobody was signed out"),
            () = serving => {}
        }
    }

    #[tokio::test]
    async fn a_server_that_is_down_for_long_is_still_asked_often() {
        const LIVE: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n";
        let (listener, member) = server().await;
        let (hurry, opened, tried) = (Notify::new(), Notify::new(), Notify::new());
        let following = follow(&member, "phone", true, false, &hurry, |news| match news {
            News::Open => opened.notify_one(),
            // told after every try that failed
            News::History => tried.notify_one(),
            _ => {}
        });
        let serving = async {
            drop(answer(&listener, LIVE).await);
            opened.notified().await;
            drop(listener);
            tokio::time::pause();
            for _ in 0..12 {
                let last = Instant::now();
                tried.notified().await;
                let waited = last.elapsed();
                assert!(waited <= NEAR + SOON, "asked again after {waited:?}");
            }
        };
        tokio::select! {
            () = following => panic!("nobody was signed out"),
            () = serving => {}
        }
    }

    #[tokio::test]
    async fn a_server_without_open_connections_is_known_as_an_old_one() {
        let (listener, member) = server().await;
        let missing = "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n";
        let (ended, _stream) = tokio::join!(
            listen(&member, "phone", true, false, |_| {}),
            answer(&listener, missing)
        );
        assert!(ended.is_err() && is_old(&member.server));
    }

    #[test]
    fn events_are_read_from_any_pieces() {
        let sent = ": \n\nevent: playing\ndata: null\n\nevent: history\ndata: {}\n\n";
        let whole = [("playing", "null"), ("history", "{}")]
            .map(|(name, data)| (name.to_owned(), data.to_owned()));
        for size in [1, 7, sent.len()] {
            let mut events = Events::default();
            let read: Vec<_> = sent
                .as_bytes()
                .chunks(size)
                .flat_map(|bytes| events.read(bytes).unwrap())
                .collect();
            assert_eq!(read, whole, "in pieces of {size}");
        }
    }
}
