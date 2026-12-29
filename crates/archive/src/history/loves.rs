//! What the Sonora account was told of the favorite songs. A provider only lists the favorites there
//! are now, so what the account was told of each provider's account is kept in `account_loves`, and the
//! difference between the two is what it has to hear.

use std::collections::{HashMap, HashSet};

use anyhow::{Context as _, Result};
use music::TrackId;
use rusqlite::{Connection, OptionalExtension as _, params};
use wire::{Loves, MOST_CHANGES, Mark};

use super::account::{begin, following};
use super::{Store, now};

/// The flag of a scope whose favorites were all told once.
const TOLD: &str = "account-loves:";
/// The flag that holds since when most favorites of a scope are missing.
const SHRUNK: &str = "account-loves-shrunk:";
/// How many favorites may be missing at once before it can be a provider that answered wrongly.
const FEW: usize = 20;
/// How long most favorites have to be missing before the account hears of it, in milliseconds.
const DOUBT: i64 = 24 * 60 * 60 * 1_000;

/// A favorite song as its provider lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Favorite {
    pub id: String,
    pub artist: String,
    pub title: String,
    /// When it became one, in milliseconds since the epoch, where the provider says so.
    pub at: Option<i64>,
}

/// Changes for one request to the account.
#[derive(Default)]
pub struct Untold {
    pub asked: Loves,
    /// The favorites the request tells of, with when they stopped being ones.
    rows: Vec<(Favorite, Option<i64>)>,
    /// Whether nothing is left once the account has heard of these.
    last: bool,
}

/// One change, and what the account hears of it.
struct Step {
    row: Option<(Favorite, Option<i64>)>,
    removed: Option<Mark>,
    added: Option<Mark>,
}

impl Store {
    /// The difference between `favorites`, every favorite song of `scope`, and what the account was told
    /// of it, in requests to send in this order. Nothing while nobody is signed in.
    ///
    /// When most favorites are missing at once, their removal waits for a day, since it may be the
    /// provider that answered wrongly.
    pub fn untold(&self, scope: &str, favorites: &[Favorite]) -> Result<Vec<Untold>> {
        self.untold_at(scope, favorites, now())
    }

    fn untold_at(&self, scope: &str, favorites: &[Favorite], now: i64) -> Result<Vec<Untold>> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        if !following(&transaction)? {
            return Ok(Vec::new());
        }
        let told = rows(&transaction, scope)?;
        let first = flag(&transaction, TOLD, scope)?.is_none();
        let listed: HashSet<&str> = favorites.iter().map(|song| song.id.as_str()).collect();

        let mut missing = Vec::new();
        for (song, gone) in told.values() {
            if gone.is_none()
                && !listed.contains(song.id.as_str())
                && !kept(&transaction, &song.id)?
            {
                missing.push(song);
            }
        }
        missing.sort_by(|one, other| one.id.cmp(&other.id));
        let held = told.values().filter(|(_, gone)| gone.is_none()).count();
        if missing.len() > FEW && missing.len() * 2 > held {
            let since = flag(&transaction, SHRUNK, scope)?;
            if since.is_none() {
                raise(&transaction, SHRUNK, scope, now)?;
            }
            if since.is_none_or(|since| now - since < DOUBT) {
                log::warn!(
                    "account: {} of {held} favorites are missing, so their removal waits",
                    missing.len()
                );
                missing.clear();
            }
        } else {
            lower(&transaction, SHRUNK, scope)?;
        }

