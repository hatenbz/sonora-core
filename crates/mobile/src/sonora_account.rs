//! The listener's Sonora account, which stands apart from the accounts they play from. It signs the
//! phone in with a mailed code, keeps the history here and the one the account holds the same and
//! tells the account what plays. How the server is spoken to is the desktop's own crate.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use account::{Elsewhere, GAP, Member, News, Now, Order, Refusal, Told};
use anyhow::{Context as _, Result};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::{Notify, watch};

use crate::history::History;
use crate::library::Libraries;
use crate::player::far::DeviceRow;
use crate::player::{Command, Playback};
use crate::{CoreError, Sonora};

/// How long a change waits for the ones that follow it, so a run of them goes out at once.
const SETTLE: Duration = Duration::from_millis(300);
/// How long a sync that failed waits for another try, unless something asks for one before.
const AGAIN: Duration = Duration::from_secs(60);
/// How long a change of the favorites waits for the ones that follow it.
const LOVES_SETTLE: Duration = Duration::from_secs(10);
/// How long favorites that could not be sent wait for another try, unless something changes before.
const LOVES_AGAIN: Duration = Duration::from_secs(10 * 60);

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
    /// Another device came, went, or started or stopped its song.
    fn elsewhere(&self);
    /// Another device has the phone play at `percent` of its volume.
    fn volume(&self, percent: u8);
}

/// What the account may ask of the player.
pub(crate) struct Hands {
    /// Stops the music, since another device goes on with it.
    pub pause: Box<dyn Fn() + Send + Sync>,
    /// Fetches a song another device plays, in case the listener goes on with it here.
    pub warm: Box<dyn Fn(&account::Song) + Send + Sync>,
    /// Shows the other devices and takes their orders.
    pub player: crate::player::Handle,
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
    /// Has the account told of a like that was taken back. Set at the start as well, since the last
    /// run may have ended before it was.
    unliked: Notify,
    /// Has a connection that broke opened again at once.
    hurry: Notify,
    /// What the account should show as playing and since when. Only the newest news matters.
    news: watch::Sender<Told>,
    /// Whether the app is in front, which is when the listener wants to see what other devices do.
    front: watch::Sender<bool>,
    /// Counts the sign-ins and sign-outs.
    members: watch::Sender<u64>,
    /// What another device plays and when it was told.
    elsewhere: Mutex<Option<(Elsewhere, Instant)>>,
    /// What moves the player.
    hands: OnceLock<Hands>,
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
            unliked: {
                let unliked = Notify::new();
                unliked.notify_one();
                unliked
            },
            hurry: Notify::new(),
            news: watch::Sender::new((Now::Over, Instant::now())),
            front: watch::Sender::new(false),
            members: watch::Sender::default(),
            elsewhere: Mutex::default(),
            hands: OnceLock::new(),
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

    /// Asks the account at once for what other devices did.
    pub fn sync_now(&self) {
        self.due.notify_one();
    }

    /// Takes in that the phone has a network again.
    pub fn reconnected(&self) {
        self.hurry.notify_one();
        self.sync_now();
    }

    /// Takes in whether the app is in front.
    pub fn come_to_front(&self, front: bool) {
        let before = self.front.send_replace(front);
        if let (true, false, Some(hands)) = (before, front, self.hands.get()) {
            hands.player.stage().left();
        }
        if front && !before {
            self.reconnected();
        }
    }

    /// Takes what moves the player. Called once.
    pub fn take_hands(&self, hands: Hands) {
        self.hands.set(hands).ok();
    }

    /// Keeps a connection to the account open while the app is in front or plays, over which it tells
    /// what other devices do. Nobody would see it otherwise, and it would cost battery.
    pub async fn listen(&self) {
        let mut news = self.news.subscribe();
        let mut front = self.front.subscribe();
        let mut members = self.members.subscribe();
        loop {
            let wanted =
                *front.borrow_and_update() || matches!(news.borrow_and_update().0, Now::Playing(_));
            members.borrow_and_update();
            let member = self.member().filter(|_| wanted);
            let follow = async {
                let Some(member) = &member else {
                    return std::future::pending().await;
                };
                account::follow(member, "phone", &self.hurry, |news| self.hear(news)).await;
                // the sync finds out by itself that the sign-in ended
                self.sync_now();
                std::future::pending::<()>().await
            };
            let still_playing = |news: &Told| matches!(news.0, Now::Playing(_));
            let changed = async {
                loop {
                    let told = tokio::select! {
                        told = members.changed() => return told.is_ok(),
                        told = front.changed() => told,
                        told = news.changed() => told,
                    };
                    if told.is_err() {
                        return false;
                    }
                    let now =
                        *front.borrow_and_update() || still_playing(&news.borrow_and_update());
                    if now != wanted {
                        // a song that follows the last one leaves the connection alone
                        tokio::time::sleep(GAP).await;
                        if (*front.borrow() || still_playing(&news.borrow())) != wanted {
                            return true;
                        }
                    }
                }
            };
            tokio::select! {
                () = follow => {}
                goes_on = changed => if !goes_on {
                    return;
                }
            }
        }
    }

