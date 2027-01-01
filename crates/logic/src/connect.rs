//! Playback shared with the account's other devices: what a start from one of them loads, what is
//! told of the queue here, and how a command looks before the device it went to confirms it.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use music::connect::{
    Collection, QueuedTrack, RECENT_QUEUE_LIMIT as PREVIOUS, Shuffle, Snapshot, Start,
    UPCOMING_QUEUE_LIMIT as UPCOMING,
};
use music::features::{Profiles, Radio};
use music::{Contributor, Features, ItemId, MusicApi, Track, TrackId};

use crate::origin::{Origin, Provenance, Whence};
use crate::queue::{Order, QueueKind, QueuePosition};

/// How long a volume or a play state asked of another device is shown before the device has
/// reported it. Reports still on their way when it was asked would otherwise undo it.
pub const HOLD: Duration = Duration::from_secs(5);
/// How close a reported position has to come to the one asked for to count as it.
pub const SEEK_MATCH: Duration = Duration::from_secs(2);

/// What a start loads: the collection to play, where in it, its origin, the queue window to
/// apply, and whether that window still misses songs.
pub type Loaded = (
    Vec<Track>,
    usize,
    Option<Origin>,
    Option<RemoteWindow>,
    bool,
);

/// A queue's past and current occurrences, its upcoming ones with their kinds, and its shuffle,
/// compared to learn whether the listener or playback changed it.
pub type Chosen = (
    Vec<String>,
    Option<String>,
    Vec<(String, QueueKind)>,
    Shuffle,
);

/// The actual history and upcoming order supplied by another device.
pub type RemoteWindow = (
    Vec<(Track, QueuedTrack)>,
    Option<QueuedTrack>,
    Vec<(Track, QueuedTrack)>,
);

/// Songs of the queue, each with the row other devices know it by.
type Rows = Vec<(Track, QueuedTrack)>;

/// A value asked of another device, shown in place of what it reports until it reports it.
pub struct Held<T> {
    pub device: String,
    pub value: T,
    pub asked: Instant,
}

impl<T> Held<T> {
    pub fn new(device: &str, value: T) -> Self {
        Self {
            device: device.to_owned(),
            value,
            asked: Instant::now(),
        }
    }

    /// Whether it still stands for `device`.
    pub fn holds(&self, device: &str) -> bool {
        self.holds_for(device, HOLD)
    }

    /// Whether it still stands for `device` when it may be shown for `hold`.
    pub fn holds_for(&self, device: &str, hold: Duration) -> bool {
        self.device == device && self.asked.elapsed() < hold
    }
}

/// Playback asked of another device, drawn in place of its reports until one shows it.
pub struct Shift {
    pub state: Arc<Snapshot>,
    /// What the device last reported, which [`Self::landed`] keeps. It is shown again when the hold runs out unconfirmed.
    pub reported: Arc<Snapshot>,
    /// Whether the asked track differs from the last reported one.
    pub new_track: bool,
    pub kind: Shifting,
    /// When it was asked, which a report has to postdate to confirm a position.
    pub asked: SystemTime,
    /// The ids of the songs the device was sent through one after another and has yet to report,
    /// the asked one last. It goes past them in this order, however late its reports arrive.
    way: Vec<String>,
}

/// What a predicted command does, which decides how a report confirms it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Shifting {
    /// Moves within a track, so only the asked position confirms it.
    Seek,
    /// Skips to another track and leaves the play state alone.
    Skip,
    /// Starts a track playing, so its play state stands over the reported one.
    Play,
    /// Changes what comes after the track and leaves everything else alone.
    Edit,
}

/// How long a device that is on the asked song has to report nothing more to count as done, when it
/// never told of every song on the way there.
const REST: Duration = Duration::from_secs(2);

impl Shift {
    /// What a command leads to. `before` is what was asked of the same device and is still held.
    pub fn new(
        kind: Shifting,
        state: Arc<Snapshot>,
        reported: Arc<Snapshot>,
        before: Option<&Self>,
    ) -> Self {
        let mut way = before.map_or_else(Vec::new, |before| before.way.clone());
        let id = current_id(&state);
        let last = way.last().map(String::as_str);
        if id != last.or_else(|| current_id(before.map_or(&*reported, |before| &*before.state))) {
            way.extend(id.map(str::to_owned));
        }
        Self {
            new_track: id != current_id(&reported),
            state,
            reported,
            kind,
            asked: SystemTime::now(),
            way,
        }
    }