        let mut steps = removals(&missing, favorites, now);
        let mut seen = HashSet::new();
        for song in favorites {
            let before = told.get(song.id.as_str());
            if before.is_some_and(|(_, gone)| gone.is_none()) || !seen.insert(&song.id) {
                continue;
            }
            let at = match before {
                // the account holds a removal made after that day, which would win over it
                Some((_, Some(gone))) => Some(song.at.filter(|at| at > gone).unwrap_or(now)),
                _ if first => song.at,
                _ => Some(song.at.unwrap_or(now)),
            };
            steps.push(Step {
                row: Some((song.clone(), None)),
                removed: None,
                added: Some(mark(song, at)),
            });
        }
        if first && steps.is_empty() {
            raise(&transaction, TOLD, scope, 1)?;
        }
        transaction
            .commit()
            .context("cannot compare the favorites")?;
        Ok(requests(steps))
    }

    /// Keeps that the account heard of `sent`.
    pub fn told(&self, scope: &str, sent: &Untold) -> Result<()> {
        let mut connection = self.open()?;
        let transaction = begin(&mut connection)?;
        if !following(&transaction)? {
            // signed out while the answer was under way
            return Ok(());
        }
        for (song, gone) in &sent.rows {
            transaction
                .prepare_cached(
                    "INSERT OR REPLACE INTO account_loves (scope, track_id, artist, title, gone_at)
                     VALUES (?, ?, ?, ?, ?)",
                )
                .and_then(|mut query| {
                    query.execute(params![scope, song.id, song.artist, song.title, gone])
                })
                .context("cannot keep what the account was told")?;
        }
        if sent.last {
            raise(&transaction, TOLD, scope, 1)?;
        }
        transaction
            .commit()
            .context("cannot keep what the account was told")
    }
}

/// Forgets what any account was told, so the next one hears of every favorite.
pub(super) fn forget(connection: &Connection) -> Result<()> {
    connection
        .execute("DELETE FROM account_loves", [])
        .and_then(|_| {
            connection.execute(
                "DELETE FROM flags WHERE key GLOB ?1 || '*' OR key GLOB ?2 || '*'",
                [TOLD, SHRUNK],
            )
        })
        .context("cannot forget what the account was told")?;
    Ok(())
}

/// The removal of each song in `missing`. The account knows a song by its names, so it does not hear of
/// one that is still a favorite in another release. It may also take two titles for the same song, as
/// with a remaster, so the favorites a removal could take along are told again.
fn removals(missing: &[&Favorite], favorites: &[Favorite], now: i64) -> Vec<Step> {
    if missing.is_empty() {
        return Vec::new();
    }
    let mut alike: HashMap<(String, String), Vec<&Favorite>> = HashMap::new();
    for song in favorites {
        alike.entry(stem(song)).or_default().push(song);
    }
    let mut steps = Vec::new();
    let mut again = Vec::new();
    for song in missing {
        let others = alike.get(&stem(song)).map(Vec::as_slice).unwrap_or(&[]);
        let same = |other: &&Favorite| {
            other.artist.to_lowercase() == song.artist.to_lowercase()
                && other.title.to_lowercase() == song.title.to_lowercase()
        };
        let stays = others.iter().any(same);
        if !stays {
            again.extend(others.iter().map(|other| Step {
                row: None,
                removed: None,
                // after the removal, which would win otherwise
                added: Some(mark(other, Some(now + 1))),
            }));
        }
        steps.push(Step {
            row: Some(((*song).clone(), Some(now))),
            removed: (!stays).then(|| mark(song, Some(now))),
            added: None,
        });
    }
    steps.extend(again);
    steps
}

fn mark(song: &Favorite, at: Option<i64>) -> Mark {
    Mark {
        artist: song.artist.clone(),
        title: song.title.clone(),
        at,
    }
}

/// The artist and the title without what follows it in brackets or after a dash.
fn stem(song: &Favorite) -> (String, String) {
    let title = song.title.to_lowercase();
    let end = [" (", " [", " - "]
        .iter()
        .filter_map(|mark| title.find(mark))
        .min()
        .unwrap_or(title.len());
    (song.artist.to_lowercase(), title[..end].trim().to_owned())
}

fn requests(steps: Vec<Step>) -> Vec<Untold> {
    let mut requests: Vec<Untold> = Vec::new();
    for (at, step) in steps.into_iter().enumerate() {
        if at % MOST_CHANGES == 0 {
            requests.push(Untold::default());
        }
        if let Some(request) = requests.last_mut() {
            request.rows.extend(step.row);
            request.asked.removed.extend(step.removed);
            request.asked.added.extend(step.added);
        }
    }
    if let Some(request) = requests.last_mut() {
        request.last = true;
    }
    requests
}

