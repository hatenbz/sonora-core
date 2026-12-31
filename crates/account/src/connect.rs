//! The listener's Sonora apps as one device network, in the terms of [`music::connect`]: which accounts
//! each of them is signed in to, what one of them plays and how it is told what to do.
//!
//! A sign-in never leaves its device. The devices only compare digests of their accounts, so that music
//! moves to a device that is signed in to the same account already.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use music::connect::{self, Command, DeviceKind, QueuedTrack, Repeat, Snapshot, Start};
use music::{MusicProvider, Track, TrackId, fitted};
use rooms::seat::Seat;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use wire::{Device, Elsewhere, MOST_NEXT, Order, Song, Spot};

use crate::place::Refused;

/// How many bytes of a digest are told.
const DIGEST: usize = 16;

/// An account with a provider, as the listener's devices compare it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Login {
    /// The provider, whichever of its accounts this is.
    pub provider: String,
    /// The digest of the account. `None` while the device has not learned which account it is, as for one
    /// that was not opened since the app keeps note of it.
    account: Option<String>,
}

impl Login {
    /// The account `id` with the provider of this `kind`. `identity` is the channel or profile it acts as,
    /// and `server` the address of the listener's own server, which has accounts of its own.
    pub fn new(kind: &str, id: &str, identity: Option<&str>, server: Option<&str>) -> Self {
        let server = server.map(|server| {
            let host = server.split_once("://").map_or(server, |(_, host)| host);
            host.trim_end_matches('/')
        });
        Self {
            provider: kind.to_owned(),
            account: Some(digest(&[
                "login",
                kind,
                id,
                identity.unwrap_or_default(),
                server.unwrap_or_default(),
            ])),
        }
    }

    /// The account that `provider` is signed in to, which goes by its page, or by its id without one. `None`
    /// is an account the device has not learned yet.
    pub fn of(provider: &dyn MusicProvider, account: Option<&str>) -> Self {
        let kind = provider.kind();
        let Some(account) = account else {
            return Self::unknown(kind);
        };
        let identity = provider.acts_as();
        let server = provider.location();
        Self::new(kind, account, identity.as_deref(), server.as_deref())
    }

    /// Some account with the provider of this `kind`.
    pub fn unknown(kind: &str) -> Self {
        Self {
            provider: kind.to_owned(),
            account: None,
        }
    }

    /// Whether both can be the same account, going by what is known of them.
    pub fn fits(&self, other: &Self) -> bool {
        self.provider == other.provider
            && (self.account.is_none() || other.account.is_none() || self.account == other.account)
    }
}

/// What a device goes by among the others when the network of the provider of this `kind` lists it as `id`.
pub fn listing(kind: &str, id: &str) -> String {
    digest(&["device", kind, id])
}

fn digest(parts: &[&str]) -> String {
    let mut hash = Sha256::new();
    for part in parts {
        // names of accounts are written in either case
        hash.update(part.to_lowercase());
        hash.update([0]);
    }
    let bytes = hash.finalize();
    bytes[..DIGEST]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Whether music of an account can play on a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Granted,
    /// The device is not signed in to the provider.
    SignedOut,
    /// The device is signed in to the provider with another account, whose likes and playlists would mix
    /// with those of this one.
    OtherAccount,
}

/// Whether music of `login` can play on a device that is signed in to `logins`.
pub fn access<'a>(logins: impl IntoIterator<Item = &'a Login>, login: &Login) -> Access {
    let mut access = Access::SignedOut;
    for own in logins {
        if own.fits(login) {
            return Access::Granted;
        }
        if own.provider == login.provider {
            access = Access::OtherAccount;
        }
    }
    access
}

/// What an app tells the listener's other devices about itself.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct About {
    /// The accounts it is signed in to.
    pub logins: Vec<Login>,
    /// What [`listing`] makes of the ids that a provider's own device network lists it under.
    pub listed: Vec<String>,
    /// Whether it has no music to go on with that the others were told of. This is so once it was opened anew
    /// or another device took the music over.
    pub idle: bool,
    /// The listener's place in a Sonora Session, while the app has it.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub seat: Option<Seat>,
    /// The last thing asked of it about sessions that it could not do.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub refused: Option<Refused>,
    /// Whether it takes [`Order::Session`].
    pub sessions: bool,
}

