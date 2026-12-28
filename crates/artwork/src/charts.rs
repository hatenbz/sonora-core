//! Album covers of the artists in YouTube Music's chart, which anyone may read without an account.
//! YouTube picks the country by the address the request comes from.

use std::collections::HashSet;
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use serde_json::{Value, json};
use tokio::task::JoinSet;
use ytmusic::nav::Nav as _;
use ytmusic::{Client, YtMusic, parse};

const CHARTS: &str = "FEmusic_charts";
const ARTIST_PAGE: &str = "MUSIC_PAGE_TYPE_ARTIST";
const ALBUM_PAGE: &str = "MUSIC_PAGE_TYPE_ALBUM";
/// How many more artists are asked than covers are wanted, since some have no album.
const SPARE: usize = 3;

/// The cover of the first album or single on the page of each artist in the chart, in the order of
/// the chart and `count` at most. The songs of the chart are music videos with a frame of the video
/// for a cover, so they are of no use here. It takes a request per artist, so the caller keeps the
/// answer.
pub async fn charted_covers(count: usize) -> Result<Vec<String>> {
    let api = Arc::new(YtMusic::anonymous());
    let chart = browse(&api, CHARTS)
        .await
        .context("cannot read the chart")?;
    let artists = artists(&chart);
    ensure!(!artists.is_empty(), "the chart names no artists");

    let mut asked = JoinSet::new();
    for (place, artist) in artists.into_iter().take(count + SPARE).enumerate() {
        let api = api.clone();
        asked.spawn(async move { (place, browse(&api, &artist).await) });
    }
    let mut found = Vec::new();
    while let Some(answer) = asked.join_next().await {
        match answer.context("the read of an artist stopped")? {
            (place, Ok(page)) => found.extend(album_cover(&page).map(|cover| (place, cover))),
            (_, Err(error)) => log::warn!("artwork: cannot read a charted artist: {error:#}"),
        }
    }
    found.sort_unstable_by_key(|(place, _)| *place);
    let mut seen = HashSet::new();
    Ok(found
        .into_iter()
        .map(|(_, cover)| cover)
        .filter(|cover| seen.insert(cover.clone()))
        .take(count)
        .collect())
}

async fn browse(api: &YtMusic, id: &str) -> Result<Value> {
    api.execute("browse", Client::Music, json!({ "browseId": id }))
        .await
}

/// The artists the chart ranks, each once.
fn artists(chart: &Value) -> Vec<String> {
    let mut seen = HashSet::new();
    parse::find_renderers(chart, "musicResponsiveListItemRenderer")
        .into_iter()
        .filter_map(|row| opens(row, ARTIST_PAGE))
        .filter(|id| seen.insert(id.to_owned()))
        .map(str::to_owned)
        .collect()
}

/// The largest cover of the first release on an artist's page.
fn album_cover(page: &Value) -> Option<String> {
    parse::find_renderers(page, "musicTwoRowItemRenderer")
        .into_iter()
        .filter(|card| opens(card, ALBUM_PAGE).is_some())
        .find_map(|card| {
            let largest = parse::thumbnails(card)
                .into_iter()
                .max_by_key(|cover| cover.width)?;
            Some(largest.url)
        })
}

/// The id of the page `row` opens, when that is a page of the type `page`.
fn opens<'a>(row: &'a Value, page: &str) -> Option<&'a str> {
    let endpoint = row.at(&["navigationEndpoint", "browseEndpoint"])?;
    let kind = endpoint.str_at(&[
        "browseEndpointContextSupportedConfigs",
        "browseEndpointContextMusicConfig",
        "pageType",
    ])?;
    (kind == page).then(|| endpoint.str_at(&["browseId"]))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opening(id: &str, page: &str) -> Value {
        json!({ "browseEndpoint": {
            "browseId": id,
            "browseEndpointContextSupportedConfigs": {
                "browseEndpointContextMusicConfig": { "pageType": page }
            }
        }})
    }

    #[test]
    fn the_chart_names_artists_and_not_the_playlists_beside_them() {
        let row = |id: &str, page: &str| json!({ "musicResponsiveListItemRenderer": { "navigationEndpoint": opening(id, page) } });
        let chart = json!([
            row("UC1", ARTIST_PAGE),
            row("VL1", "MUSIC_PAGE_TYPE_PLAYLIST"),
            row("UC2", ARTIST_PAGE),
            row("UC1", ARTIST_PAGE),
        ]);
        assert_eq!(artists(&chart), ["UC1", "UC2"]);
    }

    #[test]
    fn the_cover_is_the_largest_of_the_first_album_and_never_a_video_frame() {
        let card = |id: &str, page: &str, urls: &[(&str, u32)]| {
            let thumbnails: Vec<Value> = urls
                .iter()
                .map(|(url, width)| json!({ "url": url, "width": width, "height": width }))
                .collect();
            json!({ "musicTwoRowItemRenderer": {
                "navigationEndpoint": opening(id, page),
                "thumbnailRenderer": { "thumbnail": { "thumbnails": thumbnails } }
            }})
        };
        let page = json!([
            card("VL1", "MUSIC_PAGE_TYPE_PLAYLIST", &[("frame", 400)]),
            card("MPREb1", ALBUM_PAGE, &[("small", 226), ("large", 544)]),
            card("MPREb2", ALBUM_PAGE, &[("other", 544)]),
        ]);
        assert_eq!(album_cover(&page).as_deref(), Some("large"));
    }
}
