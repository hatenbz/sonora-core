//! What the provider and the scrobbling services hear while songs play.

use music::connect::{QueuedTrack, Shuffle, Snapshot};
use scrobble::{Account, KeyRefused, Link, Play, Rejected, Secret, Service, Threshold};

use super::*;
use crate::player::handed::Handed;
use crate::reports::{Scrobblers, Target};

/// A service that writes down what it is told. Its answers fail while `down` is set, and it rejects
/// a listen of the song `bad`.
#[derive(Default)]
struct FakeService {
    heard: Calls,
    down: AtomicBool,
}

#[async_trait]
impl Service for FakeService {
    fn id(&self) -> &'static str {
        "fm"
    }
    fn link(&self) -> Link {
        Link::Token
    }
    async fn connect(&self, _: Secret) -> Result<Account> {
        unreachable!()
    }
    async fn now_playing(&self, _: &Account, play: &Play, _: Duration) -> Result<()> {
        self.heard
            .lock()
            .unwrap()
            .push(format!("now {}", play.title));
        Ok(())
    }
    async fn stopped(&self, _: &Account) -> Result<()> {
        self.heard.lock().unwrap().push("stopped".into());
        Ok(())
    }
    fn batch(&self) -> usize {
        10
    }
    async fn scrobble(&self, account: &Account, plays: &[Play]) -> Result<()> {
        if self.down.load(Ordering::Relaxed) {
            anyhow::bail!("error sending request");
        }
        if plays.iter().any(|play| play.title == "bad") {
            return Err(Rejected("no".into()).into());
        }
        let titles: Vec<_> = plays.iter().map(|play| play.title.as_str()).collect();
        self.heard
            .lock()
            .unwrap()
            .push(format!("{} has {}", account.name, titles.join(" ")));
        Ok(())
    }
}

/// The one service, linked and on as a test starts.
pub(super) struct FakeScrobblers {
    service: Arc<FakeService>,
    account: Mutex<Account>,
    on: AtomicBool,
    muted: AtomicBool,
}

impl Default for FakeScrobblers {
    fn default() -> Self {
        let account = Account {
            session: "key".into(),
            name: "me".into(),
            ..Default::default()
        };
        Self {
            service: Arc::default(),
            account: Mutex::new(account),
            on: true.into(),
            muted: false.into(),
        }
    }
}

impl Scrobblers for FakeScrobblers {
    fn targets(&self) -> Vec<Target> {
        vec![Target {
            service: self.service.clone(),
            account: self.account.lock().unwrap().clone(),
            on: self.on.load(Ordering::Relaxed),
        }]
    }
    fn name(&self, _: &'static str) -> &'static str {
        "FM"
    }
    fn scrobbles(&self, _: &str) -> bool {
        !self.muted.load(Ordering::Relaxed)
    }
    fn threshold(&self) -> Threshold {
        Threshold::default()
    }
    fn judged(&self, _: &str, _: &Account, outcome: &Result<()>) -> bool {
        outcome.as_ref().is_err_and(KeyRefused::in_error)
    }
}

/// A song that is long enough to count and says who made it.
fn known(id: &str) -> music::Track {
    music::Track {
        artists: "Somebody".into(),
        ..song(id)
    }
}

impl Rig {
    fn plays_known(&mut self, ids: &[&str], origin: Option<Origin>) -> &mut Self {
        let tracks = ids.iter().map(|id| known(id)).collect();
        self.send(Command::Play {
            slug: "one".into(),
            tracks,
            index: 0,
            origin,
        })
        .sounds()
    }

    /// Makes it as if the current song was heard for this long.
    fn heard_for(&mut self, seconds: u64) -> &mut Self {
        self.deck.streams.credit(Duration::from_secs(seconds));
        self.reaches(seconds)
    }

