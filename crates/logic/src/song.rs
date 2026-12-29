//! What a song's own page tells about the song.

use std::ops::Range;

use music::Track;

/// How many songs of its album the page lists around the open one at most.
const AROUND: usize = 9;

/// What kind of song `track` is: its genres, moods and tags. One named twice, whatever its case,
/// is there once.
pub fn kinds(track: &Track) -> Vec<&str> {
    let mut kinds: Vec<&str> = Vec::new();
    let named = track
        .genres
        .iter()
        .chain(&track.meta.moods)
        .chain(&track.meta.tags);
    for kind in named.map(|kind| kind.trim()) {
        let known = kinds
            .iter()
            .any(|held| held.to_lowercase() == kind.to_lowercase());
        if !kind.is_empty() && !known {
            kinds.push(kind);
        }
    }
    kinds
}

/// Who the album of `track` is credited to, where that is somebody the song itself does not name,
/// as on a compilation.
pub fn album_artist(track: &Track) -> Option<&str> {
    let own = match track.artist_refs.is_empty() {
        true => track.album_artist == track.artists,
        false => track
            .artist_refs
            .iter()
            .any(|artist| *artist.name == *track.album_artist),
    };
    (!track.album_artist.is_empty() && !own).then_some(&*track.album_artist)
}

/// Which of the `count` songs of an album its page lists around the one at `at`, which stands in
/// their middle unless it is near either end.
pub fn around(at: usize, count: usize) -> Range<usize> {
    if count <= AROUND {
        return 0..count;
    }
    let start = at.saturating_sub(AROUND / 2).min(count - AROUND);
    start..start + AROUND
}

/// Where `song` stands among the `tracks` of its album. A service can list one recording under several
/// ids, so a song missing under its own is found by its ISRC and then by its name.
pub fn place(song: &Track, tracks: &[Track]) -> Option<usize> {
    let name = song.name.trim().to_lowercase();
    let isrc = song.meta.isrc.as_deref();
    tracks
        .iter()
        .position(|track| song.id.is_some() && track.id == song.id)
        .or_else(|| {
            let same = |track: &Track| isrc.is_some() && track.meta.isrc.as_deref() == isrc;
            tracks.iter().position(same)
        })
        .or_else(|| {
            let same = |track: &Track| track.name.trim().to_lowercase() == name;
            tracks.iter().position(same)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use music::{ArtistRef, TrackMeta};

    #[test]
    fn a_kind_named_twice_is_there_once() {
        let track = Track {
            genres: vec!["House".into(), " ".into()],
            meta: TrackMeta {
                tags: vec!["house ".into(), "late night".into()],
                ..TrackMeta::default()
            }
            .into(),
            ..Track::default()
        };
        assert_eq!(kinds(&track), ["House", "late night"]);
    }

    #[test]
    fn a_song_is_found_on_its_album_under_another_id() {
        let track = |id: &str, name: &str, isrc: Option<&str>| Track {
            id: Some(id.into()),
            name: name.into(),
            meta: TrackMeta {
                isrc: isrc.map(Into::into),
                ..TrackMeta::default()
            }
            .into(),
            ..Track::default()
        };
        let album = [
            track("1", "Intro", None),
            track("2", "Riptide", Some("AULI01385760")),
            track("3", "Riptide", None),
        ];
        assert_eq!(place(&track("3", "Riptide", None), &album), Some(2));
        let isrc = Some("AULI01385760");
        assert_eq!(place(&track("9", "Riptide (Live)", isrc), &album), Some(1));
        assert_eq!(place(&track("9", "intro ", None), &album), Some(0));
        assert_eq!(place(&track("9", "Georgia", None), &album), None);
    }

    #[test]
    fn an_album_artist_counts_only_when_the_song_is_by_others() {
        let track = |album_artist: &str| Track {
            artists: "Ada, Bo".into(),
            artist_refs: ["Ada", "Bo"]
                .map(|name| ArtistRef {
                    name: name.into(),
                    ..ArtistRef::default()
                })
                .into(),
            album_artist: album_artist.into(),
            ..Track::default()
        };
        assert_eq!(album_artist(&track("Bo")), None);
        assert_eq!(album_artist(&track("")), None);
        assert_eq!(
            album_artist(&track("Various Artists")),
            Some("Various Artists")
        );
    }

    #[test]
    fn a_long_album_is_listed_around_the_open_song() {
        assert_eq!(around(3, AROUND), 0..AROUND);
        assert_eq!(around(10, 30), 6..15);
        // near either end the window stops at the album's edge and stays as long
        assert_eq!(around(1, 30), 0..AROUND);
        assert_eq!(around(29, 30), 30 - AROUND..30);
    }
}