    /// Whether the device has yet to come to the asked song.
    pub fn travels(&self) -> bool {
        self.new_track || !self.way.is_empty()
    }

    /// Whether the device has been on the asked song for a while without saying that it went past every
    /// other one. It tells only of the newest when several change quickly.
    pub fn rests(&self) -> bool {
        let past = |at: SystemTime| at.elapsed().is_ok_and(|since| since >= REST);
        !self.way.is_empty()
            && current_id(&self.reported) == current_id(&self.state)
            && self.reported.stamp.is_some_and(past)
            && past(self.asked)
    }

    /// Takes in what the device reports and answers whether that shows what was asked. The asked song
    /// does not count while the device has others to go past before it. Otherwise reaching another
    /// track is enough for a skip or a start. On the same track the device has to have measured, after
    /// the ask, a position between the asked one and where the asked clock has run to, so a seek it
    /// carried out late still counts.
    pub fn landed(&mut self, reported: &Arc<Snapshot>) -> bool {
        let before = std::mem::replace(&mut self.reported, reported.clone());
        let since = reported.live_position().abs_diff(before.live_position());
        // the same play told again is no step on the way
        if current_id(reported) != current_id(&before) || since > SEEK_MATCH {
            let passed = |id: &String| Some(id.as_str()) == current_id(reported);
            if let Some(at) = self.way.iter().position(passed) {
                self.way.drain(..=at);
            }
        }
        if self.kind == Shifting::Edit {
            // a report names only the first songs, and it knows an added one by a uid of its own
            let moved_on = current_id(reported) != current_id(&self.state);
            let ids = |state: &Snapshot| -> Vec<String> {
                state.upcoming.iter().map(|row| row.id.clone()).collect()
            };
            let (there, asked, before) = (ids(reported), ids(&self.state), ids(&before));
            // a report from before the edit can begin with the same songs
            let edited = there != before && there.iter().zip(&asked).all(|(a, b)| a == b);
            return moved_on || edited;
        }
        if !self.way.is_empty() || current_id(reported) != current_id(&self.state) {
            return false;
        }
        if self.new_track && self.kind != Shifting::Seek {
            return true;
        }
        let fresh = reported
            .stamp
            .is_some_and(|stamp| stamp + SEEK_MATCH >= self.asked);
        let live = reported.live_position();
        fresh
            && live + SEEK_MATCH >= self.state.position
            && live <= self.state.live_position() + SEEK_MATCH
    }

    /// The report with the asked track, queue and position drawn over it.
    pub fn over(&self, reported: &Arc<Snapshot>) -> Arc<Snapshot> {
        if self.kind == Shifting::Edit {
            return Arc::new(Snapshot {
                upcoming: self.state.upcoming.clone(),
                ..(**reported).clone()
            });
        }
        Arc::new(Snapshot {
            playing: match self.kind {
                Shifting::Play => self.state.playing,
                Shifting::Seek | Shifting::Skip | Shifting::Edit => reported.playing,
            },
            volume: reported.volume,
            shuffle: reported.shuffle,
            repeat: reported.repeat,
            autoplay: reported.autoplay,
            ..(*self.state).clone()
        })
    }
}

/// How many of the queue's next songs the engine playing them is told of: those before the first
/// one the provider cannot play, such as a local file, and at most [`UPCOMING`].
pub fn lined_up(queue: &Order<Origin>) -> usize {
    queue
        .upcoming()
        .take_while(|track| track.id.as_ref().is_some_and(|id| id.provider().is_some()))
        .count()
        .min(UPCOMING)
}

/// Returns the tail of the provider's play history in chronological order.
pub fn recent_queue(queue: &Order<Origin>) -> Vec<QueuedTrack> {
    let mut previous: Vec<_> = queue.connect_previous().rev().take(PREVIOUS).collect();
    previous.reverse();
    previous
}

