//! Which of the listener's devices is in a Sonora Session for all of them. The device that plays is in it,
//! the others show that session, and whichever takes the music over takes the place in the session too.

use std::time::{Duration, Instant};

use music::TrackId;
use rooms::seat::{Seat, Ticket, secret};
use rooms::wire::{Reason, Shared};
use serde::{Deserialize, Serialize};
use wire::{Order, SessionAsk};

use crate::connect::Companion;

/// How long a session stays on show once the device that was in it is gone. The server keeps the place of a
/// device that dropped out for as long.
const GONE: Duration = Duration::from_secs(60);
/// How long a session that was left from here stays hidden, however late the device in it tells so.
const LEFT: Duration = Duration::from_secs(10);
/// How long another device may take to start or join a session.
const PATIENCE: Duration = Duration::from_secs(20);

/// Why a device could not do what [`Order::Session`] asked, as it tells the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    /// The `id` of the order.
    pub id: String,
    pub reason: Reason,
    /// The provider the session needs, for [`Reason::Provider`].
    #[serde(default)]
    pub provider: Option<String>,
}

/// What came of a start or a join that another device was asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Refused(Refused),
    /// The device said nothing.
    Silent,
}

/// The session another device is in.
struct There {
    /// Nothing for a device that has just taken the place over and has not told of it yet.
    device: Option<i64>,
    seat: Seat,
    /// Since when that device is not connected.
    gone: Option<Instant>,
}

/// A start or a join that waits for another device.
struct Asked {
    id: String,
    /// The code of the session to join, or nothing for a start.
    code: Option<String>,
    at: Instant,
}

/// The session the listener's other devices are in, as this one knows it.
#[derive(Default)]
pub struct Place {
    there: Option<There>,
    left: Option<(Ticket, Instant)>,
    asked: Option<Asked>,
}

impl Place {
    /// Takes in what the connected devices tell. `leader` is the one with the music, whose session counts
    /// when they are in different ones. Also to be called every now and then while [`Self::waits`]. Answers
    /// what came of a request that failed.
    pub fn follow(&mut self, companions: &[Companion], leader: Option<i64>) -> Option<Answer> {
        self.left.take_if(|(_, at)| at.elapsed() >= LEFT);
        let hidden = |seat: &Seat| {
            let left = self.left.as_ref();
            left.is_some_and(|(ticket, _)| ticket.is_for(&seat.ticket))
        };
        let seats = || seats(companions).filter(|(_, seat)| !hidden(seat));
        let first = seats().max_by_key(|(id, seat)| (Some(*id) == leader, seat.ticket.turn));
        let found = first.and_then(|(_, first)| {
            let same = seats().filter(|(_, seat)| seat.ticket.is_for(&first.ticket));
            same.max_by_key(|(_, seat)| seat.ticket.turn)
        });
        match (found, &mut self.there) {
            // the device that had the place before may tell of it for a moment longer
            (Some((_, seat)), Some(there))
                if there.gone.is_some_and(|gone| gone.elapsed() < GONE)
                    && seat.ticket.is_for(&there.seat.ticket)
                    && seat.ticket.turn < there.seat.ticket.turn => {}
            (Some((id, seat)), there) => {
                *there = Some(There {
                    device: Some(id),
                    seat: seat.clone(),
                    gone: None,
                });
            }
            (None, Some(there)) => {
                let connected = |id| companions.iter().any(|companion| companion.id == id);
                let since = *there.gone.get_or_insert_with(Instant::now);
                if there.device.is_some_and(connected) || since.elapsed() >= GONE {
                    self.there = None;
                }
            }
            (None, None) => {}
        }
        self.answer(companions)
    }

    fn answer(&mut self, companions: &[Companion]) -> Option<Answer> {
        let asked = self.asked.as_ref()?;
        let there = self.there.as_ref().filter(|there| there.gone.is_none());
        if there.is_some_and(|there| {
            (asked.code.as_ref()).is_none_or(|code| *code == there.seat.room.code)
        }) {
            self.asked = None;
            return None;
        }
        let refused = companions
            .iter()
            .filter_map(|companion| companion.about.as_ref()?.refused.as_ref())
            .find(|refused| refused.id == asked.id)
            .cloned();
        let silent = asked.at.elapsed() >= PATIENCE;
        let answer = refused
            .map(Answer::Refused)
            .or_else(|| silent.then_some(Answer::Silent))?;
        self.asked = None;
        Some(answer)
    }