    /// The same without the starts, which go out beside the other reports in no fixed order.
    async fn states(&self) -> String {
        let reports = self.reports().await;
        reports
            .split(", ")
            .filter(|report| !report.starts_with("Started"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Waits for the tasks that tell others and answers what the provider heard since the last look.
    async fn reports(&self) -> String {
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::mem::take(&mut *self.reports.lock().unwrap()).join(", ")
    }

    async fn scrobbled(&self) -> String {
        tokio::time::sleep(Duration::from_millis(20)).await;
        std::mem::take(&mut *self.scrobblers.service.heard.lock().unwrap()).join(", ")
    }
}

#[tokio::test]
async fn the_provider_hears_of_starts_pauses_seeks_and_the_end() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0);
    assert_eq!(rig.states().await, "Playing a 0");
    rig.reaches(5).send(Command::Pause);
    assert_eq!(rig.reports().await, "Paused a 5");
    rig.send(Command::Resume).sounds();
    assert_eq!(rig.reports().await, "Playing a 0");
    let id = rig.deck.current_id();
    rig.send(Command::Seek(Duration::from_secs(60)));
    rig.event(PlaybackEvent::Seeked {
        id,
        at: Duration::from_secs(60),
    });
    assert_eq!(rig.reports().await, "Playing a 60");
    rig.ends().sounds();
    assert_eq!(rig.states().await, "Stopped a 175, Playing b 0");
}

#[tokio::test]
async fn a_play_from_a_playlist_names_it() {
    let mut rig = Rig::new();
    let list = Origin {
        kind: OriginKind::Playlist,
        id: "pl".into(),
        name: "List".into(),
    };
    rig.plays_known(&["a"], Some(list));
    assert!(rig.reports().await.contains("Started a from pl"));
}

#[tokio::test]
async fn half_a_song_counts_once_and_a_seek_counts_nothing() {
    let mut rig = Rig::new();
    rig.deck.reports.changed();
    rig.plays_known(&["a"], None);
    assert_eq!(rig.scrobbled().await, "now a");
    rig.reports().await;
    rig.reaches(170);
    assert_eq!(
        (rig.reports().await, rig.scrobbled().await),
        (String::new(), String::new())
    );
    rig.heard_for(91);
    assert_eq!(
        (rig.reports().await, rig.scrobbled().await),
        ("Counted a".into(), "me has a".into())
    );
    rig.reaches(92);
    assert_eq!(
        (rig.reports().await, rig.scrobbled().await),
        (String::new(), String::new())
    );
    rig.send(Command::Pause);
    assert_eq!(rig.scrobbled().await, "stopped");
}

#[tokio::test]
async fn an_account_kept_out_of_the_services_still_counts_with_its_provider() {
    let mut rig = Rig::new();
    rig.scrobblers.muted.store(true, Ordering::Relaxed);
    rig.deck.reports.changed();
    rig.plays_known(&["a"], None).heard_for(91);
    assert!(rig.reports().await.ends_with("Counted a"));
    assert_eq!(rig.scrobbled().await, "");
}

#[tokio::test]
async fn a_listen_made_without_a_network_is_sent_later_even_after_a_restart() {
    let mut rig = Rig::new();
    rig.scrobblers.service.down.store(true, Ordering::Relaxed);
    rig.deck.reports.changed();
    rig.plays_known(&["a", "b"], None).heard_for(91);
    rig.send(Command::Next).sounds().heard_for(91);
    assert_eq!(rig.scrobbled().await, "now b");
    rig.deck.reports.settle();
    let mut rig = rig.restart();
    rig.deck.reports.changed();
    assert_eq!(rig.scrobbled().await, "me has a b");
    assert_eq!(rig.deck.reports.waiting("fm"), 0);
}

#[tokio::test]
async fn a_rejected_listen_goes_and_the_others_arrive() {
    let mut rig = Rig::new();
    rig.scrobblers.on.store(false, Ordering::Relaxed);
    rig.deck.reports.changed();
    for title in ["a", "bad", "c"] {
        rig.deck.reports.leave("fm", title);
    }
    assert_eq!(rig.scrobbled().await, "");
    rig.scrobblers.on.store(true, Ordering::Relaxed);
    rig.send(Command::Scrobblers);
    assert_eq!(rig.scrobbled().await, "me has a, me has c");
    assert_eq!(rig.deck.reports.waiting("fm"), 0);
}

#[tokio::test]
async fn unlinking_a_service_drops_what_waits_for_it() {
    let mut rig = Rig::new();
    rig.scrobblers.service.down.store(true, Ordering::Relaxed);
    rig.deck.reports.changed();
    rig.plays_known(&["a"], None).heard_for(91);
    assert_eq!(
        (rig.scrobbled().await, rig.deck.reports.waiting("fm")),
        ("now a".into(), 1)
    );
    *rig.scrobblers.account.lock().unwrap() = Account::default();
    rig.send(Command::Scrobblers);
    assert_eq!(
        (rig.scrobbled().await, rig.deck.reports.waiting("fm")),
        ("stopped".into(), 0)
    );
}

#[tokio::test]
async fn the_history_learns_how_long_each_play_was_heard() {
    let mut rig = Rig::new();
    let history = rig.deck.history.clone();
    history.ask(|store| store.join()).await.unwrap();
    rig.plays_known(&["a", "b", "c"], None).heard_for(150);
    rig.ends().sounds().heard_for(5).send(Command::Next);
    let told = history.ask(|store| store.outgoing()).await;
    let told = told.unwrap().unwrap().asked.history.plays;
    let plays: Vec<_> = told
        .iter()
        .map(|play| {
            let heard = play.heard_ms.map(|heard| heard / 1_000);
            (play.song.name.as_str(), heard, play.counted)
        })
        .collect();
    assert_eq!(plays, [("a", Some(150), true), ("b", Some(5), false)]);
}

/// The song `ids` begins with comes back from another device with the songs after it, where its play `began`.
fn comes_back(ids: &[&str], began: i64) -> Command {
    paused_or_not(ids, began, true)
}

fn paused_or_not(ids: &[&str], began: i64, playing: bool) -> Command {
    let row = |id: &&str| QueuedTrack::new((*id).to_owned(), false);
    let known = ids.iter().map(|id| ((*id).to_owned(), song(id)));
    Command::Receive(Box::new(Handed {
        slug: "one".into(),
        state: Arc::new(Snapshot {
            track: ids.first().map(row),
            upcoming: ids[1..].iter().map(row).collect(),
            playing,
            position: Duration::from_secs(90),
            duration: Duration::from_secs(180),
            ..Snapshot::default()
        }),
        songs: known.collect(),
        began: Some(began),
        takes: true,
    }))
}

#[tokio::test]
async fn songs_removed_from_the_end_on_another_device_stay_removed() {
    let mut rig = Rig::new();
    let own: Vec<String> = (0..100).map(|id| id.to_string()).collect();
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    rig.send(Command::Play {
        slug: "one".into(),
        tracks: songs(&own),
        index: 0,
        origin: None,
    });
    rig.send(comes_back(&own[..90], 7_000));
    assert_eq!(rig.upcoming(), own[1..90].join(" "));
}

#[tokio::test]
async fn a_song_that_loaded_again_is_told_where_it_is() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).reaches(30);
    assert_eq!(rig.states().await, "Playing a 0");
    let id = rig.deck.current_id();
    let at = Duration::from_secs(30);
    rig.event(PlaybackEvent::Loading { id: id.clone(), at });
    rig.event(PlaybackEvent::Playing { id, at });
    assert_eq!(rig.states().await, "Playing a 30");
}

