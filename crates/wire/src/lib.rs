//! What a Sonora app and the server of a Sonora account say to each other, as JSON over HTTP. The server
//! has types of its own that read and write the same. A field added here has to be optional or defaulted
//! until every app and the server know it.
//!
//! The account is the listener's own. Nothing here names the accounts they have with the services
//! they play from. Where their devices have to compare those accounts, they tell each other digests.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub mod work;

/// How far apart two plays of one song on two devices may lie and still be one play heard about
/// twice, in milliseconds.
pub const SAME_PLAY_MS: i64 = 5 * 60 * 1_000;

/// The most changes one [`Sync`] may carry. An app with more waiting sends them over several.
pub const MOST_CHANGES: usize = 1_000;

/// The most songs of the queue that [`Playing`] may tell of.
pub const MOST_NEXT: usize = 50;

/// `POST /api/session`: asks for a code to be mailed. A server without mail writes it to its log.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AskCode {
    pub email: String,
}

/// `POST /api/session/code`: signs in with the code, making the account on the first visit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enter {
    pub email: String,
    pub code: String,
    /// What the listener will know the app by, such as `Sonora on my-laptop`. A browser leaves it
    /// out and is given a cookie, while an app is answered with [`Entered`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entered {
    /// Told once. It goes into the `Authorization: Bearer` header of every request, and
    /// `DELETE /api/session` ends it.
    pub token: String,
    /// What the listener goes by, which is also the address of their page.
    pub name: String,
}

/// Someone credited on a song.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artist {
    pub name: String,
    /// The provider's own id of the artist's page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Whether the credit links to the account that uploaded the song.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub channel: bool,
}

/// A song as its provider lists it, with all an app needs to show it in a list and play it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Song {
    /// The slug of the provider it was played from, such as `spotify`.
    pub provider: String,
    /// The provider's own id of the song.
    pub track: String,
    pub name: String,
    /// Everyone credited, the main artist first.
    #[serde(default)]
    pub artists: Vec<Artist>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album_id: Option<String>,
    /// The address of the cover with a music service. One from the listener's own server is left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cover: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
}

/// What tells one play from every other of the same listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PlayKey {
    pub provider: String,
    pub track: String,
    /// When it started, in milliseconds since the epoch.
    pub at: i64,
}

/// One play. Sending it again with more heard updates the one the server holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Play {
    pub at: i64,
    #[serde(flatten)]
    pub song: Song,
    /// How long it was really heard, with pauses and seeks left out. `None` when nobody measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard_ms: Option<u64>,
    /// Whether it was heard long enough to count as a listen, by the rule scrobbling follows. A
    /// song skipped after a second is in the history and in no chart.
    #[serde(default)]
    pub counted: bool,
}

impl Play {
    pub fn key(&self) -> PlayKey {
        PlayKey {
            provider: self.song.provider.clone(),
            track: self.song.track.clone(),
            at: self.at,
        }
    }
}

/// What happened to the listening history, in either direction. The clear applies first, then the
/// removals, then what was taken back, then the plays.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    /// Everything up to this moment was cleared, in milliseconds since the epoch. A play from before
    /// it never comes back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cleared: Option<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<PlayKey>,
    /// Removals taken back. A removed play sent as a new one stays removed. The server tells of them
    /// as plays, so its own answers leave this empty.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub restored: Vec<PlayKey>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub plays: Vec<Play>,
}

impl History {
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn len(&self) -> usize {
        usize::from(self.cleared.is_some())
            + self.removed.len()
            + self.restored.len()
            + self.plays.len()
    }
}

/// `POST /api/sync`: hands over what happened on this device and asks what happened elsewhere.
/// Sending the same changes twice does no harm, so an app repeats a request it got no answer to.
/// Whatever else an account comes to hold gets a field beside `history`, on one common `since`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sync {
    /// The `seq` of the last answer, or 0 to be told everything.
    #[serde(default)]
    pub since: u64,
    #[serde(default)]
    pub history: History,
}

/// The answer to a [`Sync`]: what any device changed after `since`, the asking one included, so its
/// own changes come back once.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Synced {
    /// What the next request sends as `since`, once these changes are stored.
    pub seq: u64,
    /// Whether more changes wait, so the app asks again at once.
    #[serde(default)]
    pub more: bool,
    #[serde(default)]
    pub history: History,
}

/// A favorite song by its names, which mean the same song on every service.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mark {
    pub artist: String,
    pub title: String,
    /// When it became a favorite or stopped being one, in milliseconds since the epoch, where that is
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
}

/// `POST /api/loves`: which songs became favorites and which stopped being ones, at most
/// [`MOST_CHANGES`] together. The removals apply first. Sending the same changes twice does no harm.
/// The server forwards the ones made after the sign-in to the other services of the listener.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Loves {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<Mark>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub added: Vec<Mark>,
}

