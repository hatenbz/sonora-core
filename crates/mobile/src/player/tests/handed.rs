//! What another device of the listener asks of the player of the phone, as that device writes it.

use account::connect::jump;
use account::{Order as Asked, Spot};
use music::connect::{Repeat as Repeats, Shuffle, Snapshot};

use super::far::{Phone, from_album, queues, start, wired};
use super::*;

/// What the desk reads as the uid of the coming song `id` of the phone.
fn uid(phone: &Phone, id: &str) -> String {
    let there = phone.told().unwrap();
    let mut rows = there.state.tracks();
    rows.find(|row| row.id == id).unwrap().uid.clone()
}

#[tokio::test]
async fn a_player_that_is_handed_over_goes_on_as_it_was() {
    let mut phone = Phone::new().await;
    let state = Snapshot {
        shuffle: Some(Shuffle::Smart),
        repeat: Some(Repeats::All),
        ..from_album(&["c", "a", "d"], 1)
    };
    phone.handle.obey(start(state));
    phone.settle().await;
    phone.rig.sounds();
    assert_eq!(
        (phone.rig.past(), phone.rig.current()),
        ("c".into(), "a".into())
    );
    let there = phone.told().unwrap();
    assert!(there.state.playing);
    assert!(there.state.position >= Duration::from_secs(60) || phone.rig.deck.position.is_zero());
    assert_eq!(there.state.shuffle, Some(Shuffle::Smart));
    assert_eq!(there.state.repeat, Some(Repeats::All));
    assert_eq!(there.began, Some(7_000));
    // the rest of the album follows what was told
    let upcoming = phone.rig.upcoming();
    assert!(upcoming.starts_with('d'), "{upcoming}");
}

/// No device tells the covers of a listener's own server, so the phone asks that server for them. They stay when
/// the songs played before, which it is not told of, are read after them.
#[tokio::test]
async fn songs_that_are_handed_over_get_their_covers_here() {
    for index in [0, 1] {
        let mut phone = Phone::new().await;
        let state = Snapshot {
            context: None,
            ..from_album(&["a", "b", "c"], index)
        };
        phone.handle.obey(start(state));
        phone.settle().await;
        let order = &phone.rig.deck.order;
        let covers: Vec<_> = (order.past().chain(order.current()))
            .chain(order.upcoming())
            .map(|track| track.cover.as_deref().unwrap_or_default())
            .collect();
        let own = ["a", "b", "c"].map(|id| format!("https://own.server/{id}"));
        assert_eq!(covers, own, "from {index}");
        assert!(phone.handle.playback().track.unwrap().cover.is_some());
    }
}

/// A queue from another device may be written down before its covers are here.
#[tokio::test]
async fn a_queue_that_was_kept_without_covers_gets_them_after_a_restart() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).send(Command::Pause);
    let mut rig = rig.restart();
    rig.send(Command::Adopt("one".into()));
    let patience = Duration::from_millis(500);
    while let Ok(Some(command)) = tokio::time::timeout(patience, rig.incoming.recv()).await {
        rig.deck.take(command);
    }
    let order = &rig.deck.order;
    let mut songs = order.current().into_iter().chain(order.upcoming());
    assert!(songs.all(|track| track.cover.is_some()));

    // another device tells of the song without its cover again
    rig.deck.accounts.remember("one", vec![song("a")]);
    let known = rig.deck.accounts.pooled("one", &["a".into()]);
    assert!(known[0].cover.is_some());
}

/// Two servers of the listener may count their songs alike.
#[tokio::test]
async fn a_song_of_another_account_keeps_what_it_is_when_covers_arrive() {
    let mut rig = Rig::new();
    rig.sign_in("two", Features::default());
    rig.album(&["a", "b"], 0)
        .send(queued("two", &["b"], QueuePlacement::End));
    let dressed = |id: &str| music::Track {
        cover: Some("https://own.server".into()),
        ..song(id)
    };
    let songs = ["a", "b"].map(|id| (id.to_owned(), dressed(id)));
    let songs = HashMap::from(songs);
    rig.send(Command::Dressed("one".into(), songs.clone()));
    let order = &rig.deck.order;
    assert!(order.current().unwrap().cover.is_some());
    assert!(order.upcoming().all(|track| track.cover.is_none()));

    // the songs of the other account that are out of the queue stay as well
    rig.deck.slug = Some("two".into());
    rig.deck.order.start(super::songs(&["c", "a"]), 0, None);
    rig.deck.order.clear_upcoming();
    rig.send(Command::Dressed("one".into(), songs));
    let mut collection = rig.deck.order.collection();
    assert!(collection.all(|track| track.cover.is_none()));
}

