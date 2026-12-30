//! One session for all of the listener's devices, whichever of them plays.

use account::connect::About;
use account::place::Refused;
use account::{Device, Order as Asked, SessionAsk};
use futures::{SinkExt as _, StreamExt as _};
use rooms::seat::Seat;
use rooms::wire::Reason;
use serde_json::{Value, json};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async};

use super::far::{DESK, Phone, device, login, passed, plays};
use super::listening::{now, state};
use super::*;
use crate::player::far::Errand;
use crate::player::listening::Ask;

type Socket = WebSocketStream<TcpStream>;

/// The place in a session on the server at `address`, as the desk tells of it.
fn seat(address: &str, turn: u64) -> Seat {
    serde_json::from_value(json!({
        "ticket": { "server": address, "token": "a".repeat(32), "turn": turn },
        "room": {
            "code": "123456", "provider": "one", "needs": [], "you": "desk",
            "members": [
                { "id": "other", "name": "Ben", "host": false },
                { "id": "desk", "name": "Ada", "host": true },
            ],
        },
    }))
    .unwrap()
}

/// The desk with what else it tells of itself.
fn desk(told: impl FnOnce(&mut About)) -> Device {
    let mut desk = device(DESK, "desk", vec![login()], false);
    let mut about: About = passed(desk.about.as_ref().unwrap());
    told(&mut about);
    desk.about = Some(serde_json::to_value(about).unwrap());
    desk
}

fn sits(seat: Seat) -> Vec<Device> {
    vec![desk(|about| about.seat = Some(seat))]
}

/// The next thing the phone asks of the server besides the time.
async fn asked(phone: &mut Phone, socket: &mut Socket) -> Value {
    loop {
        let message = tokio::select! {
            command = phone.rig.incoming.recv() => {
                phone.rig.deck.take(command.unwrap());
                continue;
            }
            message = socket.next() => message,
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("nothing was asked"),
        };
        let message = message.expect("the phone hung up").unwrap();
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        match request["type"].as_str().unwrap() {
            "ping" => {
                let pong = json!({ "type": "pong", "t": request["t"], "now": now() });
                tell(socket, pong).await;
            }
            _ => return request,
        }
    }
}

async fn tell(socket: &mut Socket, reply: Value) {
    let reply = Message::Text(reply.to_string().into());
    socket.send(reply).await.unwrap();
}

/// Everything the phone asks within a moment.
async fn all_asked(phone: &mut Phone, socket: &mut Socket) -> Vec<Value> {
    let mut all = Vec::new();
    let moment = Duration::from_millis(400);
    while let Ok(request) = tokio::time::timeout(moment, asked(phone, socket)).await {
        all.push(request);
    }
    all
}

fn session(phone: &Phone) -> SharedSession {
    match phone.rig.told.sessions.lock().unwrap().last() {
        Some(Together::Here { session }) => session.clone(),
        other => panic!("in no session: {other:?}"),
    }
}

fn together(phone: &Phone) -> Option<Together> {
    phone.rig.told.sessions.lock().unwrap().last().cloned()
}

fn told_seat(phone: &Phone) -> Option<Seat> {
    phone.outbox.about.borrow().seat.clone()
}