/// Reads what a newer app may tell in another form as nothing, so the rest of its word still counts.
fn lenient<'de, D: Deserializer<'de>, T: DeserializeOwned>(from: D) -> Result<Option<T>, D::Error> {
    Value::deserialize(from).map(|told| serde_json::from_value(told).ok())
}

impl About {
    /// Whether music of `login` can play there, going by what the app knows of its accounts.
    pub fn access(&self, login: &Login) -> Access {
        access(&self.logins, login)
    }
}

/// Another connected Sonora app of the listener.
#[derive(Clone, Debug, PartialEq)]
pub struct Companion {
    /// What the account calls it.
    pub id: i64,
    /// The app as a device list shows it.
    pub device: connect::Device,
    /// What it told of itself. An older app tells nothing.
    pub about: Option<About>,
}

impl Companion {
    pub fn new(device: &Device) -> Self {
        let about = device.about.as_ref();
        let mut name = crate::called(&device.name).to_owned();
        fitted::name(&mut name);
        Self {
            id: device.id,
            device: connect::Device {
                id: key(device.id),
                unit: None,
                name,
                kind: match device.kind.as_str() {
                    "computer" => DeviceKind::Computer,
                    "phone" => DeviceKind::Phone,
                    "tablet" => DeviceKind::Tablet,
                    _ => DeviceKind::Other,
                },
                volume: 1.,
            },
            about: about
                .and_then(|about| About::deserialize(about).ok())
                .map(|about| About {
                    seat: about.seat.and_then(Seat::vetted),
                    ..about
                }),
        }
    }

    /// Whether music of `login` can play there. An app that tells nothing of itself is given a try.
    pub fn access(&self, login: &Login) -> Access {
        self.about
            .as_ref()
            .map_or(Access::Granted, |about| about.access(login))
    }

    /// Whether it can go on with the music it was last said to have.
    pub fn holds_music(&self) -> bool {
        self.about.as_ref().is_none_or(|about| !about.idle)
    }

    /// Whether it is among the `devices` of the network of the provider of this `kind`, which then lists it
    /// already.
    pub fn is_listed(&self, kind: &str, devices: &[connect::Device]) -> bool {
        let Some(about) = &self.about else {
            return false;
        };
        devices.iter().any(|device| {
            let id = device.unit.as_ref().unwrap_or(&device.id);
            about.listed.contains(&listing(kind, id))
        })
    }
}

/// The id of a companion in a device list, which no provider gives to a device of its own.
fn key(id: i64) -> String {
    format!("sonora-account-{id}")
}

/// What stands in [`wire::Playing::details`] and in the `state` of a start.
#[derive(Serialize, Deserialize)]
struct Details {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    login: Option<Login>,
    /// The name of the source of the lyrics on show. An older app does not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    lyrics: Option<String>,
    state: Arc<Snapshot>,
}

/// What the player holds, for [`wire::Playing::details`]. `login` is the account the music is from, and `lyrics` the
/// source of the lyrics on show, which the other devices then show as well.
pub fn details(
    login: Option<Login>,
    lyrics: Option<String>,
    state: &Arc<Snapshot>,
) -> Option<Value> {
    let mut state = state.clone();
    if state.upcoming.len() > MOST_NEXT {
        Arc::make_mut(&mut state).upcoming.truncate(MOST_NEXT);
    }
    serde_json::to_value(Details {
        login,
        lyrics,
        state,
    })
    .ok()
}

/// What another device of the listener plays or paused.
#[derive(Clone, Debug, PartialEq)]
pub struct There {
    /// What the account calls the device.
    pub id: i64,
    /// The app as a device list shows it, even when it is not connected any more.
    pub device: connect::Device,
    /// The slug of the provider the music is from, as that device knows it.
    pub provider: String,
    /// The account the music is from. `None` for a file, a station or an older app.
    pub login: Option<Login>,
    /// The name of the source its lyrics are from, once it shows some.
    pub lyrics: Option<String>,
    pub state: Arc<Snapshot>,
    /// [`wire::Elsewhere::began`].
    pub began: Option<i64>,
    /// The name of the song.
    pub title: String,
    /// The songs it plays and lines up, as far as it told of them. One may lack its cover.
    pub tracks: HashMap<String, Track>,
}