    /// Takes in what the account tells.
    fn hear(&self, news: News) {
        match news {
            News::Open => {
                if let Some(hands) = self.hands.get() {
                    hands.player.stage().opened();
                }
                self.sync_now();
                // the account may have forgotten what plays here
                self.news
                    .send_if_modified(|(now, _)| matches!(now, Now::Playing(_)));
            }
            News::History => self.sync_now(),
            News::Elsewhere(found) => {
                if let (Some(found), Some(hands), true) =
                    (&found, self.hands.get(), *self.front.borrow())
                {
                    (hands.warm)(&found.song);
                }
                if let Some(hands) = self.hands.get() {
                    hands.player.stage().found(found.as_deref().cloned());
                }
                self.turn(found.map(|found| (*found, Instant::now())));
            }
            News::Devices(devices) => {
                if let Some(hands) = self.hands.get() {
                    hands.player.stage().connected(devices);
                }
                self.tell_app(|watcher| watcher.elsewhere());
            }
            News::Order(order) => {
                if let Order::Volume { percent } = *order {
                    self.tell_app(|watcher| watcher.volume(percent.min(100)));
                } else if let Some(hands) = self.hands.get() {
                    hands.player.obey(*order);
                }
            }
            News::Taken => {
                if let Some(hands) = self.hands.get() {
                    (hands.pause)();
                }
            }
        }
    }

    fn turn(&self, found: Option<(Elsewhere, Instant)>) {
        let mut elsewhere = self
            .elsewhere
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if elsewhere.is_none() && found.is_none() {
            return;
        }
        *elsewhere = found;
        drop(elsewhere);
        self.tell_app(|watcher| watcher.elsewhere());
    }

    /// What another device plays, with how far into it that device is by now.
    fn elsewhere(&self) -> Option<Elsewhere> {
        let elsewhere = self
            .elsewhere
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let (found, told) = elsewhere.as_ref()?;
        let mut found = found.clone();
        if found.playing {
            found.position_ms += told.elapsed().as_millis() as u64;
        }
        if found.song.duration_ms > 0 {
            found.position_ms = found.position_ms.min(found.song.duration_ms);
        }
        Some(found)
    }

    /// Takes the orders for other devices to the account, and has the clock of the one on the stage go on.
    pub async fn send_orders(&self, orders: &tokio::sync::Mutex<UnboundedReceiver<(i64, Order)>>) {
        let mut orders = orders.lock().await;
        loop {
            let order = tokio::select! {
                order = orders.recv() => order,
                () = tokio::time::sleep(Duration::from_secs(1)) => {
                    if let Some(hands) = self.hands.get() {
                        hands.player.stage().tick();
                    }
                    continue;
                }
            };
            let Some((to, order)) = order else { return };
            let Some(member) = self.member() else {
                continue;
            };
            if let Err(error) = account::order(&member, to, order).await {
                log::warn!("account: the other device cannot be reached: {error:#}");
                if let Some(hands) = self.hands.get() {
                    hands.player.stage().lost();
                }
            }
        }
    }

