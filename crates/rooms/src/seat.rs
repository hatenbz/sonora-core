//! The listener's place in a session. Their devices share one: the device that plays holds it, and the
//! others show the session it is in and take the place over once the music moves to them.

use std::fmt;

use anyhow::{Context as _, Result};
use music::fitted;
use serde::{Deserialize, Serialize};

use crate::room::{CODE_LENGTH, Room};
use crate::server;

/// How many random bytes a token is made of.
const SECRET: usize = 16;
/// The longest token read, in bytes, which is also the longest one the server takes.
const LONGEST_TOKEN: usize = 128;
/// The most members read. The server lets in 16.
const MOST_MEMBERS: usize = 64;
/// How many bytes the addresses of the members' pictures may take in [`Seat::told`]. The account
/// passes on no more than 16 KB of what a device tells of itself.
const PICTURES: usize = 6 * 1024;

/// The secret the server knows a listener's place in one session by. Whoever has it can take the
/// place over, so it only goes to that server and to the listener's own devices.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Token(String);

impl Token {
    fn new() -> Result<Self> {
        secret().map(Self)
    }
}

/// Something nobody can guess.
pub fn secret() -> Result<String> {
    let mut bytes = [0; SECRET];
    getrandom::fill(&mut bytes).context("cannot make a secret")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

/// What a device needs to be let into the listener's place in a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ticket {
    /// The address of the server the session is on.
    pub server: String,
    pub token: Token,
    /// How many times the place was taken over. The device with the highest number has it.
    #[serde(default)]
    pub turn: u64,
}

impl Ticket {
    /// A ticket for a session on `server` that the listener is not in yet.
    pub fn new(server: String) -> Result<Self> {
        Ok(Self {
            server,
            token: Token::new()?,
            turn: 0,
        })
    }

    /// The ticket of the device that takes the place over next.
    pub fn next(&self) -> Self {
        Self {
            turn: self.turn + 1,
            ..self.clone()
        }
    }

    /// Whether `other` is for the same place.
    pub fn is_for(&self, other: &Self) -> bool {
        self.token == other.token
    }
}

/// A song of the session that cannot play on the device for now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    pub song: String,
    /// Whether the song is still being looked for there.
    pub looking: bool,
}

/// The listener's place in a session, as the device that has it tells the others.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Seat {
    pub ticket: Ticket,
    pub room: Room,
    #[serde(default)]
    pub reconnecting: bool,
    #[serde(default)]
    pub wait: Option<Wait>,
}

impl Seat {
    /// The seat as the other devices are told of it, without the pictures there is no room for.
    pub fn told(mut self) -> Self {
        let mut left = PICTURES;
        for member in &mut self.room.members {
            let Some(size) = member.image.as_ref().map(String::len) else {
                continue;
            };
            match left.checked_sub(size) {
                Some(rest) => left = rest,
                None => member.image = None,
            }
        }
        self
    }

    /// The seat as another device told of it, without what this app must not open. `None` when it
    /// leads nowhere.
    pub fn vetted(mut self) -> Option<Self> {
        let code = &self.room.code;
        let reads = code.len() == CODE_LENGTH && code.bytes().all(|digit| digit.is_ascii_digit());
        let token = &self.ticket.token.0;
        if !reads || token.is_empty() || token.len() > LONGEST_TOKEN {
            return None;
        }
        self.ticket.server = server::socket(&self.ticket.server)?.to_string();
        self.room.members.truncate(MOST_MEMBERS);
        self.room.members.iter_mut().for_each(|member| member.vet());
        fitted::name(&mut self.room.provider);
        if let Some(wait) = &mut self.wait {
            fitted::name(&mut wait.song);
        }
        Some(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(images: &[&str]) -> Seat {
        let members = images.iter().map(
            |image| serde_json::json!({ "id": "m1", "name": "Ada", "image": image, "host": true }),
        );
        serde_json::from_value(serde_json::json!({
            "ticket": { "server": "wss://sessions.example/ws", "token": "a".repeat(32) },
            "room": {
                "code": "123456", "provider": "spotify", "you": "m1",
                "needs": ["cross-provider", "something-newer"],
                "members": members.collect::<Vec<_>>(),
            },
        }))
        .unwrap()
    }

    #[test]
    fn a_seat_with_long_pictures_fits_what_the_account_passes_on() {
        let picture = format!("https://i.example/{}", "a".repeat(2_000));
        let told = seat(&[picture.as_str(); 16]).told();
        let text = serde_json::to_string(&told).unwrap();
        assert!(text.len() < 12 * 1024, "{}", text.len());
        assert!(told.room.members[0].image.is_some());
        assert_eq!(serde_json::from_str::<Seat>(&text).unwrap(), told);
    }

    #[test]
    fn a_seat_another_device_told_of_opens_nothing_private() {
        let vetted = seat(&["http://192.168.1.1/a.png"]).vetted().unwrap();
        assert_eq!(vetted.room.members[0].image, None);
        let mut elsewhere = seat(&[]);
        elsewhere.ticket.server = "file:///etc/passwd".to_owned();
        assert_eq!(elsewhere.vetted(), None);
        let mut coded = seat(&[]);
        coded.room.code = "../1".to_owned();
        assert_eq!(coded.vetted(), None);
    }

    #[test]
    fn a_seat_another_device_told_of_has_names_that_can_be_drawn() {
        let long = "a\u{301}".repeat(5_000);
        let mut told = seat(&[]);
        told.room.provider = long.clone();
        told.wait = Some(Wait {
            song: long,
            looking: true,
        });
        let vetted = told.vetted().unwrap();
        assert!(vetted.room.provider.len() <= 1024);
        assert!(vetted.wait.unwrap().song.len() <= 1024);
    }

    #[test]
    fn a_token_never_reaches_the_log() {
        assert!(!format!("{:?}", seat(&[])).contains("aaaa"));
    }
}
