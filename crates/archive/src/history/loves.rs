//! What the Sonora account was told of the favorite songs. The account knows a song by its names, so
//! `account_loves` holds each one once, whichever services it is a favorite on.
//!
//! A song that a provider no longer lists is not taken for an unlike. It can be missing because it
//! cannot be played any more, because the listener signed in to another account, or because the answer
//! was cut short. Only a like taken back in the app removes it from the account.

use std::collections::HashMap;

use anyhow::{Context as _, Result};
use rusqlite::{Connection, OptionalExtension as _, params};
use wire::{Loves, MOST_CHANGES, Mark, work};

use super::account::{begin, following};
use super::{Store, now};

/// The flag that counts the accounts followed so far, so an answer meant for the one before is told
/// apart.
const TURN: &str = "account-loves-turn";

/// A favorite song as the account is told of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Favorite {
    pub artist: String,
    pub title: String,
    /// When it became one, in milliseconds since the epoch, where the provider says so.
    pub at: Option<i64>,
}

impl Favorite {
    fn key(&self) -> String {
        work::key(&self.artist, &self.title)
    }

    fn mark(&self) -> Mark {
        Mark {
            artist: self.artist.clone(),
            title: self.title.clone(),
            at: self.at,
        }
    }
}

/// Changes for one request to the account.
pub struct Untold {
    pub asked: Loves,
    turn: i64,
}

impl Store {
    /// What the account has not heard of yet, in requests to send in this order: every like that was
    /// taken back, then the songs of `favorites` that are new to it. Nothing while nobody is signed in.
    pub fn untold(&self, favorites: &[Favorite]) -> Result<Vec<Untold>> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        if !following(&transaction)? {
            return Ok(Vec::new());
        }
        let turn = turn(&transaction)?;
        let held = rows(&transaction)?;
        transaction.commit().context("cannot read the favorites")?;

        let removed = held.values().filter(|song| song.at.is_some());
        let mut removed: Vec<Mark> = removed.map(Favorite::mark).collect();
        removed.sort_by_key(|mark| mark.at);

        let mut added: Vec<Mark> = Vec::new();
        let mut places: HashMap<String, usize> = HashMap::new();
        for song in favorites {
            let key = song.key();
            let news = match held.get(&key).map(|held| held.at) {
                None => true,
                Some(None) => false,
                // liked again, unless the provider still lists the like that was taken back
                Some(gone) => song.at > gone,
            };
            if !news {
                continue;
            }
            match places.get(&key) {
                Some(&place) => added[place].at = earliest(added[place].at, song.at),
                None => {
                    places.insert(key, added.len());
                    added.push(song.mark());
                }
            }
        }
        Ok(requests(removed, added, turn))
    }

    /// Keeps that the account heard of `sent`. What changed while the answer was under way is still told.
    pub fn told(&self, sent: &Untold) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        if !following(&transaction)? || turn(&transaction)? != sent.turn {
            // signed out while the answer was under way
            return Ok(());
        }
        for song in &sent.asked.removed {
            transaction
                .prepare_cached("DELETE FROM account_loves WHERE work = ? AND gone_at IS ?")
                .and_then(|mut query| {
                    query.execute(params![work::key(&song.artist, &song.title), song.at])
                })
                .context("cannot forget a like that was taken back")?;
        }
        for song in &sent.asked.added {
            transaction
                .prepare_cached(
                    "INSERT OR IGNORE INTO account_loves (work, artist, title) VALUES (?, ?, ?)",
                )
                .and_then(|mut query| {
                    let key = work::key(&song.artist, &song.title);
                    query.execute(params![key, song.artist, song.title])
                })
                .context("cannot keep what the account was told")?;
        }
        transaction
            .commit()
            .context("cannot keep what the account was told")
    }

    /// Notes that the listener took back the like of `song`, which [`Self::untold`] then tells the
    /// account. It stays loved there while `left`, the favorites that remain, hold another release.
    pub fn unloved(&self, song: &Favorite, left: &[Favorite]) -> Result<()> {
        self.unloved_at(song, left, now())
    }

    fn unloved_at(&self, song: &Favorite, left: &[Favorite], now: i64) -> Result<()> {
        let key = song.key();
        if left.iter().any(|other| other.key() == key) {
            return Ok(());
        }
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        if !following(&transaction)? {
            return Ok(());
        }
        transaction
            .execute(
                "INSERT OR REPLACE INTO account_loves (work, artist, title, gone_at)
                 VALUES (?, ?, ?, ?)",
                params![key, song.artist, song.title, now],
            )
            .context("cannot note a like that was taken back")?;
        transaction
            .commit()
            .context("cannot note a like that was taken back")
    }
}