/// The songs of `queue` before and behind the ones `state` tells of, among those that are `owned`. Another
/// device tells only some of a long queue, up to `most` coming songs, so one that comes back would lose the
/// rest. Both are empty unless this is the same queue.
pub fn untold<O: Provenance>(
    queue: &Order<O>,
    state: &Snapshot,
    most: usize,
    owned: impl Fn(&Track, &QueuedTrack) -> bool,
) -> (Rows, Rows) {
    // the rest of a collection is read from the provider
    if state.context.is_some() || state.track.is_none() {
        return Default::default();
    }
    let rows = queue.connect_previous().chain(queue.connect_current());
    let songs = queue.tracks().filter(|track| track.provider_id().is_some());
    let mut own: Vec<_> = songs
        .zip(rows.chain(queue.connect_upcoming()))
        .filter(|(track, row)| owned(track, row))
        .map(|(track, row)| (track.clone(), row))
        .collect();
    let place = |told: &[&QueuedTrack]| {
        let same = |own: &[(Track, QueuedTrack)]| {
            let mut pairs = own.iter().zip(told);
            pairs.all(|((_, own), told)| own.id == told.id)
        };
        own.windows(told.len()).position(same)
    };
    let ahead = state.track.iter().chain(&state.upcoming);
    let told: Vec<_> = state.previous.iter().chain(ahead).collect();
    let ahead = &told[state.previous.len()..];
    let (from, to) = match place(&told) {
        Some(at) if ahead.len() < told.len() => (at, at + told.len()),
        // what was played there is not what was played here
        _ => match place(ahead) {
            Some(at) => (0, at + ahead.len()),
            None => return Default::default(),
        },
    };
    let behind = own.split_off(match state.upcoming.len() == most {
        true => to,
        false => own.len(),
    });
    own.truncate(from);
    (own, behind)
}

/// The collection a track was queued from, as the device network names it. `None` for one it has
/// no name for, such as an artist or a radio.
pub fn collection_of(origin: &Origin) -> Option<Collection> {
    match origin.whence {
        Whence::Album => Some(Collection::Album(origin.id.to_string())),
        Whence::Playlist => Some(Collection::Playlist(origin.id.to_string())),
        Whence::Saved => Some(Collection::Saved),
        _ => None,
    }
}

/// Reads a track and, when `adder` is someone the Jam does not list, who they are.
pub async fn read_track(
    client: Arc<dyn MusicApi>,
    features: Features,
    id: String,
    adder: Option<String>,
) -> Result<(Track, Option<(String, Arc<Contributor>)>)> {
    let track = client.track(&id).await?;
    let person = match adder {
        Some(adder) => person(&features, adder).await,
        None => None,
    };
    Ok((track, person))
}

/// Who someone is that a queue names by an id the Jam's members do not list, keyed by that id.
pub async fn person(features: &Features, id: String) -> Option<(String, Arc<Contributor>)> {
    match features.get::<dyn Profiles>()?.account(&id).await {
        Ok(account) => Some((id, Arc::new(account))),
        Err(error) => {
            log::warn!("connect: cannot read who queued a track: {error:#}");
            None
        }
    }
}

