//! The universal links of sono.rs, which open a song on whatever service a friend has.

use anyhow::Result;
use music::features::{IsrcLookup, Profiles, PublicService, SongPages};
use music::link::{self, Linked};
use music::universal::{self, Lookup};
use music::{Features, MusicApi, MusicProvider, SongRef, Track};

use crate::matching::{self, Here};

/// How many sono.rs links are kept before the oldest asks start over.
pub const UNIVERSAL_KEPT: usize = 256;

/// What `linked` stands for where only music fits, such as a search hit or the queue: an account
/// that puts out music becomes its artist page, and anything else stays what it is.
pub async fn as_music(linked: Linked, features: &Features) -> Result<Linked> {
    let Linked::User(id) = linked else {
        return Ok(linked);
    };
    let artist = match features.get::<dyn Profiles>() {
        Some(profiles) => profiles.artist_page(&id).await?,
        None => None,
    };
    Ok(match artist {
        Some(artist) => Linked::Artist(artist.as_str().to_owned()),
        None => Linked::User(id),
    })
}

/// Finds `song` on `provider`, whose signed-in account `api` and `features` belong to, on the album
/// it is played from when the provider has that. sono.rs names one page of the song on a public
/// service, whichever album that page is on. The provider's own catalog is searched when the page is on
/// another album, when sono.rs does not know the song there or does not answer, and on a server of the
/// listener's own.
pub async fn song_on(
    song: &SongRef,
    provider: &dyn MusicProvider,
    api: &dyn MusicApi,
    features: &Features,
) -> Result<Option<Track>> {
    let named = match features.has::<PublicService>() {
        true => page_track(song, provider, api, features).await,
        false => None,
    };
    if let Some(track) = &named
        && matching::on_release(song, track)
    {
        return Ok(named);
    }
    let isrc = features.get::<dyn IsrcLookup>();
    let here = Here {
        api,
        isrc: isrc.as_deref(),
    };
    let found = matching::find_release(song, here).await;
    let Some(named) = named else {
        return Ok(found?.map(|hit| hit.track));
    };
    Ok(Some(match found {
        Ok(Some(hit)) if matching::on_release(song, &hit.track) => hit.track,
        Ok(_) => named,
        Err(error) => {
            log::debug!("links: cannot look for the album of a song: {error:#}");
            named
        }
    }))
}

/// The track on the page sono.rs names for `song` on `provider`, or `None` when there is no page or it
/// cannot be read.
async fn page_track(
    song: &SongRef,
    provider: &dyn MusicProvider,
    api: &dyn MusicApi,
    features: &Features,
) -> Option<Track> {
    let id = match listed(song, provider).await {
        Ok(id) => id?,
        Err(error) => {
            log::debug!("links: sono.rs cannot name a song: {error:#}");
            return None;
        }
    };
    let read = match features.get::<dyn SongPages>() {
        Some(pages) => pages.song_track(&id).await,
        None => api.track(&id).await,
    };
    read.inspect_err(|error| log::debug!("links: cannot read song {id}: {error:#}"))
        .ok()
}

/// The id of `song` on `provider`, read from the page sono.rs names. A page that names the song only
/// by its permalink is fetched for the id.
async fn listed(song: &SongRef, provider: &dyn MusicProvider) -> Result<Option<String>> {
    let Some(address) = universal::address_on(song, provider.kind()).await? else {
        return Ok(None);
    };
    let track = |linked| match linked {
        Linked::Track(id) => Some(id),
        _ => None,
    };
    match provider.link(&address) {
        Some(Linked::Short) => {
            let Some(followed) = link::follow(&address).await else {
                return Ok(None);
            };
            Ok(std::iter::once(followed.address.as_str())
                .chain(link::addresses(&followed.page))
                .find_map(|address| provider.link(address).and_then(track)))
        }
        linked => Ok(linked.and_then(track)),
    }
}

/// The universal link of a song whose ISRC is known and that has no `address` on a public
/// service, which needs no lookup. A song with an address is asked for, since its service may
/// list a hidden copy under an ISRC sono.rs cannot find.
pub fn instant(lookup: &Lookup, address: Option<&str>) -> Option<String> {
    match (lookup, address) {
        (
            Lookup::Song(SongRef {
                isrc: Some(isrc), ..
            }),
            None,
        ) => Some(universal::song_link(isrc)),
        _ => None,
    }
}

/// What a sono.rs lookup is remembered by: the provider link when there is one, else the name.
pub fn universal_key(lookup: &Lookup, address: Option<&str>) -> String {
    match address {
        Some(address) => address.to_owned(),
        None => format!("{lookup:?}"),
    }
}
