//! The plays made on this phone and the ones a provider reports with their times, in the log the
//! desktop app keeps as well. With a Sonora account the log holds the plays of every device and
//! account.

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::{Context as _, Result};
use archive::history::{Applied, Edit, Logged, Store, now, remember};
use logic::history::{LOCAL_LIMIT, dedupe, merge_recent};
use music::{Plays, Track, TrackId};
use serde::Deserialize;
use spotify::SpotifyProvider;
use storage::Database;
use tokio::sync::Notify;

use crate::covers::Covers;
use crate::guard::attempt;

/// Whose plays a row holds, as the desktop app writes it: the slug of the account and the profile
/// signed in to it. An account whose profile is not known yet goes by its slug alone, which is how
/// the first versions of the app wrote every row.
pub(crate) fn scope(slug: &str, profile: Option<&str>) -> String {
    profile.map_or_else(|| slug.to_owned(), |profile| format!("{slug}:{profile}"))
}

/// The slug of the account a scope belongs to.
fn slug_of(scope: &str) -> &str {
    scope.split_once(':').map_or(scope, |(slug, _)| slug)
}

/// Takes in the list an earlier version of the app kept in `file`, and deletes it.
fn adopt(store: &Store, file: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Entry {
        provider: String,
        at: i64,
        track: Track,
    }
    let Ok(bytes) = std::fs::read(file) else {
        return Ok(());
    };
    let entries: Vec<Entry> = serde_json::from_slice(&bytes).unwrap_or_default();
    for Entry {
        provider,
        at,
        track,
    } in &entries
    {
        store.save(provider, provider, track, at.saturating_mul(1_000))?;
    }
    std::fs::remove_file(file).context("cannot delete the old history")
}

/// The plays of the scope, with the covers of Spotify that the first versions kept tiny at the size
/// lists show.
fn plays(store: &Store, scope: &str) -> Result<Vec<Logged>> {
    let mut plays = store.plays(scope)?;
    for Logged { track, .. } in &mut plays {
        if let Some(listed) = track.cover.as_deref().and_then(SpotifyProvider::listed_at) {
            track.cover = Some(listed.into());
        }
    }
    Ok(plays)
}

/// Folds `recent`, what the service of the account `slug` remembers without a time, behind the
/// plays that have one. Those of other accounts stand between its own by the time they were made.
fn merged(slug: &str, plays: Vec<Logged>, recent: Vec<Track>) -> Vec<Logged> {
    let (own, mut others): (Vec<Logged>, Vec<Logged>) =
        plays.into_iter().partition(|play| play.provider == slug);
    let mut own: Vec<Track> = own.into_iter().map(|play| play.track).collect();
    dedupe(&mut own);
    let made = own.len();
    let mut own = merge_recent(Ok(recent), own, LOCAL_LIMIT);
    let undated = own.split_off(made.min(own.len()));
    let mut seen = HashSet::new();
    others.retain(|Logged { provider, track }| {
        seen.insert((provider.clone(), track.id.clone(), track.added_at))
    });
    let of_slug = |track| Logged {
        provider: slug.to_owned(),
        track,
    };
    let mut plays: Vec<Logged> = own.into_iter().map(of_slug).chain(others).collect();
    plays.sort_by_key(|play| Reverse(play.track.added_at));
    plays.extend(undated.into_iter().map(of_slug));
    plays.truncate(LOCAL_LIMIT);
    plays
}

/// How far a provider's own history has been read past its newest page, which is all a refresh
/// reads again.
#[derive(Default)]
struct Paging {
    /// The plays read past the newest page as the list was scrolled to its end, newest first.
    older: Vec<Track>,
    /// Where the page after the last one read starts, while there is one.
    next: Option<String>,
}

/// A play log as a page shows it.
pub(crate) struct Log {
    /// The plays, newest first. `added_at` is when each was made, where that is known.
    pub plays: Vec<Logged>,
    /// Whether the provider holds older plays than these.
    pub more: bool,
    /// Whether these are the plays of every device and account, as a Sonora account keeps them.
    pub everywhere: bool,
}