#[tokio::test]
async fn the_session_comes_here_with_the_music_and_leaves_with_it() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("ws://{}/ws", server.local_addr().unwrap());
    let mut phone = Phone::new().await;
    phone.rig.deck.accounts.show(Some("one".into()));
    phone.stage.found(plays(&["a", "b"], 0, true));
    phone.stage.connected(sits(seat(&address, 0)));
    let shown = session(&phone);
    assert!(shown.hosting && !shown.reconnecting);
    assert_eq!(shown.code, "123456");
    assert!(told_seat(&phone).is_none());

    phone.handle.choose(None);
    assert_eq!(phone.sent(), [Errand::Take]);
    phone.stage.took();
    let accept = async {
        accept_async(server.accept().await.unwrap().0)
            .await
            .unwrap()
    };
    let mut accept = Box::pin(accept);
    let mut socket = loop {
        tokio::select! {
            command = phone.rig.incoming.recv() => { phone.rig.deck.take(command.unwrap()); }
            socket = &mut accept => break socket,
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("the phone never connected"),
        }
    };
    let join = asked(&mut phone, &mut socket).await;
    assert_eq!(
        (&join["type"], &join["code"]),
        (&json!("join"), &json!("123456"))
    );
    assert_eq!(join["token"], "a".repeat(32));
    assert!(join.get("was").is_none());
    assert!(session(&phone).reconnecting);
    phone.rig.sounds();
    tell(
        &mut socket,
        json!({
            "type": "joined", "code": "123456", "provider": "one", "needs": [], "you": "phone",
            "members": [{ "id": "phone", "name": "Ada", "host": true, "provider": "one" }],
            "state": state("a", &["b"], true, 60_000), "now": now(),
        }),
    )
    .await;
    // the music came with the session, so there is nothing to tell it
    assert_eq!(
        all_asked(&mut phone, &mut socket).await,
        Vec::<Value>::new()
    );
    assert!(phone.rig.deck.wants_play && !session(&phone).reconnecting);
    assert_eq!(told_seat(&phone).unwrap().ticket.turn, 1);

    // the desk goes on with the music
    phone.stage.taken();
    phone.stage.found(plays(&["a", "b"], 0, true));
    assert_eq!(
        all_asked(&mut phone, &mut socket).await,
        Vec::<Value>::new()
    );
    assert!(!phone.rig.deck.wants_play);
    tell(&mut socket, json!({ "type": "error", "reason": "moved" })).await;
    phone.settle().await;
    assert!(told_seat(&phone).is_none());
    assert_eq!(session(&phone).code, "123456");
    phone.stage.connected(sits(seat(&address, 2)));
    assert!(!session(&phone).reconnecting);
    phone.stage.connected(vec![desk(|_| {})]);
    assert_eq!(together(&phone), Some(Together::Apart));
    assert!(phone.rig.told.session_notices.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_device_with_the_music_starts_and_leaves_the_session() {
    let mut phone = Phone::new().await;
    phone.stage.found(plays(&["a"], 0, true));
    phone.handle.send(Command::Session(Ask::Start));
    let (to, Asked::Session { ask, id }) = phone.order() else {
        panic!("no session was asked for")
    };
    assert_eq!((to, ask), (DESK, SessionAsk::Start));
    assert_eq!(together(&phone), Some(Together::Joining));
    let refused = Refused {
        id,
        reason: Reason::TooMany,
        provider: None,
    };
    phone
        .stage
        .connected(vec![desk(|about| about.refused = Some(refused))]);
    assert_eq!(together(&phone), Some(Together::Apart));
    let notices = std::mem::take(&mut *phone.rig.told.session_notices.lock().unwrap());
    assert_eq!(notices, [SessionNotice::TooManySessions]);

    let there = sits(seat("wss://sessions.example/ws", 0));
    phone.stage.connected(there.clone());
    phone.handle.send(Command::Session(Ask::Leave));
    assert!(matches!(
        phone.order(),
        (
            DESK,
            Asked::Session {
                ask: SessionAsk::Leave,
                ..
            }
        )
    ));
    // the desk has yet to hear of it
    phone.stage.connected(there);
    assert_eq!(together(&phone), Some(Together::Apart));
}

#[tokio::test]
async fn the_phone_says_why_it_could_not_join_for_another_device() {
    let mut phone = Phone::new().await;
    phone.rig.deck.accounts.show(None);
    phone.handle.obey(Asked::Session {
        ask: SessionAsk::Start,
        id: "ask".into(),
    });
    phone.settle().await;
    let refused = phone.outbox.about.borrow().refused.clone().unwrap();
    assert_eq!(
        (refused.id.as_str(), refused.reason),
        ("ask", Reason::Invalid)
    );
    assert!(phone.rig.told.session_notices.lock().unwrap().is_empty());
}
