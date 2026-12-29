//! The key a Sonora account keeps a loved song under. The server has the same rules in its own `work.rs`, and the
//! two have to change together.

use unicode_normalization::UnicodeNormalization as _;

/// Markers in brackets or after a dash that do not identify a different version.
const GUESTS: [&str; 4] = ["feat", "ft.", "ft ", "with "];
const REISSUE: &str = "remaster";

/// Returns the key shared by all releases of a song, built from the main artist and the title. Live
/// versions, remixes and covers get different keys.
pub fn key(artist: &str, title: &str) -> String {
    format!("{}/{}", fold(artist), fold(&plain(title)))
}

/// Reduces a name to lower case letters and digits and removes diacritics from Latin letters, so `Björk`
/// and `bjork` match. A name without letters or digits, such as `???`, is returned unchanged.
fn fold(name: &str) -> String {
    let folded: String = name
        .nfc()
        .filter(|letter| letter.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    let folded = bare(&folded);
    match folded.is_empty() {
        true => name.trim().to_owned(),
        false => folded,
    }
}

/// Removes diacritics from Latin letters only. In other scripts they form different letters, such as `й`
/// and `ї`.
fn bare(text: &str) -> String {
    text.chars()
        .map(|letter| match letter {
            letter if letter.is_ascii() => letter,
            'ø' => 'o',
            'ł' => 'l',
            'đ' | 'ð' => 'd',
            'ı' => 'i',
            letter => letter
                .nfd()
                .next()
                .filter(char::is_ascii_alphabetic)
                .unwrap_or(letter),
        })
        .collect()
}

/// Removes featured artists and remaster notes from a title.
fn plain(title: &str) -> String {
    let lower = title.to_lowercase();
    let mut kept = String::new();
    let mut rest = lower.as_str();
    while let Some(open) = rest.find(['(', '[']) {
        let Some(close) = rest[open..].find([')', ']']).map(|at| open + at) else {
            break;
        };
        kept.push_str(&rest[..open]);
        if !beside_the_point(&rest[open + 1..close]) {
            kept.push_str(&rest[open..=close]);
        }
        rest = &rest[close + 1..];
    }
    kept.push_str(rest);

    if let Some((name, tail)) = kept.split_once(" - ")
        && beside_the_point(tail)
    {
        kept = name.to_owned();
    }
    for guest in [" feat. ", " ft. ", " featuring "] {
        if let Some(at) = kept.find(guest) {
            kept.truncate(at);
        }
    }
    kept
}

fn beside_the_point(note: &str) -> bool {
    let note = note.trim();
    note.contains(REISSUE) || GUESTS.iter().any(|guest| note.starts_with(guest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_latin_name_reads_without_its_marks_and_another_script_keeps_them() {
        for (name, folded) in [
            ("Björk", "bjork"),
            ("Bjo\u{308}rk", "bjork"),
            ("ROSALÍA", "rosalia"),
            ("Mø", "mo"),
            ("Їжак і Йога", "їжакійога"),
            ("и\u{306}ога", "йога"),
            ("???", "???"),
        ] {
            assert_eq!(fold(name), folded, "{name}");
        }
    }

    #[test]
    fn releases_of_one_work_share_a_key() {
        let work = key("Daft Punk", "Get Lucky");
        for title in [
            "Get Lucky (feat. Pharrell Williams)",
            "get lucky [ft. Nile Rodgers]",
            "Get Lucky feat. Pharrell Williams",
            "Get Lucky - 2023 Remaster",
            "Get Lucky (Remastered)",
        ] {
            assert_eq!(key("daft punk", title), work, "{title}");
        }
    }

    #[test]
    fn another_take_is_another_work() {
        let work = key("Daft Punk", "Get Lucky");
        for title in [
            "Get Lucky (Live)",
            "Get Lucky - Radio Edit",
            "Get Lucky (Remix)",
        ] {
            assert_ne!(key("Daft Punk", title), work, "{title}");
        }
        assert_ne!(key("Океан Ельзи", "Обійми"), key("Океан Ельзи", "Без бою"));
        assert_ne!(key("!!!", "???"), key("!!!", "..."));
    }
}
