//! What the provider and the scrobbling services hear while songs play.

use scrobble::{Account, KeyRefused, Link, Play, Rejected, Secret, Service, Threshold};

use super::*;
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

#[tokio::test]
async fn the_music_of_another_device_goes_on_where_it_is_with_the_songs_after_it() {
    let mut rig = Rig::new();
    let at = Duration::from_secs(60);
    let told = Arc::new(Mutex::new(Vec::new()));
    let teller = told.clone();
    rig.deck.reports.tell_with(Arc::new(move |now| {
        teller.lock().unwrap().push(now);
    }));
    rig.send(Command::Continue {
        slug: "one".into(),
        tracks: songs(&["a", "b", "c"]),
        at,
        began: Some(7_000),
    });
    assert_eq!(rig.deck.position, at);
    let id = rig.deck.current_id();
    rig.event(PlaybackEvent::Playing { id, at });
    let told = told.lock().unwrap();
    let Some(account::Now::Playing(playing)) = told.last() else {
        panic!("{told:?}");
    };
    let next: Vec<_> = playing.next.iter().map(|song| song.name.as_str()).collect();
    assert_eq!((playing.position_ms, next), (60_000, vec!["b", "c"]));
    assert_eq!(playing.began, Some(7_000));
}

#[tokio::test]
async fn the_song_that_comes_back_goes_on_in_its_own_queue() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).reaches(5).send(Command::Pause);
    let at = Duration::from_secs(90);
    rig.send(Command::Continue {
        slug: "one".into(),
        tracks: songs(&["a", "z"]),
        at,
        began: Some(7_000),
    });
    assert_eq!((rig.deck.position, rig.deck.wants_play), (at, true));
    let next = rig.deck.order.upcoming().next().unwrap();
    assert_eq!(next.name, "b");
}
