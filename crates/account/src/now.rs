//! What plays on this device, on its way to the account.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::watch::Receiver;
use tokio::time::sleep;
use wire::Playing;

use crate::Member;

/// What becomes of the music on this device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Now {
    /// It plays from `position_ms` on.
    Playing(Box<Playing>),
    /// It is paused at `position_ms`, with [`Playing::paused`] set.
    Paused(Box<Playing>),
    /// The song is over or was left. The next one usually follows within [`GAP`], so the account is
    /// only told once it did not.
    Over,
}

/// How long another song may take to follow the one before it.
pub const GAP: Duration = Duration::from_secs(2);

/// What became of the music and when.
pub type Told = (Now, Instant);

/// Passes `news` on to the account of whoever `member` says is signed in, until the sender is gone.
/// News that pile up behind a slow answer collapse into the newest.
pub async fn pass_on(mut news: Receiver<Told>, member: impl Fn() -> Option<Arc<Member>>) {
    while news.changed().await.is_ok() {
        let (now, since) = news.borrow_and_update().clone();
        if now == Now::Over {
            tokio::select! {
                told = news.changed() => {
                    if told.is_err() {
                        return;
                    }
                    news.mark_changed();
                    continue;
                }
                () = sleep(GAP) => {}
            }
        }
        let Some(member) = member() else {
            continue;
        };
        let playing = match now {
            Now::Playing(mut playing) => {
                playing.position_ms += since.elapsed().as_millis() as u64;
                *playing
            }
            Now::Paused(playing) => *playing,
            Now::Over => Playing::default(),
        };
        if let Err(error) = crate::playing(&member, &playing).await {
            log::warn!("account: cannot tell what plays: {error:#}");
        }
    }
}