    /// The session another device is in for the listener.
    pub fn seat(&self) -> Option<&Seat> {
        self.there.as_ref().map(|there| &there.seat)
    }

    /// Whether the device in the session is out of reach right now.
    pub fn is_away(&self) -> bool {
        self.there
            .as_ref()
            .is_some_and(|there| there.gone.is_some())
    }

    /// Whether another device was asked to start or join a session and has not done so yet.
    pub fn is_asking(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether something here runs out by itself, so [`Self::follow`] has to be called again.
    pub fn waits(&self) -> bool {
        self.is_away() || self.is_asking() || self.left.is_some()
    }

    /// The device to ask for anything about a session, or nothing when that is up to this one. `leader` is
    /// the device with the music.
    pub fn target(&self, companions: &[Companion], leader: Option<i64>) -> Option<i64> {
        let there = self.there.as_ref().filter(|there| there.gone.is_none());
        let holder = there.and_then(|there| there.device);
        holder.or_else(|| {
            let able = |companion: &&Companion| {
                let about = companion.about.as_ref();
                Some(companion.id) == leader && about.is_some_and(|about| about.sessions)
            };
            companions.iter().find(able).map(|companion| companion.id)
        })
    }

    /// The order that has the device in [`Self::target`] do `ask`. What it leads to shows with the next word
    /// of that device, except for a session that is left, which is gone at once.
    pub fn ask(&mut self, ask: SessionAsk) -> Order {
        let id = secret().unwrap_or_default();
        match &ask {
            SessionAsk::Start | SessionAsk::Join { .. } => {
                self.asked = Some(Asked {
                    id: id.clone(),
                    code: match &ask {
                        SessionAsk::Join { code } => Some(code.clone()),
                        _ => None,
                    },
                    at: Instant::now(),
                });
            }
            SessionAsk::Leave => self.forget_seat(),
            SessionAsk::Kick { .. } | SessionAsk::Unknown => {}
        }
        Order::Session { ask, id }
    }

    /// Takes in that a request did not reach the device it was for.
    pub fn unreached(&mut self) -> Option<Answer> {
        self.asked.take().map(|_| Answer::Silent)
    }

    /// Drops a start or a join that the listener gave up.
    pub fn give_up(&mut self) {
        self.asked = None;
    }

    /// Hides the session of the other devices, since the listener left it.
    pub fn forget_seat(&mut self) {
        if let Some(there) = self.there.take() {
            self.leave(there.seat.ticket);
        }
    }

    /// Forgets that another device was in the session `ticket` is for, since this one is now.
    pub fn settle(&mut self, ticket: &Ticket) {
        self.there.take_if(|there| there.seat.ticket.is_for(ticket));
        self.asked = None;
    }

    /// Hides the session that `ticket` is for, since the listener left it.
    pub fn leave(&mut self, ticket: Ticket) {
        self.there
            .take_if(|there| there.seat.ticket.is_for(&ticket));
        self.left = Some((ticket, Instant::now()));
    }

    /// Goes on showing `seat`, which was here until another device took it over.
    pub fn pass(&mut self, seat: Seat) {
        let known = self.there.as_ref().is_some_and(|there| {
            there.seat.ticket.is_for(&seat.ticket) && there.seat.ticket.turn > seat.ticket.turn
        });
        if !known {
            self.there = Some(There {
                device: None,
                seat: Seat {
                    ticket: seat.ticket.next(),
                    ..seat
                },
                gone: Some(Instant::now()),
            });
        }
    }

    /// The seat to take over now that the music is here.
    pub fn take(&mut self) -> Option<Seat> {
        self.asked = None;
        let seat = self.there.take()?.seat;
        Some(Seat {
            ticket: seat.ticket.next(),
            ..seat
        })
    }

    /// Whether this device has to step out of the session of `own`: another one has the same place by a later
    /// turn, or plays in a session of its own while this one does not have the music, which `leads` says.
    pub fn is_overtaken(
        own: &Ticket,
        companions: &[Companion],
        leader: Option<i64>,
        leads: bool,
    ) -> bool {
        seats(companions).any(|(id, seat)| match seat.ticket.is_for(own) {
            true => seat.ticket.turn > own.turn,
            false => !leads && Some(id) == leader,
        })
    }

    #[cfg(test)]
    fn wait(&mut self, time: Duration) {
        let back = |at: &mut Instant| *at = at.checked_sub(time).unwrap();
        self.there
            .iter_mut()
            .filter_map(|there| there.gone.as_mut())
            .for_each(back);
        self.left.iter_mut().for_each(|(_, at)| back(at));
        self.asked.iter_mut().for_each(|asked| back(&mut asked.at));
    }
}

fn seats(companions: &[Companion]) -> impl Iterator<Item = (i64, &Seat)> {
    companions.iter().filter_map(|companion| {
        let seat = companion.about.as_ref()?.seat.as_ref()?;
        Some((companion.id, seat))
    })
}

/// How playback here came to be when it joins a session, for the first state the session has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Arrival {
    /// The song the other device had, which this one goes on with.
    pub song: Option<TrackId>,
    /// Whether that device's music is on its way here, whatever still plays.
    pub handed: bool,
}