/// Forgets what any account was told, so the next one hears of every favorite.
pub(super) fn forget(connection: &Connection) -> Result<()> {
    connection
        .execute("DELETE FROM account_loves", [])
        .and_then(|_| {
            connection.execute(
                "INSERT INTO flags (key, value) VALUES (?, 1)
                 ON CONFLICT (key) DO UPDATE SET value = value + 1",
                [TURN],
            )
        })
        .context("cannot forget what the account was told")?;
    Ok(())
}

/// The earlier of two days, where one is known.
fn earliest(one: Option<i64>, other: Option<i64>) -> Option<i64> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (one, other) => one.or(other),
    }
}

fn requests(removed: Vec<Mark>, added: Vec<Mark>, turn: i64) -> Vec<Untold> {
    let part = |asked: Loves| Untold { asked, turn };
    let removals = removed.chunks(MOST_CHANGES).map(|removed| Loves {
        removed: removed.to_vec(),
        ..Loves::default()
    });
    let additions = added.chunks(MOST_CHANGES).map(|added| Loves {
        added: added.to_vec(),
        ..Loves::default()
    });
    removals.chain(additions).map(part).collect()
}

/// The songs the account was told of by their key, and with a time the likes that were taken back since.
fn rows(connection: &Connection) -> Result<HashMap<String, Favorite>> {
    connection
        .prepare_cached("SELECT work, artist, title, gone_at FROM account_loves")
        .and_then(|mut query| {
            query
                .query_map([], |row| {
                    let song = Favorite {
                        artist: row.get(1)?,
                        title: row.get(2)?,
                        at: row.get(3)?,
                    };
                    Ok((row.get(0)?, song))
                })?
                .collect()
        })
        .context("cannot read what the account was told")
}