#[tokio::test]
async fn songs_an_older_app_sends_play_from_the_chosen_one() {
    let mut phone = Phone::new().await;
    phone.handle.obey(Asked::Start {
        songs: ["a", "b", "c"].map(wired).to_vec(),
        index: 1,
        position_ms: 5_000,
        shuffled: false,
        began: None,
        state: None,
    });
    phone.settle().await;
    let order = (phone.rig.past(), phone.rig.current(), phone.rig.upcoming());
    assert_eq!(order, ("a".into(), "b".into(), "c".into()));
    assert_eq!(phone.rig.deck.position.as_secs(), 5);
    assert!(phone.rig.deck.wants_play && !phone.handle.stage().is_away());

    phone.handle.obey(Asked::Start {
        songs: ["a", "b", "c"].map(wired).to_vec(),
        index: 0,
        position_ms: 0,
        shuffled: true,
        began: None,
        state: None,
    });
    phone.settle().await;
    assert!(phone.rig.deck.order.shuffle());
    assert_eq!(phone.rig.upcoming().split(' ').count(), 2);
}

#[tokio::test]
async fn a_start_for_an_account_that_is_not_here_changes_nothing() {
    let mut phone = Phone::playing(&["a"], 0).await;
    let mut song = wired("z");
    song.provider = "three".into();
    phone.handle.obey(Asked::Start {
        songs: vec![song],
        index: 0,
        position_ms: 0,
        shuffled: false,
        began: None,
        state: None,
    });
    phone.settle().await;
    assert_eq!(phone.rig.current(), "a");
}

#[tokio::test]
async fn another_device_changes_the_queue_here_by_uid() {
    let mut phone = Phone::playing(&["a", "b", "b", "c", "d"], 0).await;
    let there = phone.told().unwrap();
    let second = there.state.upcoming[1].clone();
    phone.handle.obey(Asked::Remove {
        place: 1,
        track: second.id,
        uid: Some(second.uid.clone()),
    });
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "b c d");
    assert_ne!(uid(&phone, "b"), second.uid);
    let moved = uid(&phone, "d");
    phone.handle.obey(Asked::Move {
        from: 2,
        gap: 0,
        track: "d".into(),
        uid: Some(moved),
    });
    phone.handle.obey(queues("q", Spot::End, Some(1)));
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "d q b c");
    // one that is gone by now is not mistaken for another
    phone.handle.obey(Asked::Remove {
        place: 0,
        track: "d".into(),
        uid: Some(second.uid),
    });
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "d q b c");

    let there = phone.told().unwrap();
    let ahead = jump(&there.state, |row| row.id == "b").unwrap();
    phone.handle.obey(ahead);
    phone.settle().await;
    phone.rig.sounds();
    assert_eq!(phone.rig.current(), "b");
    let there = phone.told().unwrap();
    let back = jump(&there.state, |row| row.id == "a").unwrap();
    phone.handle.obey(back);
    phone.settle().await;
    assert_eq!(phone.rig.current(), "a");
    phone.handle.obey(Asked::Clear);
    phone.settle().await;
    assert_eq!(phone.rig.upcoming(), "");
    assert!(phone.rig.told.notices.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_same_song_goes_on_without_loading_again() {
    let mut phone = Phone::playing(&["a", "b"], 0).await;
    let there = phone.told().unwrap();
    phone.rig.send(Command::Pause);
    phone.rig.calls();
    let state = Snapshot {
        position: Duration::from_secs(90),
        ..(*there.state).clone()
    };
    let mut order = start(state);
    if let Asked::Start { began, .. } = &mut order {
        *began = there.began;
    }
    phone.handle.obey(order);
    phone.settle().await;
    assert!(phone.rig.deck.wants_play);
    let calls = phone.rig.calls();
    assert!(
        calls.contains("seek 90") && !calls.contains("load"),
        "{calls}"
    );
    assert_eq!(phone.rig.upcoming(), "b c d e");
}

#[tokio::test]
async fn the_player_here_does_what_another_device_asks() {
    let mut phone = Phone::playing(&["a", "b", "c"], 0).await;
    phone.handle.obey(Asked::Next);
    phone.settle().await;
    assert_eq!(phone.rig.current(), "b");
    phone.handle.obey(Asked::Pause);
    phone.handle.obey(Asked::Repeat {
        repeat: account::Repeat::One,
    });
    phone.handle.obey(Asked::Shuffle { on: true });
    phone.handle.obey(Asked::Autoplay { on: false });
    phone.settle().await;
    let there = phone.told().unwrap();
    assert_eq!(there.state.autoplay, Some(false));
    assert!(!there.state.playing);
    assert_eq!(
        (there.state.repeat, there.state.shuffle),
        (Some(Repeats::One), Some(Shuffle::On))
    );
    // the desk had playback for a while and gives it back
    phone.handle.stage().taken();
    phone.handle.obey(Asked::Resume);
    phone.settle().await;
    assert!(phone.rig.deck.wants_play);
}