/// Reads in what a start names: the collection if it has one the track is in, otherwise the
/// track and the tracks that follow it. `features` are the provider's, which pick where a
/// collection's radio comes from. A handover reads only its current song beyond what is known,
/// so it plays at once, and says whether songs are missing for `Devices::fill` to read. `songs` are those of
/// the listener's library when the app holds them all, which spares reading them for [`Collection::Saved`].
pub async fn load(
    client: Arc<dyn MusicApi>,
    features: Features,
    start: Start,
    mut known: HashMap<String, Track>,
    songs: Option<Arc<Vec<Track>>>,
) -> Result<Loaded> {
    let Start {
        state: start,
        preserve_queue,
        restart,
    } = start;
    let (tracks, origin) = if restart {
        match &start.context {
            Some(Collection::Album(id)) => {
                let origin = Origin::album(ItemId::provider(id.as_str()));
                (client.album_tracks(id).await?, Some(origin))
            }
            Some(Collection::Playlist(id)) => (
                client.playlist_tracks(id).await?,
                Some(Origin::playlist(ItemId::provider(id.as_str()))),
            ),
            Some(Collection::Saved) => {
                let playing = start.track.as_ref().map(|row| row.id.as_str());
                let holds = |songs: &Arc<Vec<Track>>| {
                    songs.iter().any(|track| track.provider_id() == playing)
                };
                let tracks = match songs.filter(holds) {
                    Some(songs) => Arc::unwrap_or_clone(songs),
                    None => client.saved_tracks().await?,
                };
                (tracks, Some(Origin::saved()))
            }
            // a radio that was refused elsewhere plays here: its seed, then what the station brings
            Some(Collection::Radio(id)) => {
                let mut tracks = match features.get::<dyn Radio>() {
                    Some(radio) => radio
                        .track_radio(id, None)
                        .await
                        .map(|(tracks, _)| tracks)
                        .unwrap_or_default(),
                    None => Vec::new(),
                };
                tracks.retain(|track| track.playable && track.provider_id() != Some(id));
                tracks.insert(0, client.track(id).await?);
                (tracks, Some(Origin::radio(&TrackId::Provider(id.clone()))))
            }
            Some(Collection::CollectionRadio(seed, id)) => {
                let origin = Origin::collection_radio(*seed, ItemId::provider(id.as_str()));
                // the other device's playback carries on here as it was, so it is taken as chosen
                let (tracks, _) = origin.load(&*client, &features, false).await?;
                (tracks, Some(origin))
            }
            None => (Vec::new(), None),
        }
    } else {
        (Vec::new(), None)
    };

    known.extend(
        tracks
            .iter()
            .filter_map(|track| Some((track.provider_id()?.to_owned(), track.clone()))),
    );
    let accepts = |track: &Track| {
        start
            .track
            .as_ref()
            .is_none_or(|listed| track.provider_id() == Some(listed.id.as_str()))
    };
    let index = start
        .index
        .filter(|at| tracks.get(*at).is_some_and(accepts))
        .or_else(|| {
            let mut matches = tracks
                .iter()
                .enumerate()
                .filter(|(_, track)| accepts(track));
            let (index, _) = matches.next()?;
            (start.track.is_none() || matches.next().is_none()).then_some(index)
        });
    let resolved = if preserve_queue || index.is_none() {
        let ids: Vec<_> = start
            .previous
            .iter()
            .chain(&start.track)
            .chain(&start.upcoming)
            .map(|track| track.id.clone())
            .collect();
        let read = match restart {
            true => start.track.iter().map(|track| track.id.clone()).collect(),
            false => ids.clone(),
        };
        resolve_queue(&*client, &mut known, read).await;
        ids.iter().map(|id| known.get(id).cloned()).collect()
    } else {
        Vec::new()
    };
    let gaps = restart && resolved.iter().any(Option::is_none);
    let (tracks, index) = if restart {
        match index {
            Some(index) => (tracks, index),
            None => {
                anyhow::ensure!(
                    start.track.is_some()
                        && resolved
                            .get(start.previous.len())
                            .is_some_and(Option::is_some),
                    "cannot load the transferred current track"
                );
                let index = resolved.iter().take(start.previous.len()).flatten().count();
                let tracks: Vec<_> = resolved.iter().flatten().cloned().collect();
                (tracks, index)
            }
        }
    } else {
        (Vec::new(), 0)
    };
    let window = preserve_queue.then(|| {
        let mut resolved = resolved.into_iter();
        let past = resolved
            .by_ref()
            .take(start.previous.len())
            .zip(&start.previous)
            .filter_map(|(track, listed)| Some((track?, listed.clone())))
            .collect();
        // The current song has its own slot in the resolver, outside history and upcoming.
        if start.track.is_some() {
            resolved.next();
        }
        let next = resolved
            .zip(&start.upcoming)
            .filter_map(|(track, listed)| Some((track?, listed.clone())))
            .collect();
        (past, start.track.clone(), next)
    });

    Ok((tracks, index, origin, window, gaps))
}