type Job = Box<dyn FnOnce(&Store) + Send>;

/// The listening history of every profile, by [`scope`]. One thread of its own runs every read and
/// write in the order they were asked for, so a play is never written after the clear that followed
/// it.
pub(crate) struct History {
    jobs: Sender<Job>,
    /// The log itself, for the Sonora account to sync.
    store: Store,
    /// Raised by every change made here.
    edits: Arc<Notify>,
    paging: Mutex<HashMap<String, Paging>>,
}

impl History {
    /// Opens the history kept beside `file`, the list an earlier version wrote, which is taken
    /// in once.
    pub fn open(file: PathBuf, covers: Arc<Covers>) -> Self {
        let store = Store::new(Database::at(file.with_file_name("state.sqlite")), covers);
        let own = store.clone();
        let (jobs, asked) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("history".into())
            .spawn(move || {
                if let Some(Err(error)) = attempt(|| adopt(&own, &file)) {
                    log::warn!("history: the old list is not taken in: {error:#}");
                }
                for job in asked {
                    attempt(|| job(&own));
                }
            })
            .inspect_err(|error| log::error!("history: cannot start: {error}"))
            .ok();
        Self {
            jobs,
            store,
            edits: Arc::default(),
            paging: Mutex::default(),
        }
    }

    /// The log itself. Every call to it blocks.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// Returns once something was changed here since it was last called.
    pub async fn edited(&self) {
        self.edits.notified().await;
    }

    /// Queues a write whose failure is only logged.
    pub fn write(
        &self,
        what: &'static str,
        job: impl FnOnce(&Store) -> Result<()> + Send + 'static,
    ) {
        self.jobs
            .send(Box::new(move |store| {
                if let Err(error) = job(store) {
                    log::warn!("history: cannot {what}: {error:#}");
                }
            }))
            .ok();
    }

    /// Queues a change the Sonora account has to hear of.
    fn change(&self, what: &'static str, job: impl FnOnce(&Store) -> Result<()> + Send + 'static) {
        let edits = self.edits.clone();
        self.write(what, move |store| {
            job(store)?;
            edits.notify_one();
            Ok(())
        });
    }