/// `POST /api/playing`: what the device plays right now. `song` is `None` once it stops.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playing {
    pub song: Option<Song>,
    /// How far into the song playback is.
    #[serde(default)]
    pub position_ms: u64,
    /// The songs after it, for another device that goes on from here. At most [`MOST_NEXT`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next: Vec<Song>,
    /// When the play began, as the history knows it. A song another device goes on with is still that play.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub began: Option<i64>,
    /// Whether the song is paused where it is, for other devices of the listener to go on with.
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: Repeat,
    /// The volume in percent, on a device that lets others change it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    /// What else the apps tell each other of the player. The server passes it on unread, so it can grow
    /// without the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// What follows the song a device plays.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    All,
    One,
}

/// A device of the listener that is connected, as the `devices` event of `GET /api/live` lists the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Device {
    pub id: i64,
    pub name: String,
    /// What it says it is with `GET /api/live?kind=`, which is `computer` or `phone`.
    #[serde(default)]
    pub kind: String,
    /// What it told of itself with `PUT /api/live`, which the server passes on unread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<Value>,
}

/// `POST /api/playing/order`: has the connected device `to` do something. It hears the order as an
/// `order` event of `GET /api/live`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ordered {
    pub to: i64,
    pub order: Order,
}

/// Where songs go in the queue of a device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Spot {
    /// Right after the song.
    Next,
    /// After what was queued by hand.
    End,
    /// After everything.
    Last,
}

/// What one device has another one do. `place` counts the songs after the current one from 0 and
/// `track` names the song expected there, since the queue may have moved on meanwhile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "do", rename_all = "lowercase")]
pub enum Order {
    Resume,
    Pause,
    Next,
    Previous,
    Seek {
        position_ms: u64,
    },
    Shuffle {
        on: bool,
    },
    Repeat {
        repeat: Repeat,
    },
    /// Switches the similar songs that follow the queue.
    Autoplay {
        on: bool,
    },
    Volume {
        percent: u8,
    },
    /// Plays `songs` from the one at `index` on, or from any one of them when `shuffled`.
    Start {
        songs: Vec<Song>,
        #[serde(default)]
        index: usize,
        #[serde(default)]
        position_ms: u64,
        #[serde(default)]
        shuffled: bool,
        /// [`Playing::began`] of a play that goes on there.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        began: Option<i64>,
        /// The whole player as it should go on there, for an app that reads more than `songs`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        state: Option<Value>,
    },
    Queue {
        songs: Vec<Song>,
        spot: Spot,
        /// The place among the songs after the current one, for an app that reads more than `spot`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        gap: Option<usize>,
    },
    Jump {
        place: usize,
        track: String,
        /// The occurrence in the queue there, which also finds a song played before. It wins over `place`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
    },
    Remove {
        place: usize,
        track: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
    },
    /// Moves the song at `from` into the gap before the song at `gap`.
    Move {
        from: usize,
        gap: usize,
        track: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        uid: Option<String>,
    },
    Clear,
    /// Has the device start or change the Sonora Session the listener is in.
    Session {
        ask: SessionAsk,
        /// What the device answers to when it cannot do it. Every request has another one.
        #[serde(default)]
        id: String,
    },
    /// Something a newer app asks for.
    #[serde(other)]
    Unknown,
}

/// What [`Order::Session`] asks for. The device that plays is in the session for all of the
/// listener's devices.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "what", rename_all = "lowercase")]
pub enum SessionAsk {
    Start,
    /// Joins the session `code` names, leaving the one it is in.
    Join {
        code: String,
    },
    Leave,
    /// Removes `member` from the session the listener hosts.
    Kick {
        member: String,
    },
    /// Something a newer app asks for.
    #[serde(other)]
    Unknown,
}

/// What another device of the listener plays or paused, as the `playing` event of `GET /api/live` tells
/// it. The event holds `null` when there is nothing to go on with.
///
/// The connection stays open. Its other events are `history`, once the history changed elsewhere,
/// `taken`, once another device called `POST /api/playing/take` to go on with the music, `friends`, once
/// [`Friends`] holds other people or invitations, and `activity`, once a friend plays something else.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Elsewhere {
    /// Which of the devices it is.
    #[serde(default)]
    pub id: i64,
    pub song: Song,
    /// What the listener knows the device by.
    pub device: String,
    /// How far into the song it was as the event was sent.
    pub position_ms: u64,
    /// Whether it plays. It is paused otherwise.
    pub playing: bool,
    #[serde(default)]
    pub next: Vec<Song>,
    /// [`Playing::began`] of that device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub began: Option<i64>,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: Repeat,
    /// The volume in percent, on a device that lets others change it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume: Option<u8>,
    /// [`Playing::details`] of that device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Another listener, as their friends see them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Person {
    pub name: String,
    /// What `GET /api/faces/{face}` answers their picture to. Only a public profile has one.
    #[serde(default)]
    pub face: Option<String>,
    /// Whether anyone may see their page.
    #[serde(default)]
    pub open: bool,
    /// A line they wrote about themselves, or nothing.
    #[serde(default)]
    pub status: String,
}