impl There {
    /// Reads what was told just now.
    pub fn new(found: &Elsewhere) -> Self {
        let told = found.details.as_ref();
        let told = told.and_then(|told| Details::deserialize(told).ok());
        let id = &found.song.track;
        // the details are about the song only when they name it too
        let told = told.filter(|told| told.state.track.as_ref().is_some_and(|row| row.id == *id));
        let (login, lyrics, mut state) = match told {
            Some(told) => (told.login, told.lyrics, Arc::unwrap_or_clone(told.state)),
            None => (None, None, plain(found)),
        };
        let volume = found
            .volume
            .map_or(1., |percent| f32::from(percent.min(100)) / 100.);
        state.playing = found.playing;
        state.position = Duration::from_millis(found.position_ms);
        state.duration = Duration::from_millis(found.song.duration_ms);
        state.stamp = Some(SystemTime::now());
        state.volume = volume;
        state.repeat = Some(repeat_here(found.repeat));
        let shuffle = state
            .shuffle
            .filter(|mode| mode.shuffles() == found.shuffle);
        state.shuffle = shuffle.or_else(|| Some(found.shuffle.into()));

        let mut device = Companion::new(&Device {
            id: found.id,
            name: found.device.clone(),
            kind: String::new(),
            about: None,
        })
        .device;
        device.volume = volume;
        let tracks = std::iter::once(&found.song).chain(&found.next);
        Self {
            id: found.id,
            device,
            provider: found.song.provider.clone(),
            login,
            lyrics,
            state: Arc::new(state),
            began: found.began,
            title: crate::track(&found.song).name,
            tracks: tracks
                .filter_map(|song| Some((provided(song)?, crate::track(song))))
                .collect(),
        }
    }
}

/// The player of an app that only tells of its songs.
fn plain(found: &Elsewhere) -> Snapshot {
    let row = |song: &Song| Some(QueuedTrack::new(provided(song)?, false));
    Snapshot {
        track: row(&found.song),
        upcoming: found.next.iter().filter_map(row).collect(),
        ..Snapshot::default()
    }
}

/// The provider's id of `song`. A file of another device has none.
fn provided(song: &Song) -> Option<String> {
    match TrackId::from(song.track.as_str()) {
        TrackId::Provider(id) if !id.is_empty() => Some(id),
        _ => None,
    }
}

/// The start another device sent.
pub struct Handover {
    pub login: Option<Login>,
    pub start: Start,
}

/// Has another device start `start`, which is music of `login`. `song` tells of a song by its id. An app that
/// does not read the whole player gets the songs that are known from the current one on.
pub fn hand_over(
    start: &Start,
    login: Option<Login>,
    began: Option<i64>,
    song: impl Fn(&str) -> Option<Song>,
) -> Order {
    let state = &start.state;
    let first = state.track.as_ref().and_then(|row| song(&row.id));
    let songs = match first {
        Some(first) => std::iter::once(first)
            .chain(state.upcoming.iter().filter_map(|row| song(&row.id)))
            .collect(),
        None => Vec::new(),
    };
    Order::Start {
        songs,
        index: 0,
        position_ms: state.live_position().as_millis() as u64,
        shuffled: false,
        began,
        state: serde_json::to_value(Handed {
            preserve_queue: start.preserve_queue,
            details: Details {
                login,
                lyrics: None,
                state: state.clone(),
            },
        })
        .ok(),
    }
}

/// The `state` of [`Order::Start`].
#[derive(Serialize, Deserialize)]
struct Handed {
    preserve_queue: bool,
    #[serde(flatten)]
    details: Details,
}