#[tokio::test]
async fn the_music_of_another_device_goes_on_as_the_play_it_was() {
    let mut rig = Rig::new();
    let at = Duration::from_secs(90);
    rig.send(comes_back(&["a", "b", "c"], 7_000));
    let id = rig.deck.current_id();
    rig.event(PlaybackEvent::Playing { id, at });
    assert_eq!((rig.deck.position, rig.upcoming()), (at, "b c".into()));
    assert_eq!(rig.deck.made.as_ref().unwrap().at, 7_000);
}

#[tokio::test]
async fn the_song_that_comes_back_goes_on_with_the_queue_it_has_by_now() {
    let mut rig = Rig::new();
    let own: Vec<String> = (0..60).map(|id| id.to_string()).collect();
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    rig.album(&own, 0).reaches(5).send(Command::Pause);
    let whole = rig.upcoming();
    let began = rig.deck.made.as_ref().unwrap().at;
    rig.calls();
    // only the next songs are told, so the queue here knows more
    let Command::Receive(mut handed) = comes_back(&own[..51], began) else {
        unreachable!()
    };
    Arc::make_mut(&mut handed.state).shuffle = Some(Shuffle::Off);
    rig.send(Command::Receive(handed));
    assert_eq!(rig.deck.position, Duration::from_secs(90));
    assert!(rig.deck.wants_play);
    assert_eq!(rig.upcoming(), whole);
    // a queue that was told whole and changed there is the one that counts
    rig.send(Command::Pause)
        .send(comes_back(&["0", "z", "1"], began));
    assert_eq!((rig.current(), rig.upcoming()), ("0".into(), "z 1".into()));
    assert!(rig.deck.wants_play);
    assert!(!rig.calls().contains("load"), "it was loaded already");
}