/// What the account was told of `scope`, by the id of the song.
fn rows(connection: &Connection, scope: &str) -> Result<HashMap<String, (Favorite, Option<i64>)>> {
    connection
        .prepare_cached(
            "SELECT track_id, artist, title, gone_at FROM account_loves WHERE scope = ?",
        )
        .and_then(|mut query| {
            query
                .query_map([scope], |row| {
                    let song = Favorite {
                        id: row.get(0)?,
                        artist: row.get(1)?,
                        title: row.get(2)?,
                        at: None,
                    };
                    Ok((song.id.clone(), (song, row.get(3)?)))
                })?
                .collect()
        })
        .context("cannot read what the account was told")
}

/// Whether a file is still a favorite. One that is out of reach is listed nowhere, as when its disk is
/// not connected.
fn kept(connection: &Connection, id: &str) -> Result<bool> {
    if !TrackId::from(id).is_local() {
        return Ok(false);
    }
    connection
        .prepare_cached("SELECT 1 FROM favorites WHERE track_id = ?")
        .and_then(|mut query| query.exists([id]))
        .context("cannot look for a favorite")
}

fn flag(connection: &Connection, name: &str, scope: &str) -> Result<Option<i64>> {
    connection
        .prepare_cached("SELECT value FROM flags WHERE key = ?1 || ?2")
        .and_then(|mut query| query.query_row([name, scope], |row| row.get(0)).optional())
        .context("cannot read how far the favorites were told")
}

fn raise(connection: &Connection, name: &str, scope: &str, value: i64) -> Result<()> {
    connection
        .execute(
            "INSERT OR REPLACE INTO flags (key, value) VALUES (?1 || ?2, ?3)",
            params![name, scope, value],
        )
        .context("cannot keep how far the favorites were told")?;
    Ok(())
}