    /// Runs `job` after everything asked for before it and answers with what it found.
    pub async fn ask<T: Send + 'static>(
        &self,
        job: impl FnOnce(&Store) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (answer, answered) = tokio::sync::oneshot::channel();
        self.jobs
            .send(Box::new(move |store| {
                answer.send(job(store)).ok();
            }))
            .ok();
        answered.await.context("the history has stopped")?
    }

    fn paging(&self) -> MutexGuard<'_, HashMap<String, Paging>> {
        self.paging.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives `profile` the plays an earlier version kept for the account `slug` without saying
    /// whose they were. There are none left once a profile has them.
    pub fn claim(&self, slug: &str, profile: &str) {
        let (slug, own) = (slug.to_owned(), scope(slug, Some(profile)));
        self.write("hand the plays over", move |store| store.claim(&slug, &own));
    }

    /// Writes down that `track` plays now, and answers with the time the log knows the play by. That is
    /// `began` for a play that goes on here from another device.
    pub fn note(&self, scope: &str, track: Track, began: Option<i64>) -> i64 {
        let (scope, at) = (scope.to_owned(), began.unwrap_or_else(now));
        self.change("save a play", move |store| {
            store.save(&scope, slug_of(&scope), &track, at)
        });
        at
    }

    /// Writes down how long the play of a song of the account `slug` that was noted `at` was heard so
    /// far, and whether that makes it a listen.
    pub fn heard(&self, slug: &str, id: &TrackId, at: i64, listened: Duration, counted: bool) {
        let (slug, id) = (slug.to_owned(), id.clone());
        self.change("save how long a play was heard", move |store| {
            store.heard(&slug, &id, at, listened, counted)
        });
    }

    /// Drops every play of one song.
    pub fn remove(&self, scope: &str, id: &str) {
        let (scope, id) = (scope.to_owned(), id.to_owned());
        self.change("remove a song", move |store| {
            store.remove(&scope, slug_of(&scope), &id, None).map(drop)
        });
    }

    /// Forgets how far the service's own history of the account `slug` was read, which signed out.
    /// The plays stay for the day its profile signs in again, as the desktop app keeps them.
    pub fn leave(&self, slug: &str) {
        self.paging().retain(|scope, _| slug_of(scope) != slug);
    }

    /// The songs of a profile's plays, newest first.
    #[cfg(test)]
    pub fn names(&self, scope: &str) -> Vec<String> {
        let (scope, (answer, answered)) = (scope.to_owned(), mpsc::channel());
        self.jobs
            .send(Box::new(move |store| {
                answer.send(plays(store, &scope)).unwrap_or_default()
            }))
            .ok();
        answered
            .recv()
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|play| play.track.name)
            .collect()
    }

    #[cfg(test)]
    pub fn settle(&self) {
        let (done, waited) = mpsc::channel();
        self.jobs
            .send(Box::new(move |_| done.send(()).unwrap_or_default()))
            .ok();
        waited.recv().ok();
    }

    /// The plays the log shows to a profile, newest first, without asking its provider.
    pub async fn logged(&self, scope: &str) -> Result<Log> {
        let scope = scope.to_owned();
        self.ask(move |store| {
            Ok(Log {
                plays: plays(store, &scope)?,
                more: false,
                everywhere: store.follows()?,
            })
        })
        .await
    }

    /// How often a profile played a song and in which second last, as far as the log goes.
    pub async fn plays_of(&self, scope: &str, track_id: &str) -> Result<(u32, Option<i64>)> {
        let (scope, track_id) = (scope.to_owned(), track_id.to_owned());
        self.ask(move |store| store.plays_of(&scope, slug_of(&scope), &track_id))
            .await
    }

    /// The log with `newest`, the newest page of what the provider itself remembers, folded in. A
    /// provider that dates its plays has them kept in the log.
    pub async fn opened(&self, scope: &str, newest: Plays) -> Result<Log> {
        {
            let mut paging = self.paging();
            let paging = paging.entry(scope.to_owned()).or_default();
            // A refresh reads the newest page only and keeps its place among the older ones.
            if paging.older.is_empty() {
                paging.next = newest.next.clone();
            }
        }
        self.folded(scope, newest).await
    }

    /// Where the provider's next page of older plays starts, unless the oldest one is in.
    pub fn next_page(&self, scope: &str) -> Option<String> {
        self.paging().get(scope)?.next.clone()
    }

    /// Takes in the page of older plays that `next_page` pointed at.
    pub async fn read_on(&self, scope: &str, newest: Plays, mut page: Plays) -> Result<Log> {
        {
            let mut paging = self.paging();
            let paging = paging.entry(scope.to_owned()).or_default();
            paging.next = page.next.take();
            if !page.dated {
                paging.older.append(&mut page.tracks);
            }
        }
        if page.dated {
            let (scope, edits) = (scope.to_owned(), self.edits.clone());
            self.ask(move |store| {
                keep(store, &scope, &mut page, &edits);
                Ok(())
            })
            .await?;
        }
        self.folded(scope, newest).await
    }

    async fn folded(&self, scope: &str, mut newest: Plays) -> Result<Log> {
        let (owned, edits) = (scope.to_owned(), self.edits.clone());
        let (plays, everywhere, newest) = self
            .ask(move |store| {
                keep(store, &owned, &mut newest, &edits);
                Ok((plays(store, &owned)?, store.follows()?, newest))
            })
            .await?;
        let mut recent = newest.tracks;
        if !newest.dated {
            // The provider's word for when a song joined something else is not when it was played.
            recent.iter_mut().for_each(|track| track.added_at = None);
        }
        let mut paging = self.paging();
        let paging = paging.entry(scope.to_owned()).or_default();
        recent.extend(paging.older.iter().cloned().map(|track| Track {
            added_at: None,
            ..track
        }));
        let plays = merged(slug_of(scope), plays, recent);
        if plays.len() >= LOCAL_LIMIT {
            paging.next = None;
        }
        Ok(Log {
            plays,
            more: paging.next.is_some(),
            everywhere,
        })
    }

    /// Removes the play of a track of the account `slug` made in the second `at`.
    pub async fn remove_play(
        &self,
        scope: &str,
        slug: &str,
        track_id: &str,
        at: i64,
    ) -> Result<()> {
        let (scope, slug) = (scope.to_owned(), slug.to_owned());
        let (track_id, edits) = (track_id.to_owned(), self.edits.clone());
        self.ask(move |store| {
            store.remove(&scope, &slug, &track_id, Some(at))?;
            edits.notify_one();
            Ok(())
        })
        .await
    }

    /// Removes every play of a profile from this device, or with a Sonora account everything that was
    /// played on any of them.
    pub async fn clear(&self, scope: &str) -> Result<()> {
        self.paging().remove(scope);
        let (scope, edits) = (scope.to_owned(), self.edits.clone());
        self.ask(move |store| {
            if let Applied::Wiped(wiped) = store.apply(Edit::Wipe(scope)) {
                wiped?;
            }
            edits.notify_one();
            Ok(())
        })
        .await
    }
}