#[tokio::test]
async fn what_the_other_device_paused_waits_here_where_it_was() {
    let at = Duration::from_secs(90);
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).send(Command::Pause);
    let handle = rig.handle();
    rig.calls();
    let shown = handle.tap(paused_or_not(&["c", "d"], 7_000, false));
    assert_eq!((shown.status, shown.position_ms), (Status::Paused, 90_000));
    rig.send(paused_or_not(&["c", "d"], 7_000, false));
    let stands = |rig: &Rig| (rig.current(), rig.upcoming(), rig.deck.status);
    assert_eq!(stands(&rig), ("c".into(), "d".into(), Status::Paused));
    assert_eq!((rig.deck.position, rig.deck.wants_play), (at, false));
    assert!(!rig.calls().contains("load"));
    // play goes on from there, as the play it was
    rig.send(Command::Resume);
    let id = rig.deck.current_id();
    rig.event(PlaybackEvent::Playing { id, at });
    assert_eq!((rig.deck.position, rig.deck.status), (at, Status::Playing));
    assert_eq!(rig.deck.made.as_ref().unwrap().at, 7_000);

    rig.reaches(100).send(Command::Pause);
    rig.send(paused_or_not(&["c", "e"], 7_000, false));
    assert_eq!(stands(&rig), ("c".into(), "e".into(), Status::Paused));
    assert_eq!((rig.deck.position, rig.deck.wants_play), (at, false));
}

#[tokio::test]
async fn a_song_played_anew_on_the_other_device_comes_back_as_that_play() {
    let mut rig = Rig::new();
    rig.plays_known(&["a"], None).heard_for(91);
    let first = rig.deck.made.as_ref().unwrap().at;
    assert!(rig.deck.made.as_ref().unwrap().counted);
    let made = |rig: &Rig| {
        let made = rig.deck.made.as_ref().unwrap();
        (made.at, made.counted)
    };
    // the play that was here before goes on
    rig.send(Command::Pause).send(comes_back(&["a"], first));
    rig.sounds();
    assert_eq!(made(&rig), (first, true));
    rig.send(Command::Pause).send(comes_back(&["a"], 7_000));
    rig.sounds();
    assert_eq!(made(&rig), (7_000, false));
}

#[tokio::test]
async fn a_shuffled_queue_comes_back_in_the_order_it_was_told_in() {
    let own: Vec<String> = (0..30).map(|id| id.to_string()).collect();
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    let mut rig = Rig::new();
    rig.send(Command::Shuffle(true)).album(&own, 0);
    rig.send(Command::Pause);
    let before = rig.upcoming();
    // the listener added a song on the other device, to play next
    let next: Vec<&str> = std::iter::once("q").chain(before.split(' ')).collect();
    let told: Vec<&str> = std::iter::once("0").chain(next.iter().copied()).collect();
    rig.send(comes_back(&told, 7_000));
    assert_eq!(
        (rig.current(), rig.upcoming()),
        ("0".into(), next.join(" "))
    );
    assert!(rig.deck.order.shuffle());
    // songs that are not in the queue any more do not come back with its own order
    rig.send(comes_back(&["0", "r", "q"], 7_000));
    rig.send(Command::Shuffle(false));
    assert_eq!(rig.upcoming(), "r q");
}

#[tokio::test]
async fn a_song_that_was_the_last_one_here_goes_on_as_the_play_of_the_other_device() {
    let mut rig = Rig::new();
    rig.album(&["a"], 0).ends();
    assert!(rig.deck.made.is_none());
    rig.send(comes_back(&["a"], 7_000));
    let (id, at) = (rig.deck.current_id(), Duration::from_secs(90));
    rig.event(PlaybackEvent::Playing { id, at });
    assert_eq!(rig.deck.made.as_ref().unwrap().at, 7_000);
}