    /// Syncs whenever that is asked for and after every change made here.
    pub async fn keep_up(&self) {
        let settled = || async {
            self.history.edited().await;
            tokio::time::sleep(SETTLE).await;
        };
        loop {
            let failed = self.state().sync == HistorySync::Waiting;
            tokio::select! {
                () = self.due.notified() => {}
                () = settled() => {}
                () = tokio::time::sleep(AGAIN), if failed => {}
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
    pub fn plays(&self, now: Now) {
        self.news.send_replace((now, Instant::now()));
    }

    /// Passes on what plays for as long as the core runs.
    pub async fn pass_on(&self) {
        account::pass_on(self.news.subscribe(), || self.member()).await;
    }

    /// Tells the account of the favorite songs of every service as they change, and of all of them after
    /// a sign-in. What could not be sent goes out with a later change.
    pub async fn pass_on_favorites(&self, library: &Libraries) {
        let (mut changes, mut members) = (library.changes(), self.members.subscribe());
        let mut told: HashMap<String, Arc<Vec<music::Track>>> = HashMap::new();
        let mut failed = false;
        loop {
            let changed = tokio::select! {
                changed = changes.changed() => changed,
                changed = members.changed() => {
                    told.clear();
                    changed
                }
                () = self.unliked.notified() => Ok(()),
                () = tokio::time::sleep(LOVES_AGAIN), if failed => Ok(()),
            };
            if changed.is_err() {
                return;
            }
            // a like taken back at once is not worth telling of
            tokio::time::sleep(LOVES_SETTLE).await;
            changes.borrow_and_update();
            let Some(member) = self.member() else {
                continue;
            };
            let mut news = library.confirmed_favorites();
            news.retain(|(slug, songs)| {
                !(told.get(slug)).is_some_and(|told| Arc::ptr_eq(told, songs))
            });
            let favorites = (news.iter())
                .flat_map(|(_, songs)| songs.iter().filter_map(account::favorite))
                .collect();
            // also without news, since a like may have been taken back
            let sent = account::love(&member, self.history.store(), favorites).await;
            failed = sent.is_err();
            match sent {
                Ok(()) => told.extend(news),
                Err(error) => log::warn!("account: cannot send the favorites: {error:#}"),
            }
        }
    }

    /// Notes that the listener took back the like of `song`, for the account to hear with the next word
    /// of the favorites.
    pub fn unloved(&self, song: &music::Track, library: &Libraries) {
        let Some(song) = account::favorite(song) else {
            return;
        };
        let left: Vec<_> = (library.confirmed_favorites().iter())
            .flat_map(|(_, songs)| songs.iter().filter_map(account::favorite))
            .collect();
        if let Err(error) = self.history.store().unloved(&song, &left) {
            log::warn!("account: cannot note a like that was taken back: {error:#}");
        }
        self.unliked.notify_one();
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
        self.members.send_modify(|count| *count += 1);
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
        self.members.send_modify(|count| *count += 1);
        self.turn(None);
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
        Some(Refusal::WrongCode | Refusal::Expired) => SonoraEntry::WrongCode,
        Some(Refusal::Busy) => SonoraEntry::Busy,
        Some(Refusal::SignedOut | Refusal::NotAServer) | None => SonoraEntry::Unreachable,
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

    /// Says whether the app is in front. While it is, and while it plays, the Sonora account tells at
    /// once what other devices do. Changes made here always go out by themselves.
    pub fn follow_sonora_account(&self, front: bool) {
        self.following.come_to_front(front);
    }

    /// The places the music can play at, this phone first. Empty while no other Sonora app of the
    /// listener is connected. [`SonoraAccountWatcher::elsewhere`] tells when it changed.
    pub fn device_rows(&self) -> Vec<DeviceRow> {
        self.player.stage().devices()
    }

    /// Chooses where the music plays. The player shows the device `id` and controls it from then on, and
    /// what plays on the phone goes on there. Nothing stands for this phone, which goes on with what the
    /// chosen device plays. Answers what the player shows now.
    pub fn choose_device(&self, id: Option<i64>) -> Playback {
        match id {
            Some(id) => {
                if self.player.stage().choose(id) {
                    self.player.send_own(Command::Aside);
                }
            }
            None if self.player.stage().away() == Some(true) => {
                if let Some(playback) = self.continue_here() {
                    return playback;
                }
                self.player.stage().come_back();
            }
            None => self.player.stage().come_back(),
        }
        self.player.playback()
    }

    /// Says how loud the phone plays, in percent, whenever that changed.
    pub fn tell_volume(&self, percent: u8) {
        self.player.sounds_at(percent.min(100));
    }

    /// Sets the volume of the chosen device, in percent.
    pub fn set_away_volume(&self, percent: u8) {
        self.player.stage().set_volume(percent.min(100));
    }
}

impl Sonora {
    /// Goes on here with what another device plays, from where it is there, and has that device pause.
    /// Answers nothing when there is nothing this phone can play.
    fn continue_here(&self) -> Option<Playback> {
        let found = self.following.elsewhere()?;
        let slug = self.accounts.slug_like(&found.song.provider)?;
        let of_account = |song: &&account::Song| song.provider == found.song.provider;
        let tracks: Vec<music::Track> = std::iter::once(&found.song)
            .chain(found.next.iter().filter(of_account))
            .map(account::track)
            .collect();
        if !tracks.first()?.playable {
            return None;
        }
        if let Some(member) = self.following.member() {
            self.runtime.spawn(async move {
                if let Err(error) = account::take(&member).await {
                    log::warn!("account: cannot pause the other devices: {error:#}");
                }
            });
        }
        self.player.stage().come_back();
        Some(self.player.tap(Command::Continue {
            slug,
            tracks,
            at: Duration::from_millis(found.position_ms),
            began: found.began,
        }))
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
        history.note("deezer:ada", track, None);
        let following = Following::of(history.clone(), None);
        assert!(!history.ask(|store| store.follows()).await.unwrap());
        assert_eq!(following.account(), None);
        assert_eq!(history.names("deezer:ada"), ["a"]);
    }
}
