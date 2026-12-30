//! The friends of the listener's account: who they are, what they play, and inviting them to a Sonora
//! Session.

use anyhow::{Context as _, Result};
use music::answer::Bounded as _;
use reqwest::{Method, Url};
use serde::de::DeserializeOwned;
use wire::{Asked, Befriended, Echo, Friends, Invitation, Past, Person, Profile, Ranked, Stats};

use crate::{Member, signed};

impl Member {
    /// The address of the picture `face` names in what the account tells of a friend.
    pub fn face(&self, face: &str) -> String {
        format!("{}{face}", crate::faces(&self.server))
    }

    /// The address of the wide picture `banner` names in a profile.
    pub fn banner(&self, banner: &str) -> String {
        format!("{}/api/banners/{banner}", self.server)
    }

    /// The address of the page of the listener called `name`, which only shows for a public profile.
    pub fn page_of(&self, name: &str) -> String {
        format!("{}/{name}", self.server)
    }
}

/// What the page of a listener shows at a glance.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Glance {
    pub profile: Profile,
    /// What they played in the last seven days, with a bar a day.
    pub week: Stats,
    /// The artists they played most in the last month.
    pub artists: Vec<Ranked>,
    /// The latest songs they played, the newest first.
    pub recent: Vec<Past>,
}

/// Reads what the page of the listener called `name` shows at a glance. It fails for a private
/// profile. The rest of the page is left empty when only that cannot be read.
pub async fn glance(member: &Member, name: &str) -> Result<Glance> {
    let page = listener(name, None);
    let plays = listener(name, Some("plays"));
    let zone = jiff::tz::TimeZone::system();
    let sums = |range| {
        let zone = zone.iana_name().unwrap_or("UTC");
        [("by", name), ("range", range), ("zone", zone)]
    };
    let (week, month) = (sums("week"), sums("month"));
    let counted = [("counted", "true")];
    let (profile, week, artists, recent) = tokio::join!(
        read(member, &page, &[]),
        read(member, "/api/stats", &week),
        read(member, "/api/charts/artists", &month),
        read(member, &plays, &counted),
    );
    Ok(Glance {
        profile: profile?,
        week: or_nothing(week),
        artists: or_nothing(artists),
        recent: or_nothing(recent),
    })
}

fn or_nothing<T: Default>(read: Result<T>) -> T {
    read.unwrap_or_else(|error| {
        log::debug!("account: a part of a profile is missing: {error:#}");
        T::default()
    })
}

async fn read<T: DeserializeOwned>(
    member: &Member,
    path: &str,
    query: &[(&str, &str)],
) -> Result<T> {
    signed(member, Method::GET, path, |request| request.query(query))
        .await?
        .json_within()
        .await
        .with_context(|| format!("cannot read {path}"))
}

/// The listener's friends and what waits for an answer.
pub async fn friends(member: &Member) -> Result<Friends> {
    signed(member, Method::GET, "/api/friends", |request| request)
        .await?
        .json_within()
        .await
        .context("cannot read the friends")
}

/// What the friends with a public profile played lately, the newest first. An album that one of them
/// played in a row is one entry.
pub async fn feed(member: &Member) -> Result<Vec<Echo>> {
    read(member, "/api/feed", &[]).await
}

/// Public profiles whose name begins with `text`, a few at most. Whoever the listener asked already is
/// left out.
pub async fn suggest(member: &Member, text: &str) -> Result<Vec<Person>> {
    read(member, "/api/people", &[("q", text)]).await
}

/// Asks the listener called `name` to be a friend, or accepts what they asked.
pub async fn befriend(member: &Member, name: &str) -> Result<Asked> {
    let answer: Befriended = signed(member, Method::PUT, &path(name, None), |request| request)
        .await?
        .json_within()
        .await
        .context("cannot read what became of the request")?;
    Ok(answer.state)
}

/// Ends the friendship with `name`, turns down what they asked, or takes back what was asked of them.
pub async fn unfriend(member: &Member, name: &str) -> Result<()> {
    signed(member, Method::DELETE, &path(name, None), |request| request).await?;
    Ok(())
}