fn lower(connection: &Connection, name: &str, scope: &str) -> Result<()> {
    connection
        .execute("DELETE FROM flags WHERE key = ?1 || ?2", [name, scope])
        .context("cannot keep how far the favorites were told")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use music::cover::signed::Covers;
    use storage::Database;

    use super::*;

    const SCOPE: &str = "tidal:ada";

    fn store(folder: &tempfile::TempDir) -> Store {
        let database = Database::at(folder.path().join("state.sqlite"));
        let store = Store::new(database, Arc::new(Covers::in_memory()));
        store.join().unwrap();
        store
    }

    fn song(title: &str, at: Option<i64>) -> Favorite {
        Favorite {
            id: format!("id of {title}"),
            artist: "Ada".into(),
            title: title.into(),
            at,
        }
    }

    /// Tells the account everything and returns the titles with their times, the removed ones first.
    fn tell(
        store: &Store,
        scope: &str,
        favorites: &[Favorite],
        now: i64,
    ) -> [Vec<(String, Option<i64>)>; 2] {
        let mut heard = [Vec::new(), Vec::new()];
        for part in store.untold_at(scope, favorites, now).unwrap() {
            let named = |marks: &[Mark]| -> Vec<_> {
                marks
                    .iter()
                    .map(|mark| (mark.title.clone(), mark.at))
                    .collect()
            };
            heard[0].extend(named(&part.asked.removed));
            heard[1].extend(named(&part.asked.added));
            store.told(scope, &part).unwrap();
        }
        heard
    }

    fn one(title: &str, at: Option<i64>) -> Vec<(String, Option<i64>)> {
        vec![(title.to_owned(), at)]
    }

    #[test]
    fn the_account_hears_of_all_favorites_once_and_then_of_changes() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let (old, undated) = (song("Old", Some(5)), song("Undated", None));
        let both = [old.clone(), undated.clone()];
        let [removed, added] = tell(&store, SCOPE, &both, 100);
        assert!(removed.is_empty());
        assert_eq!(added, [("Old".into(), Some(5)), ("Undated".into(), None)]);
        assert_eq!(tell(&store, SCOPE, &both, 200), [vec![], vec![]]);

        let new = [old.clone(), undated, song("New", None)];
        assert_eq!(tell(&store, SCOPE, &new, 300)[1], one("New", Some(300)));
        assert_eq!(
            tell(&store, SCOPE, &both, 400),
            [one("New", Some(400)), vec![]]
        );
        assert_eq!(
            tell(&store, "tidal:eve", &[old], 500)[1],
            one("Old", Some(5))
        );
    }

    #[test]
    fn a_favorite_that_comes_back_is_newer_than_its_removal() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorite = [song("Song", Some(5))];
        tell(&store, SCOPE, &favorite, 100);
        tell(&store, SCOPE, &[], 200);
        assert_eq!(
            tell(&store, SCOPE, &favorite, 300)[1],
            one("Song", Some(300))
        );
        tell(&store, SCOPE, &[], 400);
        let again = [song("Song", Some(450))];
        assert_eq!(tell(&store, SCOPE, &again, 500)[1], one("Song", Some(450)));
    }

    #[test]
    fn a_song_stays_while_another_release_of_it_is_a_favorite() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let single = song("Song", Some(5));
        let album = Favorite {
            id: "on the album".into(),
            ..single.clone()
        };
        let remaster = song("Song - Remastered 2011", Some(6));
        tell(
            &store,
            SCOPE,
            &[single, album.clone(), remaster.clone()],
            100,
        );
        let left = [album, remaster.clone()];
        assert_eq!(tell(&store, SCOPE, &left, 200), [vec![], vec![]]);
        assert_eq!(
            tell(&store, SCOPE, &[remaster], 300),
            [
                one("Song", Some(300)),
                one("Song - Remastered 2011", Some(301))
            ]
        );
    }

    #[test]
    fn a_library_that_is_suddenly_empty_waits_a_day() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let many: Vec<Favorite> = (0..2_500)
            .map(|at| song(&format!("Song {at}"), Some(at)))
            .collect();
        let sizes: Vec<usize> = store
            .untold_at(SCOPE, &many, 5_000)
            .unwrap()
            .iter()
            .map(|part| part.asked.added.len())
            .collect();
        assert_eq!(sizes, [1_000, 1_000, 500]);
        tell(&store, SCOPE, &many, 5_000);
        assert_eq!(tell(&store, SCOPE, &[], 6_000), [vec![], vec![]]);
        assert_eq!(tell(&store, SCOPE, &many, 7_000), [vec![], vec![]]);
        assert_eq!(tell(&store, SCOPE, &[], 8_000), [vec![], vec![]]);
        assert_eq!(tell(&store, SCOPE, &[], 8_000 + DOUBT)[0].len(), 2_500);
    }

    #[test]
    fn a_file_out_of_reach_is_still_a_favorite() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let file = [Favorite {
            id: TrackId::Local("/music/file.flac".into()).to_string(),
            ..song("File", Some(5))
        }];
        let favorites = store.open().unwrap();
        favorites
            .execute("INSERT INTO favorites VALUES (?, 5)", [&file[0].id])
            .unwrap();
        tell(&store, "local", &file, 100);
        assert_eq!(tell(&store, "local", &[], 200), [vec![], vec![]]);
        favorites.execute("DELETE FROM favorites", []).unwrap();
        assert_eq!(tell(&store, "local", &[], 300)[0], one("File", Some(300)));
    }

    #[test]
    fn the_next_account_hears_of_everything_and_nobody_of_nothing() {
        let folder = tempfile::tempdir().unwrap();
        let store = store(&folder);
        let favorite = [song("Song", None)];
        tell(&store, SCOPE, &favorite, 100);
        store.leave().unwrap();
        assert_eq!(tell(&store, SCOPE, &favorite, 200), [vec![], vec![]]);
        store.join().unwrap();
        assert_eq!(tell(&store, SCOPE, &favorite, 300)[1], one("Song", None));
    }
}