/// What a friend plays.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heard {
    /// The song without the ids of its provider, which a friend is not told.
    pub song: Song,
    /// When it was at its beginning, in milliseconds since the epoch.
    #[serde(default)]
    pub started: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Friend {
    #[serde(flatten)]
    pub person: Person,
    #[serde(default)]
    pub now: Option<Heard>,
    /// Whether they are signed in to a Sonora app, which it takes to join a Session. An older server
    /// does not say.
    #[serde(default)]
    pub app: Option<bool>,
    /// What `GET /api/banners/{banner}/small` answers the wide picture of their page to, if they have
    /// one.
    #[serde(default)]
    pub banner: Option<String>,
    /// How far down the banner the part on show stands, in percent. An older server, which does not
    /// say whether there is a banner either, leaves it out.
    #[serde(default)]
    pub banner_y: Option<u8>,
}

/// `GET /api/listeners/{name}`: the page of a listener. The server answers only for a public one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    #[serde(flatten)]
    pub person: Person,
    /// What `GET /api/banners/{banner}` answers the wide picture of the page to.
    pub banner: Option<String>,
    /// How far down the banner the part on show stands, in percent.
    pub banner_y: u8,
    /// What they wrote about themselves, at any length.
    pub about: String,
    /// An address they want others to visit, or nothing.
    pub link: String,
    /// When the account was made, in milliseconds since the epoch.
    pub created: i64,
    /// How many songs they played and how many they love.
    pub plays: u64,
    pub loves: u64,
}

/// How often something was played, and for how long.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Amount {
    pub plays: u64,
    pub ms: u64,
}

/// What was played from one moment to the next bar.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bar {
    /// In milliseconds since the epoch.
    pub from: i64,
    #[serde(flatten)]
    pub amount: Amount,
}

/// `GET /api/stats?by={name}`: what a listener played in a stretch of time.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    pub total: Amount,
    /// The stretch in equal parts, the oldest first. A week has a bar a day.
    pub bars: Vec<Bar>,
}

/// A place in `GET /api/charts/{of}?by={name}`: an artist, an album or a song.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Ranked {
    pub name: String,
    /// The artist of an album or a song.
    pub by: Option<String>,
    pub cover: Option<String>,
    #[serde(flatten)]
    pub amount: Amount,
}

/// A play in `GET /api/listeners/{name}/plays`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Past {
    /// When it began, in milliseconds since the epoch.
    pub at: i64,
    #[serde(flatten)]
    pub song: Song,
}

/// An entry of `GET /api/feed`: what a friend with a public profile played.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Echo {
    pub person: Person,
    #[serde(flatten)]
    pub past: Past,
}

/// A friend's invitation to their Sonora Session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invited {
    #[serde(flatten)]
    pub person: Person,
    /// The code to join with.
    pub code: String,
    /// When it was sent, in milliseconds since the epoch. The server forgets it after half an hour.
    pub at: i64,
}

/// `GET /api/friends`: the friends and what waits for an answer.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Friends {
    /// Whoever plays something comes first.
    pub friends: Vec<Friend>,
    /// Those who asked the listener.
    pub asking: Vec<Person>,
    /// Those the listener asked. One with a private profile is left out.
    pub asked: Vec<Person>,
    /// The newest first.
    pub invites: Vec<Invited>,
}

/// The answer to `PUT /api/friends/{name}`, which asks someone or accepts what they asked. `DELETE`
/// undoes either.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Befriended {
    pub state: Asked,
}

/// What became of asking someone to be a friend.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Asked {
    /// They had asked too, so both are friends now.
    Friends,
    /// They are to answer.
    Asked,
    /// Nobody goes by the name.
    Unknown,
}

/// `POST /api/friends/{name}/invite`: invites a friend to a Sonora Session. `DELETE` forgets the
/// invitation that friend sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invitation {
    pub code: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_play_from_an_app_that_knows_less_still_reads() {
        let play: Play =
            serde_json::from_str(r#"{"at":5,"provider":"tidal","track":"7","name":"Song"}"#)
                .unwrap();
        assert_eq!(play.key().track, "7");
        assert_eq!((play.heard_ms, play.counted), (None, false));
    }

    #[test]
    fn a_side_that_knows_of_more_than_history_is_still_understood() {
        let asked: Sync =
            serde_json::from_str(r#"{"since":3,"history":{"cleared":9},"favorites":{"added":[]}}"#)
                .unwrap();
        assert_eq!((asked.since, asked.history.cleared), (3, Some(9)));
        assert_eq!(serde_json::from_str::<Sync>("{}").unwrap(), Sync::default());
    }
}