/// Invites the friend called `name` to the Sonora Session `code` names.
pub async fn invite(member: &Member, name: &str, code: &str) -> Result<()> {
    let invitation = Invitation {
        code: code.to_owned(),
    };
    signed(
        member,
        Method::POST,
        &path(name, Some("invite")),
        |request| request.json(&invitation),
    )
    .await?;
    Ok(())
}

/// Forgets the invitation the friend called `name` sent.
pub async fn dismiss(member: &Member, name: &str) -> Result<()> {
    signed(
        member,
        Method::DELETE,
        &path(name, Some("invite")),
        |request| request,
    )
    .await?;
    Ok(())
}

/// The name in what was typed or pasted to find someone: the name itself, one after an `@`, or the
/// address of their page, which older servers have below `/user`.
pub fn named(typed: &str) -> &str {
    let typed = typed.trim();
    let address = typed
        .split_once("://")
        .map_or(typed, |(_, address)| address);
    let name = address.split_once('/').map_or(typed, |(_, path)| {
        path.strip_prefix("user/").unwrap_or(path)
    });
    let name = name.split(['/', '?', '#']).next().unwrap_or_default();
    name.trim_start_matches('@')
}

/// The path of what concerns the friend called `name`, which is whatever was typed.
fn path(name: &str, rest: Option<&str>) -> String {
    below("friends", name, rest)
}

/// The path of what the page of the listener called `name` shows.
fn listener(name: &str, rest: Option<&str>) -> String {
    below("listeners", name, rest)
}

fn below(root: &str, name: &str, rest: Option<&str>) -> String {
    let mut url = Url::parse("http://account/api").expect("the address is a constant");
    if let Ok(mut parts) = url.path_segments_mut() {
        parts.push(root).push(name).extend(rest);
    }
    url.path().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn someone_is_found_by_name_or_by_their_page() {
        for typed in [
            " ada ",
            "@ada",
            "https://sono.rs/ada",
            "sono.rs/ada/plays?range=week",
            "http://localhost:8421/ada#top",
            "https://sono.rs/user/ada",
            "sono.rs/user/ada/songs?range=week",
        ] {
            assert_eq!(named(typed), "ada", "{typed}");
        }
        assert_eq!(named("  "), "");
        assert_eq!(named("https://sono.rs/"), "");
    }

    #[test]
    fn a_typed_name_stays_one_part_of_the_path() {
        assert_eq!(path("ada", None), "/api/friends/ada");
        assert_eq!(
            path("a/b?c", Some("invite")),
            "/api/friends/a%2Fb%3Fc/invite"
        );
        assert_eq!(listener("a/b", Some("plays")), "/api/listeners/a%2Fb/plays");
    }

    #[test]
    fn an_entry_of_the_feed_tells_the_friend_from_the_song() {
        let entry = r#"{"person": {"name": "ada", "face": null, "open": true, "status": ""}, "at": 5,
            "provider": "", "track": "", "name": "Alison", "artists": [], "album": "Souvlaki",
            "duration_ms": 1}"#;
        let entry: Echo = serde_json::from_str(entry).unwrap();
        assert_eq!(entry.person.name, "ada");
        assert_eq!((entry.past.at, &*entry.past.song.name), (5, "Alison"));
    }

    #[test]
    fn what_a_profile_lacks_is_empty() {
        let profile = r#"{"name": "ada", "open": true, "banner": "b1", "banner_y": 40, "plays": 7,
            "now": null, "later": 1}"#;
        let profile: Profile = serde_json::from_str(profile).unwrap();
        assert_eq!(
            (profile.person.name.as_str(), profile.banner_y),
            ("ada", 40)
        );
        assert!(profile.about.is_empty() && profile.plays == 7);
        let week = r#"{"total": {"plays": 3, "ms": 9, "songs": 2, "first": null},
            "bars": [{"from": 1, "plays": 3, "ms": 9}], "hours": []}"#;
        let week: Stats = serde_json::from_str(week).unwrap();
        assert_eq!((week.total.plays, week.bars[0].amount.ms), (3, 9));
    }
}