impl Handover {
    /// Reads the `state` of [`Order::Start`], which was measured at `position`.
    pub fn read(state: &Value, position: Duration) -> Option<Self> {
        let Handed {
            preserve_queue,
            details: Details {
                login, mut state, ..
            },
        } = Handed::deserialize(state).ok()?;
        let now = Arc::make_mut(&mut state);
        now.position = position;
        now.stamp = Some(SystemTime::now());
        Some(Self {
            login,
            start: Start {
                state,
                preserve_queue,
                restart: true,
            },
        })
    }
}

/// What `command` is for another Sonora app. `state` is what that app plays and `song` tells of a song by its
/// id. `None` for a start, which goes through [`hand_over`], and for what only a provider's network asks.
pub fn order(
    command: &Command,
    state: &Snapshot,
    song: impl Fn(&str) -> Option<Song>,
) -> Option<Order> {
    Some(match command {
        Command::Play => Order::Resume,
        Command::Pause => Order::Pause,
        Command::Next => Order::Next,
        Command::Previous => Order::Previous,
        Command::SelectQueue(uid) => jump(state, |row| row.uid == *uid)?,
        Command::Seek(at) => Order::Seek {
            position_ms: at.as_millis() as u64,
        },
        Command::Volume(level) => Order::Volume {
            percent: percent(*level),
        },
        Command::Shuffle(mode) => Order::Shuffle {
            on: mode.shuffles(),
        },
        Command::Repeat(repeat) => Order::Repeat {
            repeat: repeat_there(*repeat),
        },
        Command::Autoplay(on) => Order::Autoplay { on: *on },
        Command::Enqueue { id, .. } => Order::Queue {
            songs: vec![song(id)?],
            spot: Spot::End,
            gap: None,
        },
        Command::Start(_) | Command::SetQueue { .. } | Command::Released => return None,
    })
}

/// The order that plays the first song in the queue of `state` that `wanted` picks.
pub fn jump(state: &Snapshot, wanted: impl Fn(&QueuedTrack) -> bool) -> Option<Order> {
    let ahead = state.upcoming.iter().position(&wanted);
    let row = match ahead {
        Some(place) => &state.upcoming[place],
        None => state.previous.iter().rfind(|row| wanted(row))?,
    };
    Some(Order::Jump {
        // a song played before has no place, so it is only found by its uid
        place: ahead.unwrap_or(usize::MAX),
        track: row.id.clone(),
        uid: (!row.uid.is_empty()).then(|| row.uid.clone()),
    })
}

/// A volume from 0 to 1 in percent.
pub fn percent(level: f32) -> u8 {
    (level.clamp(0., 1.) * 100.).round() as u8
}

pub fn repeat_there(repeat: Repeat) -> wire::Repeat {
    match repeat {
        Repeat::Off => wire::Repeat::Off,
        Repeat::All => wire::Repeat::All,
        Repeat::One => wire::Repeat::One,
    }
}

pub fn repeat_here(repeat: wire::Repeat) -> Repeat {
    match repeat {
        wire::Repeat::Off => Repeat::Off,
        wire::Repeat::All => Repeat::All,
        wire::Repeat::One => Repeat::One,
    }
}

/// Whether playback of the provider's own network is the one to show when a Sonora app has playback too: the
/// one that plays, and between two that do not the one that was heard of last.
pub fn leads(native: &Snapshot, sonora: &Snapshot) -> bool {
    match (native.playing, sonora.playing) {
        (true, _) => true,
        (false, true) => false,
        (false, false) => native.stamp >= sonora.stamp,
    }
}

#[cfg(test)]
mod tests {
    use music::connect::Shuffle;

    use super::*;

    fn song(id: &str) -> Song {
        Song {
            provider: "tidal".into(),
            track: id.into(),
            name: id.into(),
            duration_ms: 200_000,
            ..Song::default()
        }
    }

    fn row(id: &str, uid: &str) -> QueuedTrack {
        QueuedTrack {
            uid: uid.into(),
            ..QueuedTrack::new(id.into(), false)
        }
    }

    fn playing() -> Arc<Snapshot> {
        Arc::new(Snapshot {
            track: Some(row("a", "1")),
            previous: vec![row("z", "0")],
            upcoming: vec![row("b", "2"), row("b", "3")],
            shuffle: Some(Shuffle::Smart),
            playing: true,
            ..Snapshot::default()
        })
    }

