//! The player of another device of the listener, which the app shows and controls in place of the
//! phone's own while that device is the chosen one.
//!
//! The [`Stage`] stands between the player and the app. It lets the phone's own word through or tells
//! what the other device plays, and what the listener taps goes to whichever of them is on it. A tap
//! shows at once what it will lead to, and the word of the other device follows.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use account::{Device, Elsewhere, Order, Song, Spot};
use logic::queue::QueuePlacement;
use music::cover::is_public;
use tokio::sync::mpsc::UnboundedSender;

use super::{
    Command, Handle, Listener, Playback, PlayerNotice, Problem, Queue, Queued, QueuedAs, Repeat,
    SessionNotice, Shown, Status, Together, millis,
};
use crate::connect::PlaybackDeviceKind;
use crate::models;
use crate::session::Accounts;

/// How long a song that was asked for may take to play there, before what the device tells counts
/// again.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long the listener may look away before a paused device is not the chosen one any more.
const ABSENT: Duration = Duration::from_secs(10 * 60);
/// How many songs behind the chosen one go to another device, and how many before it.
const AHEAD: usize = 500;
const BEHIND: usize = 20;

/// One line of the device list, which is this phone or another Sonora app of the listener.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct DeviceRow {
    /// Nothing for this phone, which the app names itself.
    pub id: Option<i64>,
    /// What the listener knows it by. Empty for this phone.
    pub name: String,
    pub kind: PlaybackDeviceKind,
    /// Whether playback is there, playing or paused.
    pub current: bool,
    /// Whether playback is on its way there.
    pub pending: bool,
    /// Whether playback can move there or already is there.
    pub reachable: bool,
    pub note: Option<DeviceNote>,
}

/// What the device list says below the name of a device.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum DeviceNote {
    /// The music plays there right now.
    Playing,
    /// It is not signed in to the service of this name, which the music is from.
    SignedOut { service: String },
    /// It is signed in to another account with that service.
    OtherAccount { service: String },
    /// What plays here only plays here, such as a station.
    Fixed,
}

/// The device that has playback in place of this phone, as the player shows it.
#[derive(Clone, Debug, PartialEq, uniffi::Record)]
pub struct AwayDevice {
    pub id: i64,
    pub name: String,
    pub kind: PlaybackDeviceKind,
    /// In percent, where the device lets others change it.
    pub volume: Option<u8>,
}

/// What the chosen device plays.
struct View {
    state: Elsewhere,
    /// When `state` was right.
    since: Instant,
    /// Whether the song is the phone's own and the device has not been given it yet.
    ours: bool,
    /// Until when the song that was asked for may still be on its way.
    due: Option<Instant>,
}

#[derive(Default)]
struct State {
    /// The last device that played, as the account told of it, and when.
    found: Option<(Elsewhere, Instant)>,
    devices: Vec<Device>,
    chosen: Option<Device>,
    view: Option<View>,
    /// Whether the next word is the first one of a connection.
    fresh: bool,
    /// When the listener last looked away from the app.
    left: Option<Instant>,
}

impl State {
    /// How far into its song the device in `view` is.
    fn position(&self) -> u64 {
        let Some(view) = &self.view else { return 0 };
        position(&view.state, view.since)
    }
}

fn position(state: &Elsewhere, since: Instant) -> u64 {
    let moved = match state.playing {
        true => millis(since.elapsed()),
        false => 0,
    };
    let at = state.position_ms + moved;
    match state.song.duration_ms {
        0 => at,
        length => at.min(length),
    }
}

pub(crate) struct Stage {
    /// The app.
    listener: Arc<dyn Listener>,
    /// What the phone's own player told last.
    shown: Arc<Mutex<Shown>>,
    taps: Arc<AtomicU64>,
    accounts: Arc<Accounts>,
    /// Takes the orders to the account.
    orders: UnboundedSender<(i64, Order)>,
    state: Mutex<State>,
}

