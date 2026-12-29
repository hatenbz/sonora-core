//! Another device on the stage in place of the phone's own player.

use account::{Device, Elsewhere, Order, Song};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

use super::*;
use crate::player::far::Stage;

const DESK: i64 = 7;

fn song(id: &str) -> Song {
    Song {
        provider: "one".into(),
        track: id.into(),
        name: id.into(),
        duration_ms: 180_000,
        ..Song::default()
    }
}

fn plays(id: &str, playing: bool) -> Option<Elsewhere> {
    Some(Elsewhere {
        id: DESK,
        song: song(id),
        device: "Sonora on desk".into(),
        position_ms: 60_000,
        playing,
        next: vec![song("y"), song("z")],
        ..Elsewhere::default()
    })
}

/// A phone that is connected, with the desk among the other devices.
fn connected(rig: &Rig) -> (Handle, Arc<Stage>, UnboundedReceiver<(i64, Order)>) {
    let (orders, sent) = unbounded_channel();
    let stage = rig.stage(orders);
    let handle = Handle {
        stage: stage.clone(),
        ..rig.handle()
    };
    stage.connected(vec![Device {
        id: DESK,
        name: "Sonora on desk".into(),
        kind: "computer".into(),
        about: None,
    }]);
    (handle, stage, sent)
}

fn name(handle: &Handle) -> Option<String> {
    handle.playback().track.map(|track| track.name)
}

#[tokio::test]
async fn a_device_that_plays_is_shown_and_takes_the_taps() {
    let rig = Rig::new();
    let (handle, stage, mut sent) = connected(&rig);
    stage.found(plays("x", true));
    let shown = handle.playback();
    assert_eq!(name(&handle).as_deref(), Some("x"));
    assert_eq!(
        (shown.status, shown.away.unwrap().name),
        (Status::Playing, "desk".into())
    );

    let paused = handle.tap(Command::Toggle);
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(sent.try_recv().unwrap(), (DESK, Order::Pause));
    let skipped = handle.tap(Command::Next);
    assert_eq!(skipped.track.unwrap().name, "y");
    assert_eq!(sent.try_recv().unwrap(), (DESK, Order::Next));
    // what it told before the tap does not bring the old song back
    stage.found(plays("x", false));
    assert_eq!(name(&handle).as_deref(), Some("y"));
    stage.found(plays("y", true));
    assert_eq!(handle.playback().status, Status::Playing);

    handle.tap(Command::Play {
        slug: "one".into(),
        tracks: songs(&["a", "b"]),
        index: 1,
        origin: None,
    });
    let (_, Order::Start { songs, index, .. }) = sent.try_recv().unwrap() else {
        panic!("not a start");
    };
    assert_eq!((songs.len(), &*songs[index].track), (2, "b"));
    assert!(rig.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_paused_device_waits_to_be_chosen() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).send(Command::Pause);
    let (handle, stage, mut sent) = connected(&rig);
    stage.found(plays("x", false));
    assert_eq!(name(&handle).as_deref(), Some("a"));
    assert!(!stage.choose(DESK));
    assert_eq!(name(&handle).as_deref(), Some("x"));
    handle.tap(Command::Resume);
    assert_eq!(sent.try_recv().unwrap(), (DESK, Order::Resume));

    stage.connected(Vec::new());
    assert_eq!(name(&handle).as_deref(), Some("a"));
}

#[tokio::test]
async fn music_of_the_phone_goes_on_where_it_is_on_the_chosen_device() {
    let mut rig = Rig::new();
    rig.album(&["a", "b"], 0).reaches(30);
    let (handle, stage, mut sent) = connected(&rig);
    stage.found(plays("x", true));
    // the phone plays by itself, so the other one stays in the background
    assert_eq!(name(&handle).as_deref(), Some("a"));
    assert!(stage.choose(DESK));
    let (
        _,
        Order::Start {
            songs, position_ms, ..
        },
    ) = sent.try_recv().unwrap()
    else {
        panic!("not a start");
    };
    assert_eq!((&*songs[0].track, songs.len()), ("a", 2));
    assert!(position_ms >= 30_000);
    assert_eq!(handle.playback().status, Status::Loading);
}

#[tokio::test]
async fn the_phone_does_what_another_device_asks() {
    let mut rig = Rig::new();
    let handle = rig.handle();
    handle.obey(Order::Start {
        songs: vec![song("a"), song("b"), song("c")],
        index: 1,
        position_ms: 0,
        shuffled: false,
        began: None,
        state: None,
    });
    let command = rig.incoming.try_recv().unwrap();
    rig.send(command).sounds();
    assert_eq!(rig.deck.current_id(), Some(TrackId::from("b")));
    handle.obey(Order::Jump {
        place: 0,
        track: "c".into(),
        uid: None,
    });
    let command = rig.incoming.try_recv().unwrap();
    rig.send(command);
    assert_eq!(rig.deck.current_id(), Some(TrackId::from("c")));
}