    #[test]
    fn music_moves_only_between_devices_with_the_same_account() {
        let home = Login::new("subsonic", "Ada", None, Some("https://music.example/"));
        let same = Login::new("subsonic", "ada", None, Some("http://music.example"));
        let other = Login::new("subsonic", "ada", None, Some("https://else.example"));
        assert_eq!(home, same);
        let about = About {
            logins: vec![home],
            ..About::default()
        };
        assert_eq!(about.access(&same), Access::Granted);
        assert_eq!(about.access(&other), Access::OtherAccount);
        let tidal = Login::new("tidal", "ada", None, None);
        assert_eq!(about.access(&tidal), Access::SignedOut);
        // an account that is not known yet is given a try
        assert_eq!(
            access([&Login::unknown("subsonic")], &other),
            Access::Granted
        );
    }

    #[test]
    fn a_device_told_of_by_the_provider_is_recognized() {
        let about = About {
            listed: vec![listing("jellyfin", "unit-7")],
            ..About::default()
        };
        let companion = Companion::new(&Device {
            id: 7,
            name: "Sonora on desk".into(),
            kind: "computer".into(),
            about: serde_json::to_value(about).ok(),
        });
        assert_eq!(companion.device.name, "desk");
        let native = |unit: Option<&str>| connect::Device {
            id: "session".into(),
            unit: unit.map(str::to_owned),
            name: "desk".into(),
            kind: DeviceKind::Computer,
            volume: 1.,
        };
        assert!(companion.is_listed("jellyfin", &[native(Some("unit-7"))]));
        assert!(!companion.is_listed("jellyfin", &[native(None)]));
        assert!(!companion.is_listed("spotify", &[native(Some("unit-7"))]));
    }

    #[test]
    fn a_player_reads_the_same_on_another_device() {
        let login = Login::new("tidal", "ada", None, None);
        let mut found = Elsewhere {
            id: 7,
            song: song("a"),
            position_ms: 5_000,
            playing: true,
            next: vec![song("b")],
            shuffle: true,
            volume: Some(40),
            details: details(Some(login.clone()), Some("LrcLib".into()), &playing()),
            ..Elsewhere::default()
        };
        let there = There::new(&found);
        assert_eq!(there.login, Some(login));
        assert_eq!(there.state.previous, playing().previous);
        assert_eq!(there.state.upcoming, playing().upcoming);
        assert_eq!(there.state.shuffle, Some(Shuffle::Smart));
        assert_eq!(there.state.volume, 0.4);
        assert!(there.state.live_position() >= Duration::from_secs(5));

        // a volume over the whole one would play far too loud
        found.volume = Some(u8::MAX);
        assert_eq!(There::new(&found).state.volume, 1.);

        // details of another song say nothing about this one
        found.song = song("c");
        let there = There::new(&found);
        assert_eq!((there.login, there.state.previous.len()), (None, 0));
        assert_eq!(there.state.upcoming, [row("b", "")]);
        assert_eq!(there.state.shuffle, Some(Shuffle::On));
    }

    #[test]
    fn a_start_carries_the_whole_player() {
        let start = Start {
            state: playing(),
            preserve_queue: true,
            restart: true,
        };
        let known = |id: &str| (id != "z").then(|| song(id));
        let order = hand_over(&start, None, Some(9), known);
        let Order::Start {
            songs,
            state: Some(state),
            began: Some(9),
            ..
        } = order
        else {
            panic!("not a start");
        };
        assert_eq!(songs.len(), 3);
        let read = Handover::read(&state, Duration::from_secs(3)).unwrap();
        assert!(read.start.preserve_queue && read.start.state.playing);
        assert!(read.start.state.same_queue(&playing()));
    }

    #[test]
    fn a_jump_names_the_occurrence() {
        let to = |uid: &str| jump(&playing(), |row| row.uid == uid);
        let ahead = Order::Jump {
            place: 1,
            track: "b".into(),
            uid: Some("3".into()),
        };
        assert_eq!(to("3"), Some(ahead));
        assert!(matches!(to("0"), Some(Order::Jump { track, .. }) if track == "z"));
        assert_eq!(to("9"), None);
    }
}