impl Stage {
    pub(super) fn new(
        listener: Arc<dyn Listener>,
        shown: Arc<Mutex<Shown>>,
        taps: Arc<AtomicU64>,
        accounts: Arc<Accounts>,
        orders: UnboundedSender<(i64, Order)>,
    ) -> Self {
        Self {
            listener,
            shown,
            taps,
            accounts,
            orders,
            state: Mutex::new(State {
                fresh: true,
                ..State::default()
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn own(&self) -> (Playback, Queue, Option<i64>) {
        let shown = self.shown.lock().unwrap_or_else(PoisonError::into_inner);
        let mut playback = shown.playback.clone();
        playback.count(shown.since.map_or(Duration::ZERO, |since| since.elapsed()));
        (playback, shown.queue.clone(), shown.began)
    }

    /// Takes in that the connection is a new one. A device that is paused then is not chosen any more once
    /// the listener was away for [`ABSENT`], since they may be anywhere by now.
    pub fn opened(&self) {
        let mut state = self.state();
        let away = state.left.take().map(|left| left.elapsed());
        if away.is_some_and(|away| away >= ABSENT) {
            (state.chosen, state.view) = (None, None);
        }
        state.fresh = true;
    }

    /// Takes in that the listener looks away from the app.
    pub fn left(&self) {
        self.state().left = Some(Instant::now());
    }

    /// Takes in what the last of the other devices plays. One that sets out to play while the phone is
    /// silent is chosen by that.
    pub fn found(&self, found: Option<Elsewhere>) {
        let busy = self.own().0.wants_play();
        let mut state = self.state();
        let fresh = std::mem::take(&mut state.fresh);
        let before = state.found.take();
        let now = Instant::now();
        if let Some(found) = &found {
            let went_on = before
                .as_ref()
                .is_some_and(|(before, _)| before.playing && before.id == found.id);
            let device = state.devices.iter().find(|device| device.id == found.id);
            let device = device.cloned().unwrap_or_else(|| Device {
                id: found.id,
                name: found.device.clone(),
                kind: String::new(),
                about: None,
            });
            if found.playing && !busy && (fresh || !went_on) {
                state.chosen = Some(device);
            }
        }
        state.found = found.map(|found| (found, now));
        self.follow(&mut state);
        drop(state);
        self.show();
    }

    /// Brings the view up to what the chosen device told, unless a song that was asked for is due.
    fn follow(&self, state: &mut State) {
        let Some(chosen) = &state.chosen else {
            state.view = None;
            return;
        };
        let theirs = state
            .found
            .as_ref()
            .filter(|(found, _)| found.id == chosen.id);
        match (theirs, &mut state.view) {
            (Some((found, since)), Some(view)) => {
                let waits = view.due.is_some_and(|due| Instant::now() < due);
                let arrived = found.song.track == view.state.song.track && found.playing;
                if !waits || arrived {
                    *view = View {
                        state: found.clone(),
                        since: *since,
                        ours: false,
                        due: None,
                    };
                }
            }
            (Some((found, since)), None) => {
                state.view = Some(View {
                    state: found.clone(),
                    since: *since,
                    ours: false,
                    due: None,
                });
            }
            // its queue ran out, or it has not played yet
            (None, Some(view)) if !view.ours && view.due.is_none() => {
                view.state.position_ms = position(&view.state, view.since);
                view.state.playing = false;
            }
            (None, _) => {}
        }
    }

    /// Takes in which devices are connected. A chosen one that is gone gives the player back.
    pub fn connected(&self, devices: Vec<Device>) {
        let mut state = self.state();
        let gone = state
            .chosen
            .as_ref()
            .is_some_and(|chosen| devices.iter().all(|device| device.id != chosen.id));
        state.devices = devices;
        if gone {
            state.chosen = None;
            state.view = None;
        }
        drop(state);
        if gone {
            self.show();
        }
    }

    pub fn devices(&self) -> Vec<DeviceRow> {
        let state = self.state();
        if state.devices.is_empty() {
            return Vec::new();
        }
        let chosen = state.chosen.as_ref().map(|chosen| chosen.id);
        let here = DeviceRow {
            id: None,
            name: String::new(),
            kind: PlaybackDeviceKind::Phone,
            current: chosen.is_none(),
            pending: false,
            reachable: true,
            note: None,
        };
        let row = |device: &Device| {
            let found = state.found.as_ref().map(|(found, _)| found);
            let found = found.filter(|found| found.id == device.id);
            DeviceRow {
                id: Some(device.id),
                name: account::called(&device.name).to_owned(),
                kind: kind(device),
                current: chosen == Some(device.id),
                pending: false,
                reachable: true,
                note: found
                    .is_some_and(|found| found.playing)
                    .then_some(DeviceNote::Playing),
            }
        };
        std::iter::once(here)
            .chain(state.devices.iter().map(row))
            .collect()
    }

    /// Whether the app shows another device, and whether that one plays.
    pub fn away(&self) -> Option<bool> {
        let state = self.state();
        state.chosen.as_ref()?;
        Some(state.view.as_ref().is_some_and(|view| view.state.playing))
    }

    /// Gives the player back to the phone.
    pub fn come_back(&self) {
        let mut state = self.state();
        state.chosen = None;
        state.view = None;
        drop(state);
        self.show();
    }

    /// Chooses the device `id`. Music that plays here goes on there, which the caller stops here when
    /// this answers true. Without music the song on show stays, and plays there once it is asked to.
    pub fn choose(&self, id: i64) -> bool {
        let (own, queue, began) = self.own();
        let mut state = self.state();
        let Some(device) = state.devices.iter().find(|device| device.id == id).cloned() else {
            return false;
        };
        let theirs = state
            .found
            .as_ref()
            .is_some_and(|(found, _)| found.id == id);
        let moves = own.wants_play();
        state.chosen = Some(device.clone());
        state.view = None;
        if moves || !theirs {
            state.view = own.track.as_ref().map(|track| View {
                state: Elsewhere {
                    id,
                    song: song_of(track),
                    device: device.name,
                    position_ms: own.position_ms,
                    playing: moves,
                    next: queue
                        .upcoming
                        .iter()
                        .map(|song| song_of(&song.track))
                        .collect(),
                    began,
                    shuffle: false,
                    repeat: repeat_there(own.repeat),
                    volume: None,
                    details: None,
                },
                since: Instant::now(),
                ours: true,
                due: None,
            });
        }
        self.follow_choice(&mut state);
        if moves {
            self.hand_over(&mut state);
        }
        drop(state);
        self.show();
        moves
    }

    /// Fills the view of a device that was just chosen with what it plays, unless a song goes there.
    fn follow_choice(&self, state: &mut State) {
        if state.view.is_none() {
            self.follow(state);
        }
    }

    /// Gives the chosen device the song and the queue in the view, from where they are.
    fn hand_over(&self, state: &mut State) {
        let position_ms = state.position();
        let Some(view) = &mut state.view else { return };
        let songs = std::iter::once(&view.state.song)
            .chain(view.state.next.iter().take(AHEAD))
            .cloned()
            .collect();
        view.ours = false;
        view.due = Some(Instant::now() + PATIENCE);
        view.state.playing = true;
        view.state.position_ms = position_ms;
        view.since = Instant::now();
        let order = Order::Start {
            songs,
            index: 0,
            position_ms,
            shuffled: false,
            began: view.state.began,
            state: None,
        };
        self.orders.send((view.state.id, order)).ok();
    }

    /// Has the chosen device play at `percent` of its volume.
    pub fn set_volume(&self, percent: u8) {
        let mut state = self.state();
        let Some(id) = state.chosen.as_ref().map(|device| device.id) else {
            return;
        };
        let order = Order::Volume { percent };
        let at = state.position();
        foresee(&mut state, id, &order, at);
        self.orders.send((id, order)).ok();
        drop(state);
        self.show();
    }

    /// An order did not reach the device, so the phone has its own player again.
    pub fn lost(&self) {
        let name = self.state().chosen.as_ref().map(|device| {
            let name = account::called(&device.name);
            name.to_owned()
        });
        self.come_back();
        if let Some(device) = name {
            self.listener.problem(Problem::DeviceLost { device });
        }
    }

    /// Has the clock of the app go on, which stops for a song it hears nothing of.
    pub fn tick(&self) {
        let mut state = self.state();
        if state
            .view
            .as_ref()
            .is_some_and(|view| view.due.is_some_and(|due| due <= Instant::now()))
        {
            // the song never came, so what the device told last counts
            if let Some(view) = &mut state.view {
                view.due = None;
            }
            self.follow(&mut state);
            drop(state);
            return self.show();
        }
        let told = state
            .view
            .as_ref()
            .filter(|view| view.state.playing && view.due.is_none());
        let told = told.map(|view| (state.position(), view.state.song.duration_ms));
        drop(state);
        if let Some((position, duration)) = told {
            self.listener.progress(position, duration);
        }
    }

    /// What the chosen device plays, as the player shows it, with the number of the last tap.
    fn view(&self) -> Option<(Playback, Queue)> {
        let own = self.own().0;
        let state = self.state();
        let chosen = state.chosen.as_ref()?;
        let mut playback = Playback {
            autoplay: own.autoplay,
            tap: self.taps.load(Ordering::Relaxed),
            away: Some(AwayDevice {
                id: chosen.id,
                kind: kind(chosen),
                name: account::called(&chosen.name).to_owned(),
                volume: state.view.as_ref().and_then(|view| view.state.volume),
            }),
            ..Playback::default()
        };
        let Some(view) = &state.view else {
            return Some((playback, Queue::default()));
        };
        let there = &view.state;
        let slug = self.accounts.slug_like(&there.song.provider);
        let slug = slug.unwrap_or_else(|| there.song.provider.clone());
        let copier = self.accounts.copier(&slug);
        let track = copier.track(&account::track(&there.song));
        playback.position_ms = state.position();
        playback.duration_ms = there.song.duration_ms;
        playback.status = match (there.playing, view.due) {
            (true, Some(_)) => Status::Loading,
            (true, None) => Status::Playing,
            (false, _) => Status::Paused,
        };
        playback.shuffle = there.shuffle;
        playback.repeat = repeat_here(there.repeat);
        playback.has_next = true;
        playback.has_previous = true;
        playback.track = Some(track.clone());
        let upcoming = there.next.iter().enumerate();
        let queue = Queue {
            current: Some(track),
            upcoming: upcoming
                .map(|(place, song)| Queued {
                    uid: format!("{place} {}", song.track),
                    track: copier.track(&account::track(song)),
                    reason: QueuedAs::Context,
                })
                .collect(),
            ..Queue::default()
        };
        Some((playback, queue))
    }

    /// Tells the app what is on the stage.
    fn show(&self) {
        let (playback, queue) = self.view().unwrap_or_else(|| {
            let (mut playback, queue, _) = self.own();
            // The app waits for the number of its last tap, which another device took.
            playback.tap = self.taps.load(Ordering::Relaxed);
            (playback, queue)
        });
        self.listener.playback(playback);
        self.listener.queue(queue);
    }

    pub fn playback(&self) -> Option<Playback> {
        self.view().map(|(playback, _)| playback)
    }

    pub fn queue(&self) -> Option<Queue> {
        self.view().map(|(_, queue)| queue)
    }

    /// Sends `command` to the chosen device and shows what it leads to. Answers false for one that is
    /// about the phone's own player, or while that is on the stage.
    pub fn takes(&self, command: &Command) -> bool {
        let taken = self.pass(command);
        if taken {
            self.show();
        }
        taken
    }

    fn pass(&self, command: &Command) -> bool {
        let mut state = self.state();
        let Some(id) = state.chosen.as_ref().map(|device| device.id) else {
            return false;
        };
        let at = state.position();
        if state.view.as_ref().is_some_and(|view| view.ours) {
            match command {
                Command::Toggle | Command::Resume => {
                    self.hand_over(&mut state);
                    return true;
                }
                Command::Seek(to) => {
                    if let Some(view) = &mut state.view {
                        view.state.position_ms = millis(*to);
                    }
                    return true;
                }
                _ => {}
            }
        }
        let playing = state.view.as_ref().is_some_and(|view| view.state.playing);
        let command = match command {
            Command::Toggle if playing => &Command::Pause,
            Command::Toggle => &Command::Resume,
            command => command,
        };
        let Some(order) = order(command, state.view.as_ref()) else {
            // nothing else of the player is about its own song while another one is on the stage
            return matches!(
                command,
                Command::Jump(_) | Command::Remove(_) | Command::Move(..) | Command::PutBack(_)
            );
        };
        foresee(&mut state, id, &order, at);
        self.orders.send((id, order)).ok();
        true
    }
}

/// What `command` is for the device in `view`, or nothing when it is not about that.
fn order(command: &Command, view: Option<&View>) -> Option<Order> {
    let next = view.map(|view| &view.state.next);
    // A uid of the queue shown here starts with its place.
    let placed = |uid: &str| {
        let place: usize = uid.split(' ').next()?.parse().ok()?;
        Some((place, next?.get(place)?.track.clone()))
    };
    let songs = |slug: &str, tracks: &[music::Track]| -> Vec<Song> {
        tracks
            .iter()
            .map(|track| account::song(slug, track))
            .collect()
    };
    Some(match command {
        Command::Pause => Order::Pause,
        Command::Resume => Order::Resume,
        Command::Next => Order::Next,
        Command::Previous | Command::StepBack => Order::Previous,
        Command::Seek(to) => Order::Seek {
            position_ms: millis(*to),
        },
        Command::Shuffle(on) => Order::Shuffle { on: *on },
        Command::Repeat(repeat) => Order::Repeat {
            repeat: repeat_there(*repeat),
        },
        Command::Jump(uid) => {
            let (place, track) = placed(uid)?;
            Order::Jump {
                place,
                track,
                uid: None,
            }
        }
        Command::Remove(uid) => {
            let (place, track) = placed(uid)?;
            Order::Remove {
                place,
                track,
                uid: None,
            }
        }
        Command::Move(from, gap) => Order::Move {
            from: *from,
            gap: *gap,
            track: next?.get(*from)?.track.clone(),
            uid: None,
        },
        Command::ClearUpcoming => Order::Clear,
        Command::Play {
            slug,
            tracks,
            index,
            ..
        } => {
            let first = index.saturating_sub(BEHIND);
            let last = (index + AHEAD).min(tracks.len());
            Order::Start {
                songs: songs(slug, tracks.get(first..last)?),
                index: index - first,
                position_ms: 0,
                shuffled: false,
                began: None,
                state: None,
            }
        }
        Command::PlayAny {
            slug,
            tracks,
            shuffled,
            opener,
            ..
        } => Order::Start {
            songs: songs(slug, &tracks[..tracks.len().min(AHEAD)]),
            index: opener.unwrap_or_default().min(AHEAD - 1),
            position_ms: 0,
            shuffled: *shuffled,
            began: None,
            state: None,
        },
        Command::Radio(tuned) => Order::Start {
            songs: songs(&tuned.slug, &tuned.opener),
            index: 0,
            position_ms: 0,
            shuffled: false,
            began: None,
            state: None,
        },
        Command::Complete { slug, rest, .. } => Order::Queue {
            songs: songs(slug, &rest[..rest.len().min(AHEAD)]),
            spot: Spot::Last,
            gap: None,
        },
        Command::Place {
            slug,
            tracks,
            placement,
            ..
        } => Order::Queue {
            songs: songs(slug, &tracks[..tracks.len().min(AHEAD)]),
            spot: match placement {
                QueuePlacement::Next | QueuePlacement::Gap(0) => Spot::Next,
                QueuePlacement::End => Spot::End,
                QueuePlacement::Last | QueuePlacement::Gap(_) => Spot::Last,
            },
            gap: match placement {
                QueuePlacement::Gap(gap) => Some(*gap),
                _ => None,
            },
        },
        _ => return None,
    })
}

/// Changes the view the way `order` will.
fn foresee(state: &mut State, id: i64, order: &Order, at: u64) {
    let now = Instant::now();
    if let Order::Start {
        songs,
        index,
        position_ms,
        ..
    } = order
    {
        let Some(song) = songs.get(*index) else {
            return;
        };
        let before = state.view.take().map(|view| view.state);
        state.view = Some(View {
            state: Elsewhere {
                id,
                song: song.clone(),
                position_ms: *position_ms,
                playing: true,
                next: songs[index + 1..]
                    .iter()
                    .take(account::MOST_NEXT)
                    .cloned()
                    .collect(),
                began: None,
                ..before.unwrap_or_default()
            },
            since: now,
            ours: false,
            due: Some(now + PATIENCE),
        });
        return;
    }
    let Some(view) = &mut state.view else { return };
    let there = &mut view.state;
    let mut turn = |there: &mut Elsewhere, place: usize| {
        if place < there.next.len() {
            there.song = there.next.drain(..=place).next_back().unwrap_or_default();
            view.due = Some(now + PATIENCE);
        }
        there.position_ms = 0;
        there.playing = true;
        there.began = None;
        view.since = now;
    };
    match order {
        Order::Resume => {
            there.playing = true;
            view.since = now;
        }
        Order::Pause => {
            (there.position_ms, there.playing) = (at, false);
            view.since = now;
        }
        Order::Next => turn(there, 0),
        Order::Jump { place, .. } => turn(there, *place),
        Order::Previous => {
            there.position_ms = 0;
            view.since = now;
        }
        Order::Seek { position_ms } => {
            there.position_ms = *position_ms;
            view.since = now;
        }
        Order::Shuffle { on } => there.shuffle = *on,
        Order::Repeat { repeat } => there.repeat = *repeat,
        Order::Volume { percent } => there.volume = Some(*percent),
        Order::Remove { place, .. } if *place < there.next.len() => {
            there.next.remove(*place);
        }
        Order::Move { from, gap, .. } if *from < there.next.len() => {
            let song = there.next.remove(*from);
            let gap = if gap > from { gap - 1 } else { *gap };
            there.next.insert(gap.min(there.next.len()), song);
        }
        Order::Clear => there.next.clear(),
        Order::Queue { songs, spot, .. } => {
            let place = match spot {
                Spot::Next | Spot::End => 0,
                Spot::Last => there.next.len(),
            };
            there.next.splice(place..place, songs.iter().cloned());
            there.next.truncate(account::MOST_NEXT);
        }
        _ => {}
    }
}

fn kind(device: &Device) -> PlaybackDeviceKind {
    match device.kind.as_str() {
        "computer" => PlaybackDeviceKind::Computer,
        "phone" => PlaybackDeviceKind::Phone,
        "tablet" => PlaybackDeviceKind::Tablet,
        _ => PlaybackDeviceKind::Other,
    }
}

/// What the account is told of a song on show. A cover from the listener's own server does not go.
fn song_of(track: &models::Track) -> Song {
    Song {
        provider: track.provider.clone(),
        track: track.id.clone(),
        name: track.name.clone(),
        artists: track
            .artist_refs
            .iter()
            .map(|artist| account::Artist {
                name: artist.name.clone(),
                id: artist.id.clone(),
                ..Default::default()
            })
            .collect(),
        album: track.album.clone(),
        album_id: track.album_id.clone(),
        cover: track
            .cover
            .as_deref()
            .filter(|cover| is_public(cover))
            .map(str::to_owned),
        duration_ms: track.duration_ms,
        explicit: track.explicit,
        ..Song::default()
    }
}

pub(super) fn repeat_there(repeat: Repeat) -> account::Repeat {
    match repeat {
        Repeat::Off => account::Repeat::Off,
        Repeat::All => account::Repeat::All,
        Repeat::One => account::Repeat::One,
    }
}

fn repeat_here(repeat: account::Repeat) -> Repeat {
    match repeat {
        account::Repeat::Off => Repeat::Off,
        account::Repeat::All => Repeat::All,
        account::Repeat::One => Repeat::One,
    }
}

/// What the phone's own player says reaches the app while it is on the stage. Once it sets out to play
/// it takes the stage back.
impl Listener for Stage {
    fn playback(&self, playback: Playback) {
        let away = self.state().chosen.is_some();
        match (away, playback.wants_play()) {
            (false, _) => self.listener.playback(playback),
            (true, true) => self.come_back(),
            (true, false) => {}
        }
    }

    fn progress(&self, position_ms: u64, duration_ms: u64) {
        if self.state().chosen.is_none() {
            self.listener.progress(position_ms, duration_ms);
        }
    }

    fn queue(&self, queue: Queue) {
        if self.state().chosen.is_none() {
            self.listener.queue(queue);
        }
    }

    fn problem(&self, problem: Problem) {
        self.listener.problem(problem);
    }

    fn notice(&self, notice: PlayerNotice) {
        self.listener.notice(notice);
    }

    fn session(&self, together: Together) {
        self.listener.session(together);
    }

    fn session_notice(&self, notice: SessionNotice) {
        self.listener.session_notice(notice);
    }

    fn session_follows(&self, slug: String) {
        self.listener.session_follows(slug);
    }
}

impl Handle {
    pub fn stage(&self) -> &Arc<Stage> {
        &self.stage
    }

    /// Takes in how loud the phone plays, in percent, for the other devices to show.
    pub fn sounds_at(&self, percent: u8) {
        let before = self.shown().volume.replace(percent);
        if before != Some(percent) {
            // any command has the player tell the account what changed
            self.send_own(Command::Quiet);
        }
    }

    /// Does what another device of the listener asks of the phone's own player.
    pub fn obey(&self, order: Order) {
        let place = |place: usize, track: &str| {
            let shown = self.shown();
            let upcoming = &shown.queue.upcoming;
            let there = upcoming.get(place).filter(|song| song.track.id == track);
            let song = there.or_else(|| upcoming.iter().find(|song| song.track.id == track))?;
            Some(song.uid.clone())
        };
        let tracks = |songs: &[Song]| -> Option<(String, Vec<music::Track>)> {
            let slug = self.accounts.slug_like(&songs.first()?.provider)?;
            Some((slug, songs.iter().map(account::track).collect()))
        };
        let command = match order {
            Order::Resume => Some(Command::Resume),
            Order::Pause => Some(Command::Pause),
            Order::Next => Some(Command::Next),
            Order::Previous => Some(Command::Previous),
            Order::Seek { position_ms } => Some(Command::Seek(Duration::from_millis(position_ms))),
            Order::Shuffle { on } => Some(Command::Shuffle(on)),
            Order::Repeat { repeat } => Some(Command::Repeat(repeat_here(repeat))),
            Order::Jump {
                place: at, track, ..
            } => place(at, &track).map(Command::Jump),
            Order::Remove {
                place: at, track, ..
            } => place(at, &track).map(Command::Remove),
            Order::Move { from, gap, .. } => Some(Command::Move(from, gap)),
            Order::Clear => Some(Command::ClearUpcoming),
            Order::Start {
                songs,
                index,
                position_ms,
                shuffled,
                began,
                ..
            } => tracks(&songs).and_then(|(slug, mut tracks)| {
                if index >= tracks.len() {
                    return None;
                }
                Some(match (shuffled, position_ms) {
                    (true, _) => Command::PlayAny {
                        slug,
                        tracks,
                        origin: None,
                        shuffled,
                        opener: None,
                    },
                    (false, 0) => Command::Play {
                        slug,
                        tracks,
                        index,
                        origin: None,
                    },
                    (false, at) => Command::Continue {
                        slug,
                        tracks: tracks.split_off(index),
                        at: Duration::from_millis(at),
                        began,
                    },
                })
            }),
            Order::Queue { songs, spot, gap } => {
                tracks(&songs).map(|(slug, tracks)| Command::Place {
                    slug,
                    tracks,
                    origin: None,
                    placement: match (gap, spot) {
                        (Some(gap), _) => QueuePlacement::Gap(gap),
                        (None, Spot::Next) => QueuePlacement::Next,
                        (None, Spot::End) => QueuePlacement::End,
                        (None, Spot::Last) => QueuePlacement::Last,
                    },
                })
            }
            // the app sets the volume of the phone
            Order::Volume { .. } | Order::Unknown => None,
        };
        if let Some(command) = command {
            self.send_own(command);
        }
    }
}