/// Fetches each missing song once, concurrently, then reconstructs the requested order.
/// Repeated occurrences share metadata; an unavailable song remains an explicit gap.
pub async fn resolve_queue(
    client: &dyn MusicApi,
    known: &mut HashMap<String, Track>,
    ids: Vec<String>,
) -> Vec<Option<Track>> {
    let mut requested = HashSet::new();
    let missing: Vec<_> = ids
        .iter()
        .filter(|id| !known.contains_key(*id) && requested.insert(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        match client.tracks_by_id(&missing).await {
            Ok(tracks) => known.extend(tracks),
            Err(error) => log::warn!("connect: cannot read queue tracks: {error:#}"),
        }
    }
    ids.iter().map(|id| known.get(id).cloned()).collect()
}

/// The queue's occurrences by section and its shuffle, with why each upcoming one is there,
/// leaving out the autoplay suggestions, which arrive on their own while a handover's songs load
/// and change nothing the listener or playback did. A skip shows as the current occurrence
/// changing.
pub fn chosen(queue: &Order<Origin>) -> Chosen {
    let uid = |at| queue.uid(at).map(str::to_owned);
    let past = (0..queue.past().len())
        .filter_map(|at| uid(QueuePosition::Past(at)))
        .collect();
    let upcoming = (0..queue.upcoming().len())
        .map(QueuePosition::Upcoming)
        .filter_map(|at| Some((uid(at)?, queue.kind(at)?)))
        .filter(|(_, kind)| *kind != QueueKind::Suggested)
        .collect();
    (
        past,
        uid(QueuePosition::Current),
        upcoming,
        queue.shuffle_mode(),
    )
}

/// Shows `state` as playing or paused from where it is now.
pub fn hold_playing(state: &mut Arc<Snapshot>, playing: bool) {
    let position = state.live_position();
    let state = Arc::make_mut(state);
    state.position = position;
    state.stamp = Some(SystemTime::now());
    state.playing = playing;
}

/// The id of the track `state` plays.
pub fn current_id(state: &Snapshot) -> Option<&str> {
    state.track.as_ref().map(|track| track.id.as_str())
}

/// `state` playing from `at`, measured now.
pub fn seeked(state: &Snapshot, at: Duration) -> Snapshot {
    Snapshot {
        position: at,
        stamp: Some(SystemTime::now()),
        ..state.clone()
    }
}

/// `state` moved on to the first track of its upcoming queue, or `None` when that is empty.
pub fn skipped_forward(state: &Snapshot) -> Option<Snapshot> {
    let mut next = state.clone();
    if next.upcoming.is_empty() {
        return None;
    }
    let track = next.upcoming.remove(0);
    next.previous.extend(next.track.replace(track));
    next.index = None;
    Some(seeked(&next, Duration::ZERO))
}

/// `state` back on the track it played before, or `None` when it names none.
pub fn skipped_back(state: &Snapshot) -> Option<Snapshot> {
    let mut back = state.clone();
    let track = back.previous.pop()?;
    if let Some(current) = back.track.replace(track) {
        back.upcoming.insert(0, current);
    }
    back.index = None;
    Some(seeked(&back, Duration::ZERO))
}

/// `state` once a start of `asked` took over, with the track it played moved into its history.
/// `None` when the start names no track, since the device picks one itself then.
pub fn started(state: &Snapshot, asked: &Snapshot) -> Option<Snapshot> {
    asked.track.as_ref()?;
    let mut previous = state.previous.clone();
    previous.extend(state.track.clone());
    Some(seeked(
        &Snapshot {
            previous,
            volume: state.volume,
            shuffle: asked.shuffle.or(state.shuffle),
            repeat: state.repeat,
            autoplay: state.autoplay,
            ..asked.clone()
        },
        asked.position,
    ))
}

/// `state` once it jumped to `row` of its queue, ahead when `forward` and back otherwise, with
/// the rows it passed moved over to the other side. `None` when the row is no longer there.
pub fn jumped(state: &Snapshot, row: &QueuedTrack, forward: bool) -> Option<Snapshot> {
    let same = |listed: &QueuedTrack| match row.uid.is_empty() {
        true => listed.id == row.id,
        false => listed.uid == row.uid,
    };
    let mut jump = state.clone();
    match forward {
        true => {
            let at = jump.upcoming.iter().position(same)?;
            let mut passed: Vec<_> = jump.upcoming.drain(..=at).collect();
            let track = passed.pop()?;
            jump.previous.extend(jump.track.replace(track));
            jump.previous.extend(passed);
        }
        false => {
            let at = jump.previous.iter().rposition(same)?;
            let mut later: Vec<_> = jump.previous.drain(at..).collect();
            let track = later.remove(0);
            later.extend(jump.track.replace(track));
            jump.upcoming.splice(0..0, later);
        }
    }
    jump.index = None;
    jump.playing = true;
    Some(seeked(&jump, Duration::ZERO))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue(ids: &[&str]) -> Arc<Snapshot> {
        let row = |id: &&str| QueuedTrack::new((*id).to_owned(), false);
        Arc::new(Snapshot {
            upcoming: ids.iter().map(row).collect(),
            ..Snapshot::default()
        })
    }

    /// A device on the song `id`, `at` seconds into it as of now.
    fn on(id: &str, at: u64) -> Arc<Snapshot> {
        Arc::new(Snapshot {
            track: Some(QueuedTrack::new(id.to_owned(), false)),
            playing: true,
            position: Duration::from_secs(at),
            stamp: Some(SystemTime::now()),
            ..Snapshot::default()
        })
    }

    /// The last of the skips through the songs `ids`, asked of a device that is on `a`.
    fn skips(ids: &[&str]) -> Shift {
        let ask = |before: Option<Shift>, id: &&str| {
            let shift = Shift::new(Shifting::Skip, on(id, 0), on("a", 60), before.as_ref());
            Some(shift)
        };
        ids.iter().fold(None, ask).unwrap()
    }

    #[test]
    fn a_queue_that_comes_back_keeps_the_songs_that_were_not_told() {
        let song = |at: usize| Track {
            id: Some(TrackId::Provider(at.to_string())),
            ..Track::default()
        };
        let mut own = Order::<Origin>::new(false);
        own.start((0..100).map(song).collect(), 30, None);
        let rows = |from: usize, to: usize| -> Vec<_> {
            let row = |at: usize| QueuedTrack::new(at.to_string(), false);
            (from..to).map(row).collect()
        };
        // the song `at` with the `past` ones before it and the `next` ones after it
        let told = |at: usize, past: usize, next: usize| Snapshot {
            previous: rows(at - past, at),
            track: rows(at, at + 1).pop(),
            upcoming: rows(at + 1, at + 1 + next),
            ..Snapshot::default()
        };
        let kept = |state: &Snapshot| {
            let (before, behind) = untold(&own, state, 50, |_, _| true);
            let ids = |songs: Vec<(Track, QueuedTrack)>| -> Vec<usize> {
                let ids = songs.into_iter().map(|(_, row)| row.id.parse());
                ids.collect::<Result<_, _>>().unwrap()
            };
            (ids(before), ids(behind))
        };
        let all = |from: usize, to: usize| (from..to).collect::<Vec<_>>();

        assert_eq!(kept(&told(30, 10, 50)), (all(0, 20), all(81, 100)));
        // the other device went on by two songs, or back by two
        assert_eq!(kept(&told(32, 10, 50)), (all(0, 22), all(83, 100)));
        assert_eq!(kept(&told(28, 8, 50)), (all(0, 20), all(79, 100)));
        // it told of every coming song, or some were removed from the end there
        assert_eq!(kept(&told(70, 10, 29)), (all(0, 60), vec![]));
        assert_eq!(kept(&told(70, 10, 20)), (all(0, 60), vec![]));

        // other songs were played there
        let mut other = told(30, 10, 50);
        other.previous.swap(0, 1);
        assert_eq!(kept(&other), (vec![], all(81, 100)));
        assert_eq!(kept(&told(30, 0, 50)), (vec![], all(81, 100)));
        // other songs come there
        let mut other = told(30, 10, 50);
        other.upcoming.swap(0, 1);
        assert_eq!(kept(&other), (vec![], vec![]));
        let album = Snapshot {
            context: Some(Collection::Album("album".into())),
            ..told(30, 10, 50)
        };
        assert_eq!(kept(&album), (vec![], vec![]));
        assert_eq!(kept(&Snapshot::default()), (vec![], vec![]));
    }

    #[test]
    fn a_report_from_the_way_there_does_not_confirm_the_way_back() {
        let mut shift = skips(&["b", "c", "d", "c", "b"]);
        // the device says again where it was before, then goes past the songs
        for (id, at) in [("a", 61), ("b", 0), ("b", 0), ("c", 0), ("d", 0), ("c", 0)] {
            assert!(!shift.landed(&on(id, at)), "{id}");
        }
        assert!(shift.landed(&on("b", 0)));

        let mut back = skips(&["b", "a"]);
        assert!(!back.landed(&on("a", 61)) && !back.landed(&on("b", 0)));
        assert!(back.travels());
        assert!(back.landed(&on("a", 0)));
    }

    #[test]
    fn a_device_that_told_of_its_last_song_only_has_arrived_once_it_rests() {
        let mut shift = skips(&["b", "c", "b"]);
        assert!(!shift.landed(&on("b", 0)) && !shift.rests());
        let past = SystemTime::now().checked_sub(REST).unwrap();
        shift.asked = past;
        assert!(!shift.rests());
        Arc::make_mut(&mut shift.reported).stamp = Some(past);
        assert!(shift.rests());
        // one that rests on another song is still on its way
        shift.landed(&on("c", 0));
        Arc::make_mut(&mut shift.reported).stamp = Some(past);
        assert!(!shift.rests());
    }

    #[test]
    fn a_report_from_before_an_edit_does_not_confirm_it() {
        let before = queue(&["a", "b"]);
        for (asked, confirmed) in [
            (queue(&[]), queue(&[])),
            (queue(&["a"]), queue(&["a"])),
            (queue(&["a", "b", "c"]), queue(&["a", "b", "c"])),
        ] {
            let mut shift = Shift::new(Shifting::Edit, asked, before.clone(), None);
            assert!(!shift.landed(&before));
            assert!(shift.landed(&confirmed));
        }
    }
}