/// Keeps the plays of a provider that dates them in the log, which takes them out of `plays`.
fn keep(store: &Store, scope: &str, plays: &mut Plays, edits: &Notify) {
    if !remember(store, scope, Some(slug_of(scope)), plays).is_empty() {
        edits.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, at: Option<i64>) -> Track {
        Track {
            id: Some(TrackId::from(id)),
            name: id.to_owned(),
            playable: true,
            added_at: at,
            ..Default::default()
        }
    }

    fn page(tracks: Vec<Track>, next: Option<&str>, dated: bool) -> Plays {
        Plays {
            tracks,
            next: next.map(str::to_owned),
            dated,
        }
    }

    fn ids(log: &Log) -> Vec<String> {
        log.plays
            .iter()
            .filter_map(|play| play.track.id.as_ref().map(TrackId::to_string))
            .collect()
    }

    /// A history in a folder of its own.
    fn fresh(name: &str) -> (History, PathBuf) {
        let folder =
            std::env::temp_dir().join(format!("sonora-history-{name}-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("history.json");
        (
            History::open(file.clone(), Arc::new(Covers::in_memory())),
            file,
        )
    }

    #[tokio::test]
    async fn a_songs_plays_are_counted_with_the_last_of_them() {
        let (history, _) = fresh("counts");
        let heard = page(
            vec![song("a", Some(9_000)), song("a", Some(5_000))],
            None,
            true,
        );
        history.opened("youtube", heard).await.unwrap();
        history.note("youtube", song("b", None), None);
        history.note("apple", song("a", None), None);
        let plays = history.plays_of("youtube", "a").await.unwrap();
        assert_eq!(plays, (2, Some(9_000)));
        assert_eq!(history.plays_of("youtube", "c").await.unwrap(), (0, None));
    }

    #[tokio::test]
    async fn every_play_is_listed_and_the_providers_songs_follow() {
        let (history, _) = fresh("folds");
        for id in ["a", "b", "a"] {
            history.note("youtube", song(id, None), None);
            std::thread::sleep(Duration::from_millis(3));
        }
        history.note("apple", song("other", None), None);
        let heard = page(vec![song("b", Some(9)), song("c", Some(9))], None, false);
        let log = history.opened("youtube", heard).await.unwrap();
        // The two plays of one song within a second are one line of the list.
        assert_eq!(ids(&log)[0], "a");
        assert_eq!(ids(&log).last().unwrap(), "c");
        assert_eq!(log.plays.last().unwrap().track.added_at, None);
        assert!(!log.more);
    }

    #[tokio::test]
    async fn dated_plays_are_kept_once_and_not_after_a_removal() {
        let (history, _) = fresh("dated");
        let heard = || {
            page(
                vec![song("a", Some(1_000_000)), song("b", Some(999_000))],
                None,
                true,
            )
        };
        assert_eq!(
            ids(&history.opened("deezer", heard()).await.unwrap()),
            ["a", "b"]
        );
        // The provider times the same play a little later the next time.
        let again = page(vec![song("a", Some(1_000_100))], None, true);
        assert_eq!(
            ids(&history.opened("deezer", again).await.unwrap()),
            ["a", "b"]
        );
        history
            .remove_play("deezer", "deezer", "a", 1_000_000)
            .await
            .unwrap();
        assert_eq!(
            ids(&history.opened("deezer", heard()).await.unwrap()),
            ["b"]
        );
        history.remove("deezer", "b");
        assert!(
            history
                .opened("deezer", heard())
                .await
                .unwrap()
                .plays
                .is_empty()
        );
    }

    #[tokio::test]
    async fn a_cleared_history_stays_clear_until_something_plays() {
        let (history, _) = fresh("clear");
        let heard = || page(vec![song("a", Some(1_000_000))], None, true);
        history.opened("deezer", heard()).await.unwrap();
        history.clear("deezer").await.unwrap();
        assert!(
            history
                .opened("deezer", heard())
                .await
                .unwrap()
                .plays
                .is_empty()
        );
        std::thread::sleep(Duration::from_millis(3));
        history.note("deezer", song("a", None), None);
        assert_eq!(
            history.opened("deezer", heard()).await.unwrap().plays.len(),
            1
        );
    }

    #[tokio::test]
    async fn older_pages_follow_and_a_refresh_keeps_them() {
        let (history, _) = fresh("pages");
        let newest = || page(vec![song("a", None)], Some("two"), false);
        assert!(history.opened("youtube", newest()).await.unwrap().more);
        assert_eq!(history.next_page("youtube").as_deref(), Some("two"));
        let log = history
            .read_on(
                "youtube",
                newest(),
                page(vec![song("b", None)], None, false),
            )
            .await
            .unwrap();
        assert_eq!(
            (ids(&log), log.more),
            (vec!["a".to_owned(), "b".to_owned()], false)
        );
        let log = history.opened("youtube", newest()).await.unwrap();
        assert_eq!(
            (ids(&log), log.more),
            (vec!["a".to_owned(), "b".to_owned()], false)
        );
    }

    #[tokio::test]
    async fn the_log_is_trimmed_to_its_limit() {
        let (history, _) = fresh("trim");
        let plays = (0..LOCAL_LIMIT as i64 + 3)
            .map(|at| song(&at.to_string(), Some(at)))
            .collect();
        let kept = history
            .opened("deezer", page(plays, None, true))
            .await
            .unwrap()
            .plays;
        assert_eq!(kept.len(), LOCAL_LIMIT);
        assert_eq!(kept.last().unwrap().track.added_at, Some(3));
    }

    #[tokio::test]
    async fn with_a_sonora_account_the_plays_of_every_account_stand_in_one_list() {
        let (history, _) = fresh("everywhere");
        let plays = |id: &str, at| page(vec![song(id, Some(at))], None, true);
        history
            .opened("deezer:ada", plays("1", 1_000))
            .await
            .unwrap();
        history
            .opened("tidal:ada", plays("1", 2_000))
            .await
            .unwrap();
        history
            .opened("deezer:ada", plays("2", 3_000))
            .await
            .unwrap();
        let heard = || page(vec![song("1", None), song("3", None)], None, false);
        let log = history.opened("deezer:ada", heard()).await.unwrap();
        assert_eq!(
            (ids(&log), log.everywhere),
            (vec!["2".into(), "1".into(), "3".into()], false)
        );

        history.ask(|store| store.join()).await.unwrap();
        let log = history.opened("deezer:ada", heard()).await.unwrap();
        let of: Vec<_> = log
            .plays
            .iter()
            .map(|play| (play.provider.as_str(), play.track.name.as_str()))
            .collect();
        assert!(log.everywhere);
        assert_eq!(
            of,
            [
                ("deezer", "2"),
                ("tidal", "1"),
                ("deezer", "1"),
                ("deezer", "3")
            ]
        );
        // One provider's song has the id of another one's.
        assert_eq!(
            history.plays_of("deezer:ada", "1").await.unwrap(),
            (1, Some(1_000))
        );
        history
            .remove_play("deezer:ada", "tidal", "1", 2_000)
            .await
            .unwrap();
        assert_eq!(history.names("deezer:ada"), ["2", "1"]);
    }

    #[tokio::test]
    async fn the_old_list_is_taken_in_once_and_covers_are_stored_bare() {
        let (_, file) = fresh("adopt");
        let folder = file.with_file_name("old");
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("history.json");
        let cover = "https://a.example/rest/getCoverArt?u=ada&t=tok&s=salt&id=1";
        let track = Track {
            cover: Some(cover.into()),
            ..song("a", None)
        };
        let entry = serde_json::json!([{ "provider": "subsonic", "at": 5, "track": track }]);
        std::fs::write(&file, entry.to_string()).unwrap();
        let history = History::open(file.clone(), Arc::new(Covers::in_memory()));
        let log = history.opened("subsonic", Plays::default()).await.unwrap();
        assert_eq!(log.plays[0].track.added_at, Some(5));
        assert_eq!(log.plays[0].track.cover.as_deref(), Some(cover));
        assert!(!file.exists());
        let stored = std::fs::read(folder.join("state.sqlite")).unwrap();
        assert!(!String::from_utf8_lossy(&stored).contains("salt&"));
    }

    #[tokio::test]
    async fn plays_that_name_no_profile_go_to_the_first_one_signed_in() {
        let (history, _) = fresh("claim");
        let heard = || {
            page(
                vec![song("old", Some(1_000_000)), song("gone", Some(999_000))],
                None,
                true,
            )
        };
        history.opened("deezer", heard()).await.unwrap();
        history.remove("deezer", "gone");
        history.note("deezer-2", song("beside", None), None);
        history.claim("deezer", "ada");
        history.claim("deezer", "bob");
        assert_eq!(history.names("deezer:ada"), ["old"]);
        assert!(history.names("deezer:bob").is_empty() && history.names("deezer").is_empty());
        assert_eq!(
            history.names("deezer-2"),
            ["beside"],
            "another account of the service keeps its own"
        );
        // What was removed before the update stays out after it.
        assert_eq!(
            ids(&history.opened("deezer:ada", heard()).await.unwrap()),
            ["old"]
        );
    }

    #[tokio::test]
    async fn a_cleared_history_stays_clear_for_the_profile_that_takes_it_over() {
        let (history, _) = fresh("horizon");
        let heard = || page(vec![song("a", Some(1_000_000))], None, true);
        history.clear("deezer").await.unwrap();
        history.claim("deezer", "ada");
        assert!(
            history
                .opened("deezer:ada", heard())
                .await
                .unwrap()
                .plays
                .is_empty()
        );
        assert_eq!(
            history
                .opened("deezer:bob", heard())
                .await
                .unwrap()
                .plays
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_sign_out_keeps_the_plays_and_forgets_how_far_was_read() {
        let (history, _) = fresh("leave");
        for scope in ["youtube:ada", "youtube:bob"] {
            history
                .opened(scope, page(vec![], Some("two"), false))
                .await
                .unwrap();
        }
        history.note("youtube:ada", song("a", None), None);
        history.leave("youtube");
        assert_eq!(
            (
                history.next_page("youtube:ada"),
                history.next_page("youtube:bob")
            ),
            (None, None)
        );
        assert_eq!(history.names("youtube:ada"), ["a"]);
        assert!(history.names("youtube:bob").is_empty());
    }
}
