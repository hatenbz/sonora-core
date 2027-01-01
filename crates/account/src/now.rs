//! What plays on this device, on its way to the account.

use std::future::pending;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::Result;
use tokio::sync::watch::Receiver;
use tokio::time::sleep;
use wire::Playing;

use crate::{Member, Refusal, live};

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

impl Now {
    /// What the account hears from a device that takes no part in Sonora Remote. Only friends see it, so it
    /// is the song that plays and since when, and nothing else of the player.
    pub fn for_friends(self) -> Self {
        match self {
            Self::Playing(playing) => Self::Playing(Box::new(Playing {
                song: playing.song,
                position_ms: playing.position_ms,
                began: playing.began,
                ..Playing::default()
            })),
            Self::Paused(_) | Self::Over => Self::Over,
        }
    }
}

/// How long another song may take to follow the one before it. The end of the music is told once it is that
/// old.
pub const GAP: Duration = Duration::from_secs(2);

/// How long the first try to repeat news that did not arrive waits. Every further one waits twice as
/// long, up to `EVERY`.
const AGAIN: Duration = Duration::from_secs(5);
const EVERY: Duration = Duration::from_secs(60);

/// How long a report may be in bytes. The server takes a little more.
const LONGEST: usize = 120 * 1024;

/// What became of the music and when.
pub type Told = (Now, Instant);

/// Passes `news` on to the account of whoever `member` says is signed in, until the sender is gone.
/// News that pile up behind a slow answer collapse into the newest, and what did not arrive is told
/// again until there is something newer.
pub async fn pass_on(news: Receiver<Told>, member: impl Fn() -> Option<Arc<Member>>) {
    let tell = |now, since| {
        let member = member();
        async move {
            let Some(member) = member else { return Ok(()) };
            let playing = fitted(report(now, since, live::is_old(&member.server)));
            crate::playing(&member, &playing).await
        }
    };
    keep_telling(news, tell).await;
}

/// Calls `tell` with every one of the `news`, and again after a while when that failed.
async fn keep_telling<F>(mut news: Receiver<Told>, tell: impl Fn(Now, Instant) -> F)
where
    F: Future<Output = Result<()>>,
{
    let mut again: Option<Duration> = None;
    loop {
        let waited = async {
            match again {
                Some(wait) => sleep(wait).await,
                None => pending().await,
            }
        };
        tokio::select! {
            told = news.changed() => {
                if told.is_err() {
                    return;
                }
                again = None;
            }
            () = waited => {}
        }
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
                () = sleep(GAP.saturating_sub(since.elapsed())) => {}
            }
        }
        again = match tell(now, since).await {
            Err(error) => {
                log::warn!("account: cannot tell what plays: {error:#}");
                let wait = again.map_or(AGAIN, |wait| (wait * 2).min(EVERY));
                (Refusal::of(&error) != Some(Refusal::SignedOut)).then_some(wait)
            }
            Ok(()) => None,
        };
    }
}

/// What the account is told by now of the news from `since`. An `old` server takes a paused song for
/// one that plays, so it hears that nothing does.
fn report(now: Now, since: Instant, old: bool) -> Playing {
    match now {
        Now::Playing(mut playing) => {
            playing.position_ms += since.elapsed().as_millis() as u64;
            *playing
        }
        Now::Paused(playing) if !old => *playing,
        Now::Paused(_) | Now::Over => Playing::default(),
    }
}

/// `playing` with as many of the coming songs as the server takes, the nearest ones first. The details name
/// them all the same, in far less room.
fn fitted(mut playing: Playing) -> Playing {
    let too_long = |playing: &Playing| {
        serde_json::to_vec(playing).is_ok_and(|written| written.len() > LONGEST)
    };
    while !playing.next.is_empty() && too_long(&playing) {
        playing.next.truncate(playing.next.len() / 2);
    }
    if too_long(&playing) {
        playing.details = None;
    }
    playing
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use tokio::sync::watch;
    use wire::Song;

    use super::*;

    fn paused(name: &str) -> Now {
        Now::Paused(Box::new(Playing {
            song: Some(Song {
                name: name.into(),
                ..Song::default()
            }),
            paused: true,
            ..Playing::default()
        }))
    }

    #[tokio::test(start_paused = true)]
    async fn news_that_did_not_arrive_are_told_again_until_there_are_newer_ones() {
        let (sender, news) = watch::channel((Now::Over, Instant::now()));
        let told = RefCell::new(Vec::new());
        let telling = keep_telling(news, |now, _| {
            told.borrow_mut().push(now);
            let arrives = told.borrow().len() > 3;
            async move {
                match arrives {
                    true => Ok(()),
                    false => anyhow::bail!("no network"),
                }
            }
        });
        let playing = async {
            sender.send_replace((paused("a"), Instant::now()));
            sleep(AGAIN + Duration::from_secs(1)).await;
            sender.send_replace((paused("b"), Instant::now()));
            sleep(EVERY * 10).await;
            drop(sender);
        };
        tokio::join!(telling, playing);
        let expected = ["a", "a", "b", "b"].map(paused);
        assert_eq!(told.into_inner(), expected);
    }

    #[tokio::test]
    async fn an_end_that_nothing_can_follow_is_told_at_once() {
        for (ago, at_once) in [(GAP, true), (Duration::ZERO, false)] {
            let (sender, news) = watch::channel((paused("a"), Instant::now()));
            let told = RefCell::new(Vec::new());
            let telling = keep_telling(news, |now, _| {
                told.borrow_mut().push(now);
                std::future::ready(Ok(()))
            });
            let since = Instant::now().checked_sub(ago).unwrap();
            sender.send_replace((Now::Over, since));
            tokio::time::timeout(GAP / 4, telling).await.ok();
            assert_eq!(told.borrow().contains(&Now::Over), at_once);
        }
    }

    #[test]
    fn an_old_server_hears_that_nothing_plays_during_a_pause() {
        let now = Instant::now();
        assert!(report(paused("a"), now, false).song.is_some());
        assert_eq!(report(paused("a"), now, true), Playing::default());
    }

    #[test]
    fn a_report_too_long_for_the_server_names_fewer_songs() {
        let long = Song {
            name: "a".repeat(5_000),
            ..Song::default()
        };
        let playing = Playing {
            song: Some(long.clone()),
            next: vec![long; wire::MOST_NEXT],
            details: Some("kept".into()),
            ..Playing::default()
        };
        let sent = fitted(playing);
        assert!(serde_json::to_vec(&sent).unwrap().len() <= LONGEST);
        assert!(!sent.next.is_empty() && sent.details.is_some());
    }
}