impl Arrival {
    /// Whether playback here goes by `state`. Otherwise the listener started something else here, or
    /// pressed play on a session that is paused, and the session follows that.
    pub fn follows(&self, state: &Shared, here: Option<&TrackId>, plays: bool) -> bool {
        let same = self.handed || here.is_none() || here == self.song.as_ref();
        state.track.is_some() && same && (state.playing || !plays)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use wire::Device;

    use super::*;
    use crate::connect::About;

    const PHONE: i64 = 1;
    const TABLET: i64 = 2;

    fn seat(token: char, turn: u64) -> Seat {
        serde_json::from_value(json!({
            "ticket": {
                "server": "wss://sessions.example/ws",
                "token": token.to_string().repeat(32),
                "turn": turn,
            },
            "room": {
                "code": if token == 'a' { "111111" } else { "222222" },
                "provider": "spotify", "you": "m1", "needs": [], "members": [],
            },
        }))
        .unwrap()
    }

    /// A device as this one reads what it told.
    fn device(id: i64, seat: Option<Seat>) -> Companion {
        telling(
            id,
            About {
                seat,
                ..About::default()
            },
        )
    }

    fn telling(id: i64, about: About) -> Companion {
        Companion::new(&Device {
            id,
            name: "phone".into(),
            kind: "phone".into(),
            about: Some(
                serde_json::to_value(About {
                    sessions: true,
                    ..about
                })
                .unwrap(),
            ),
        })
    }

    fn turn(place: &Place) -> Option<u64> {
        Some(place.seat()?.ticket.turn)
    }

    #[test]
    fn the_session_of_another_device_shows_until_it_leaves() {
        let mut place = Place::default();
        place.follow(&[device(PHONE, Some(seat('a', 0)))], None);
        assert_eq!(place.target(&[], None), Some(PHONE));
        place.follow(&[device(PHONE, None)], None);
        assert!(place.seat().is_none());
    }

    #[test]
    fn the_session_outlasts_the_device_that_was_in_it_for_a_while() {
        let mut place = Place::default();
        place.follow(&[device(PHONE, Some(seat('a', 0)))], None);
        place.follow(&[], None);
        assert!(place.seat().is_some() && place.is_away());
        assert_eq!(place.target(&[], None), None);
        place.wait(GONE);
        place.follow(&[], None);
        assert!(place.seat().is_none());
    }

    #[test]
    fn a_place_that_moved_on_is_never_shown_as_it_was() {
        let old = device(PHONE, Some(seat('a', 0)));
        let mut place = Place::default();
        let both = [old.clone(), device(TABLET, Some(seat('a', 1)))];
        place.follow(&both, Some(PHONE));
        assert_eq!(place.target(&both, Some(PHONE)), Some(TABLET));

        // this device had it until the tablet took it over, and the tablet has yet to tell
        let mut place = Place::default();
        place.pass(seat('a', 1));
        place.follow(&[old, device(TABLET, None)], None);
        assert_eq!(turn(&place), Some(2));
        place.follow(&[device(TABLET, Some(seat('a', 2)))], None);
        assert!(!place.is_away());
        assert_eq!(place.take().map(|seat| seat.ticket.turn), Some(3));
    }

    #[test]
    fn the_device_with_the_music_decides_between_two_sessions() {
        let both = [
            device(PHONE, Some(seat('a', 5))),
            device(TABLET, Some(seat('b', 0))),
        ];
        let mut place = Place::default();
        place.follow(&both, Some(TABLET));
        assert_eq!(place.seat().unwrap().room.code, "222222");

        let own = seat('a', 5).ticket;
        assert!(!Place::is_overtaken(&own, &both, Some(TABLET), true));
        assert!(Place::is_overtaken(&own, &both, Some(TABLET), false));
        assert!(!Place::is_overtaken(&own, &both, None, false));
        assert!(Place::is_overtaken(&seat('a', 4).ticket, &both, None, true));
    }

    #[test]
    fn a_session_left_from_here_does_not_come_back_with_a_late_word() {
        let phone = [device(PHONE, Some(seat('a', 0)))];
        let mut place = Place::default();
        place.follow(&phone, None);
        place.ask(SessionAsk::Leave);
        place.follow(&phone, None);
        assert!(place.seat().is_none());
        // the phone never heard of it
        place.wait(LEFT);
        place.follow(&phone, None);
        assert!(place.seat().is_some());
    }

    #[test]
    fn a_request_is_over_once_its_session_shows_or_the_device_refuses() {
        let join = |place: &mut Place| {
            let code = "111111".to_owned();
            match place.ask(SessionAsk::Join { code }) {
                Order::Session { id, .. } => id,
                other => panic!("{other:?}"),
            }
        };
        let mut place = Place::default();
        assert_eq!(
            place.target(&[device(PHONE, None)], Some(PHONE)),
            Some(PHONE)
        );
        join(&mut place);
        assert_eq!(
            place.follow(&[device(PHONE, Some(seat('b', 0)))], None),
            None
        );
        assert!(place.is_asking());
        assert_eq!(
            place.follow(&[device(PHONE, Some(seat('a', 0)))], None),
            None
        );
        assert!(!place.is_asking());

        let refused = |id: &str| Refused {
            id: id.to_owned(),
            reason: Reason::NotFound,
            provider: None,
        };
        let told = |refused: Refused| {
            let refused = Some(refused);
            [telling(
                PHONE,
                About {
                    refused,
                    ..About::default()
                },
            )]
        };
        let mut place = Place::default();
        let id = join(&mut place);
        assert_eq!(place.follow(&told(refused("another")), None), None);
        let answer = place.follow(&told(refused(&id)), None);
        assert_eq!(answer, Some(Answer::Refused(refused(&id))));
        assert!(!place.is_asking());

        join(&mut place);
        place.wait(PATIENCE);
        assert_eq!(place.follow(&[], None), Some(Answer::Silent));
    }

    #[test]
    fn music_that_moved_here_goes_by_the_session_and_a_new_song_leads_it() {
        let song = |id: &str| TrackId::from(id);
        let nothing = Shared {
            track: None,
            upcoming: Vec::new(),
            queued: Vec::new(),
            playing: false,
            position: 0,
            at: 0,
        };
        let state = |playing| Shared {
            track: Some(rooms::wire::Carried::new(
                music::Track::default(),
                "spotify",
            )),
            playing,
            ..nothing.clone()
        };
        let moved = Arrival {
            song: Some(song("a")),
            handed: false,
        };
        assert!(moved.follows(&state(true), Some(&song("a")), true));
        assert!(!moved.follows(&state(true), Some(&song("b")), true));
        // play was pressed here on what was paused there
        assert!(!moved.follows(&state(false), Some(&song("a")), true));
        assert!(moved.follows(&state(false), Some(&song("a")), false));
        let handed = Arrival {
            handed: true,
            ..moved
        };
        assert!(handed.follows(&state(true), Some(&song("b")), false));
        assert!(!handed.follows(&nothing, None, false));
    }
}
