//! The listener's Sonora account, which stands apart from the accounts they play from. It signs the
//! phone in with a mailed code, keeps the history here and the one the account holds the same and
//! tells the account what plays. How the server is spoken to is the desktop's own crate.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use account::{Member, Playing, Refusal};
use anyhow::{Context as _, Result};
use tokio::sync::{Notify, watch};

use crate::history::History;
use crate::{CoreError, Sonora};

/// How long a change waits for the ones that follow it, so a run of them goes out at once.
const SETTLE: Duration = Duration::from_secs(2);

/// The Sonora account the phone is signed in to.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct SonoraAccount {
    /// What the listener goes by there.
    pub name: String,
    pub email: String,
    /// The address of their page.
    pub page: String,
    pub sync: HistorySync,
}

/// How the history here stands next to the one the account holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HistorySync {
    Syncing,
    Synced,
    /// The server could not be reached. The changes are kept and go out once it is.
    Waiting,
}

/// How a step of the sign-in went.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum SonoraEntry {
    Done,
    BadEmail,
    BadServer,
    /// The server takes no new accounts.
    Closed,
    /// The code is wrong or ran out.
    WrongCode,
    /// Too much was asked in a short time.
    Busy,
    Unreachable,
}

/// Hears of the Sonora account. Called from a background thread.
#[uniffi::export(with_foreign)]
pub trait SonoraAccountWatcher: Send + Sync {
    /// The phone was signed in or out, or the sync stands differently.
    fn changed(&self);
    /// The history holds other plays than before, as those of another device.
    fn history_changed(&self);
    /// The phone was signed out from elsewhere.
    fn dismissed(&self);
}

struct State {
    member: Option<Arc<Member>>,
    sync: HistorySync,
}

/// Keeps the history of the phone and the account in step for as long as somebody is signed in.
pub(crate) struct Following {
    history: Arc<History>,
    state: Mutex<State>,
    /// Asks for a sync at once.
    due: Notify,
    /// What the account should show as playing. Only the newest news matters.
    news: watch::Sender<Playing>,
    watcher: Mutex<Option<Arc<dyn SonoraAccountWatcher>>>,
}

impl Following {
    /// Takes up the sign-in of the last launch. It reads a small file.
    pub fn open(history: Arc<History>) -> Self {
        Self::of(history, account::restore())
    }

    fn of(history: Arc<History>, member: Option<Member>) -> Self {
        let signed_in = member.is_some();
        // A backup brings the log to another phone and leaves every sign-in behind.
        history.write("match the account", move |store| {
            match (signed_in, store.follows()?) {
                (true, false) => store.join(),
                (false, true) => store.leave(),
                _ => Ok(()),
            }
        });
        let following = Self {
            history,
            state: Mutex::new(State {
                member: member.map(Arc::new),
                sync: HistorySync::Syncing,
            }),
            due: Notify::new(),
            news: watch::Sender::new(Playing::default()),
            watcher: Mutex::default(),
        };
        following.sync_now();
        following
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn member(&self) -> Option<Arc<Member>> {
        self.state().member.clone()
    }

    /// Whether `member` is still the one signed in.
    fn holds(&self, member: &Arc<Member>) -> bool {
        self.state()
            .member
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, member))
    }

    fn tell_app(&self, tell: impl FnOnce(&dyn SonoraAccountWatcher)) {
        let watcher = self
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(watcher) = watcher {
            tell(&*watcher);
        }
    }

    fn stand(&self, sync: HistorySync) {
        if std::mem::replace(&mut self.state().sync, sync) != sync {
            self.tell_app(|watcher| watcher.changed());
        }
    }

    /// Asks the account at once for what other devices did, as when the network is back.
    pub fn sync_now(&self) {
        self.due.notify_one();
    }

    /// Syncs whenever that is asked for and after every change made here.
    pub async fn keep_up(&self) {
        let settled = || async {
            self.history.edited().await;
            tokio::time::sleep(SETTLE).await;
        };
        loop {
            tokio::select! {
                () = self.due.notified() => {}
                () = settled() => {}
            }
            if let Some(member) = self.member() {
                self.sync(member).await;
            }
        }
    }

    /// Hands over what changed here and takes in what changed elsewhere. What fails stays noted in the
    /// log and goes out with the next one.
    async fn sync(&self, member: Arc<Member>) {
        let synced = account::sync(&member, self.history.store()).await;
        if !self.holds(&member) {
            return;
        }
        match synced {
            Ok(changed) => {
                self.stand(HistorySync::Synced);
                if changed {
                    self.tell_app(|watcher| watcher.history_changed());
                }
            }
            Err(error) if Refusal::of(&error) == Some(Refusal::SignedOut) => {
                self.part().await;
                self.tell_app(|watcher| watcher.dismissed());
            }
            Err(error) => {
                log::warn!("account: cannot sync the history: {error:#}");
                self.stand(HistorySync::Waiting);
            }
        }
    }

    /// Says what plays, or that nothing does.
    pub fn plays(&self, playing: Playing) {
        if self.state().member.is_some() {
            self.news.send_replace(playing);
        }
    }

    /// Passes on what plays. News that pile up behind a slow answer collapse into the newest.
    pub async fn pass_on(&self) {
        let mut news = self.news.subscribe();
        while news.changed().await.is_ok() {
            let playing = news.borrow_and_update().clone();
            let Some(member) = self.member() else {
                continue;
            };
            if let Err(error) = account::playing(&member, &playing).await {
                log::warn!("account: cannot tell what plays: {error:#}");
            }
        }
    }

    /// Signs in with a mailed code. Everything the history here holds goes to the account.
    async fn enter(&self, server: &str, email: &str, code: &str, device: &str) -> Result<()> {
        let member = account::enter_as(server, email, code, device).await?;
        self.history.ask(|store| store.join()).await?;
        let kept = member.clone();
        tokio::task::spawn_blocking(move || account::keep(&kept))
            .await
            .context("the write stopped")??;
        *self.state() = State {
            member: Some(Arc::new(member)),
            sync: HistorySync::Syncing,
        };
        self.sync_now();
        self.tell_app(|watcher| {
            watcher.changed();
            // The list shows the plays of every account on the phone from here on.
            watcher.history_changed();
        });
        Ok(())
    }

    /// Signs the phone out. What it played stays here and with the account.
    async fn leave(&self) {
        let Some(member) = self.part().await else {
            return;
        };
        if let Err(error) = account::leave(&member).await {
            log::warn!("account: cannot end the sign-in on the server: {error:#}");
        }
    }

    /// Forgets the sign-in here and takes the plays of other devices out of the history.
    async fn part(&self) -> Option<Arc<Member>> {
        let member = self.state().member.take()?;
        account::forget();
        if let Err(error) = self.history.ask(|store| store.leave()).await {
            log::warn!("account: cannot leave the account: {error:#}");
        }
        self.tell_app(|watcher| {
            watcher.changed();
            watcher.history_changed();
        });
        Some(member)
    }

    fn account(&self) -> Option<SonoraAccount> {
        let state = self.state();
        let member = state.member.as_ref()?;
        Some(SonoraAccount {
            name: member.name.clone(),
            email: member.email.clone(),
            page: member.page(),
            sync: state.sync,
        })
    }
}