fn turn(connection: &Connection) -> Result<i64> {
    connection
        .prepare_cached("SELECT value FROM flags WHERE key = ?")
        .and_then(|mut query| query.query_row([TURN], |row| row.get(0)).optional())
        .map(Option::unwrap_or_default)
        .context("cannot read which account is followed")
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::cover::signed::Covers;
    use storage::Database;

    use super::*;

    fn store(folder: &tempfile::TempDir) -> Store {
        let database = Database::at(folder.path().join("state.sqlite"));
        let store = Store::new(database, Arc::new(Covers::in_memory()));
        store.join().unwrap();
        store
    }

    fn song(title: &str, at: Option<i64>) -> Favorite {
        Favorite {
            artist: "Ada".into(),
            title: title.into(),
            at,
        }
    }

    type Heard = Vec<(String, Option<i64>)>;

    /// Tells the account everything and returns the titles with their times, the removed ones first.
    fn tell(store: &Store, favorites: &[Favorite]) -> [Heard; 2] {
        let mut heard = [Vec::new(), Vec::new()];
        for part in store.untold(favorites).unwrap() {
            let named = |marks: &[Mark]| -> Heard {
                marks
                    .iter()
                    .map(|mark| (mark.title.clone(), mark.at))
                    .collect()
            };
            heard[0].extend(named(&part.asked.removed));
            heard[1].extend(named(&part.asked.added));
            store.told(&part).unwrap();
        }
        heard
    }

    fn one(title: &str, at: Option<i64>) -> Heard {
        vec![(title.to_owned(), at)]
    }

    #[test]
    fn the_account_hears_of_every_favorite_once() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let (old, undated) = (song("Old", Some(5)), song("Undated", None));
        let both = [old, undated, song("Old (Remastered)", Some(3))];
        assert_eq!(
            tell(&store, &both),
            [
                vec![],
                vec![("Old".into(), Some(3)), ("Undated".into(), None)]
            ]
        );
        assert_eq!(tell(&store, &both), [vec![], vec![]]);
        assert_eq!(
            tell(&store, &[song("New", Some(9))]),
            [vec![], one("New", Some(9))]
        );
    }

    #[test]
    fn a_song_missing_from_the_list_stays_loved() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorites = [song("One", Some(1)), song("Two", Some(2))];
        tell(&store, &favorites);
        assert_eq!(tell(&store, &favorites[..1]), [vec![], vec![]]);
        assert_eq!(tell(&store, &[]), [vec![], vec![]]);
        assert_eq!(tell(&store, &favorites), [vec![], vec![]]);
    }

    #[test]
    fn a_like_taken_back_is_told_once_and_again_after_a_new_like() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorite = song("Song", Some(5));
        tell(&store, std::slice::from_ref(&favorite));
        store.unloved_at(&favorite, &[], 200).unwrap();
        // the provider may list it for a while
        let late = store.untold(std::slice::from_ref(&favorite)).unwrap();
        assert!(late.iter().all(|part| part.asked.added.is_empty()));
        assert_eq!(tell(&store, &[]), [one("Song", Some(200)), vec![]]);
        assert_eq!(tell(&store, &[]), [vec![], vec![]]);

        store.unloved_at(&favorite, &[], 300).unwrap();
        assert_eq!(
            tell(&store, &[song("Song", Some(400))]),
            [one("Song", Some(300)), one("Song", Some(400))]
        );
        assert_eq!(tell(&store, &[song("Song", Some(400))]), [vec![], vec![]]);
    }

    #[test]
    fn a_like_taken_back_during_a_request_is_still_told() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorite = song("Song", Some(5));
        let sent = store.untold(std::slice::from_ref(&favorite)).unwrap();
        store.unloved_at(&favorite, &[], 200).unwrap();
        store.told(&sent[0]).unwrap();
        let sent = store.untold(&[]).unwrap();
        assert_eq!(sent[0].asked.removed, [song("Song", Some(200)).mark()]);
        store.unloved_at(&favorite, &[], 300).unwrap();
        store.told(&sent[0]).unwrap();
        assert_eq!(tell(&store, &[]), [one("Song", Some(300)), vec![]]);
    }

    #[test]
    fn a_song_stays_loved_while_another_release_is_a_favorite() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let (single, remaster) = (
            song("Don't Stop", Some(5)),
            song("Don\u{2019}t Stop - Remaster", Some(6)),
        );
        tell(&store, &[single.clone(), remaster.clone()]);
        store
            .unloved_at(&single, std::slice::from_ref(&remaster), 200)
            .unwrap();
        assert_eq!(
            tell(&store, std::slice::from_ref(&remaster)),
            [vec![], vec![]]
        );
        let live = song("Don't Stop (Live)", Some(7));
        store.unloved_at(&remaster, &[live], 300).unwrap();
        assert_eq!(tell(&store, &[])[0].len(), 1);
    }

    #[test]
    fn a_request_is_never_larger_than_the_server_takes() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let many: Vec<Favorite> = (0..2_500)
            .map(|at| song(&format!("Song {at}"), Some(at)))
            .collect();
        let parts = store.untold(&many).unwrap();
        let sizes: Vec<usize> = parts.iter().map(|part| part.asked.added.len()).collect();
        assert_eq!(sizes, [1_000, 1_000, 500]);
        // goes on after the part that arrived
        store.told(&parts[0]).unwrap();
        assert_eq!(tell(&store, &many)[1].len(), 1_500);
    }

    #[test]
    fn the_next_account_hears_of_everything_and_nobody_of_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorite = [song("Song", None)];
        let late = store.untold(&favorite).unwrap();
        store.leave().unwrap();
        assert_eq!(tell(&store, &favorite), [vec![], vec![]]);
        store.unloved(&favorite[0], &[]).unwrap();
        store.join().unwrap();
        // the answer of the account before says nothing about this one
        store.told(&late[0]).unwrap();
        assert_eq!(tell(&store, &favorite), [vec![], one("Song", None)]);
    }
}