/// What a failed step of the sign-in tells the listener.
fn entry(outcome: Result<()>) -> SonoraEntry {
    let Err(error) = outcome else {
        return SonoraEntry::Done;
    };
    log::warn!("account: cannot sign in: {error:#}");
    match Refusal::of(&error) {
        Some(Refusal::BadAddress) => SonoraEntry::BadEmail,
        Some(Refusal::Closed) => SonoraEntry::Closed,
        Some(Refusal::WrongCode) => SonoraEntry::WrongCode,
        Some(Refusal::Busy) => SonoraEntry::Busy,
        Some(Refusal::SignedOut) | None => SonoraEntry::Unreachable,
    }
}

#[uniffi::export]
impl Sonora {
    /// The Sonora account the phone is signed in to.
    pub fn sonora_account(&self) -> Option<SonoraAccount> {
        self.following.account()
    }

    /// Tells `watcher` of the Sonora account from now on.
    pub fn watch_sonora_account(&self, watcher: Arc<dyn SonoraAccountWatcher>) {
        *self
            .following
            .watcher
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(watcher);
    }

    /// Has the server mail a code to `email`. An empty `server` means the official one.
    pub async fn ask_sonora_code(
        &self,
        server: String,
        email: String,
    ) -> Result<SonoraEntry, CoreError> {
        let email = email.trim().to_owned();
        if email.is_empty() {
            return Ok(SonoraEntry::BadEmail);
        }
        let Some(server) = account::address(&server) else {
            return Ok(SonoraEntry::BadServer);
        };
        self.run(async move { Ok(entry(account::ask(&server, &email).await)) })
            .await
    }

    /// Signs the phone in with the code mailed to `email`. `device` is what the listener knows this
    /// phone by in the list of their devices.
    pub async fn enter_sonora_account(
        &self,
        server: String,
        email: String,
        code: String,
        device: String,
    ) -> Result<SonoraEntry, CoreError> {
        let Some(server) = account::address(&server) else {
            return Ok(SonoraEntry::BadServer);
        };
        let code: String = code.split_whitespace().collect();
        if code.is_empty() {
            return Ok(SonoraEntry::WrongCode);
        }
        let following = self.following.clone();
        self.run(async move {
            Ok(entry(
                following.enter(&server, email.trim(), &code, &device).await,
            ))
        })
        .await
    }

    /// Signs the phone out of the Sonora account.
    pub async fn leave_sonora_account(&self) -> Result<(), CoreError> {
        let following = self.following.clone();
        self.run(async move {
            following.leave().await;
            Ok(())
        })
        .await
    }

    /// Asks the Sonora account for what other devices played. The app calls it when it comes to the
    /// front and every minute it stays there. Changes made here go out by themselves.
    pub fn sync_history(&self) {
        self.following.sync_now();
    }
}

#[cfg(test)]
mod tests {
    use music::{Track, TrackId};

    use super::*;
    use crate::covers::Covers;

    fn history() -> Arc<History> {
        let folder = std::env::temp_dir().join(format!("sonora-follow-{}", fastrand::u64(..)));
        std::fs::create_dir_all(&folder).unwrap();
        Arc::new(History::open(
            folder.join("history.json"),
            Arc::new(Covers::in_memory()),
        ))
    }

    #[tokio::test]
    async fn a_log_that_came_without_its_sign_in_follows_nobody() {
        let history = history();
        history.ask(|store| store.join()).await.unwrap();
        let track = Track {
            id: Some(TrackId::from("a")),
            name: "a".into(),
            ..Default::default()
        };
        history.note("deezer:ada", track);
        let following = Following::of(history.clone(), None);
        assert!(!history.ask(|store| store.follows()).await.unwrap());
        assert_eq!(following.account(), None);
        assert_eq!(history.names("deezer:ada"), ["a"]);
    }
}
