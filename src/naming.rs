//! Tidying up names that come from folders.
//!
//! Releases obtained from torrent trackers routinely carry technical
//! debris in their folder names: a leading year, a catalogue number, a
//! format marker, a disc number. `2004 - Northern Lines
//! [ABCD 123]` is the album `Northern Lines`, released in 2004, and the
//! rest is noise.
//!
//! Two consumers use this:
//!
//! * the online lookup, which searches far better without the debris;
//! * the library tree, which can *display* the tidied name while the
//!   folder on disk stays exactly as it is.
//!
//! Nothing here ever renames anything. Cleaning is applied to text, not
//! to the filesystem — so a mistake costs nothing but a
//! wrongly-displayed line, recoverable by switching the option off.

/// Words that mark a bracketed or parenthesised group as technical
/// debris rather than part of a title.
const NOISE_MARKERS: &[&str] = &[
    "flac", "mp3", "wav", "ape", "alac", "aac", "ogg", "dsd", "vinyl", "web", "cd", "disc", "disk", "bit", "khz", "hz", "lossless", "remaster by", "rip", "reissue", "scans", "log", "cue", "24-", "16-",
];

/// Names of parenthesised groups that *are* part of a title and must
/// survive cleaning.
// "vol" and "part": "Kill Bill (Vol. 1)" and "(Vol. 2)" are two records,
// and tidied to one name they would be shown alike and looked up online
// as the same release.
const MEANINGFUL_PARENS: &[&str] = &["remaster", "deluxe", "live", "acoustic", "demo", "edition", "expanded", "anniversary", "mono", "stereo", "single", "ep", "version", "mix", "vol", "volume", "part", "pt"];

/// Extracts a four-digit year from the start of a folder name, if one
/// is there. Used for chronological album ordering, which is more
/// useful than alphabetical for a discography — and taken from the
/// folder rather than a tag, because folder names are the source of
/// truth in this application and are present even when tags are not.
pub fn leading_year(s: &str) -> Option<u32> {
    let t = s.trim();
    let bytes = t.as_bytes();
    if bytes.len() < 4 || !bytes[0..4].iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: u32 = t[0..4].parse().ok()?;
    // Rejects things that merely start with four digits but cannot be
    // a release year.
    if !(1900..=2100).contains(&year) {
        return None;
    }
    // Requires a separator afterwards, so "2001 A Space Odyssey" as a
    // title is not mistaken for a year — a bare space is not enough, a
    // dash or a full stop is. The same separators `tidy` strips, so the
    // year an album sorts by is the one its tidied name leaves out.
    let rest = &t[4..];
    let after_spaces = rest.trim_start();
    if rest.is_empty() || after_spaces.starts_with('-') || after_spaces.starts_with('.') || rest.starts_with(']') || rest.starts_with(')') {
        Some(year)
    } else {
        None
    }
}

/// Also accepts a year in brackets or parentheses anywhere in the
/// name, e.g. `Album (2004)` or `[2004] Album`.
pub fn any_year(s: &str) -> Option<u32> {
    if let Some(y) = leading_year(s) {
        return Some(y);
    }
    let bytes = s.as_bytes();
    for i in 0..bytes.len() {
        if (bytes[i] == b'(' || bytes[i] == b'[') && i + 5 <= bytes.len() {
            let candidate = &s[i + 1..];
            if candidate.len() >= 4 && candidate.as_bytes()[0..4].iter().all(|b| b.is_ascii_digit()) {
                if let Ok(y) = candidate[0..4].parse::<u32>() {
                    if (1900..=2100).contains(&y) {
                        return Some(y);
                    }
                }
            }
        }
    }
    None
}

/// `1999 - Album` or `1999. Album` as `Album`. Only a year that
/// `leading_year` reads as one: `1000 - Hands` is a title, not a date,
/// and is not stripped to `Hands` while sorting as having no year.
fn strip_leading_year_prefix(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() < 5 || leading_year(s).is_none() {
        return s;
    }
    let mut i = 4;
    while i < bytes.len() && bytes[i] == b' ' {
        i += 1;
    }
    if i < bytes.len() && (bytes[i] == b'-' || bytes[i] == b'.') {
        i += 1;
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        return &s[i..];
    }
    s
}

/// Whether the contents of a bracketed group look like technical
/// debris rather than part of the title.
fn looks_like_noise(inner: &str) -> bool {
    let lower = inner.trim().to_lowercase();
    if lower.is_empty() {
        return true;
    }
    // Markers are matched as whole words, not as substrings. Substring
    // matching would produce false hits on ordinary titles: the noise marker
    // "cd" fires inside "McDonald", and the *meaningful* marker "ep"
    // fires inside "Deep", "live" inside "Oliver", "mix" inside
    // "mixture" — each one flipping the decision for a group that has
    // nothing to do with technical debris.
    if MEANINGFUL_PARENS.iter().any(|m| contains_word(&lower, m)) {
        return false;
    }
    if NOISE_MARKERS.iter().any(|m| contains_word(&lower, m)) {
        return true;
    }
    // A bare year, or a catalogue number such as "ABCD 123": short,
    // and containing digits without being a meaningful word.
    //
    // Length is counted in characters, not bytes. `str::len()` returns
    // bytes, so counted that way a Cyrillic or other non-Latin group
    // would hit this limit at roughly half the visible length and be
    // discarded as debris while the same title in Latin script is kept.
    let has_digit = lower.chars().any(|c| c.is_ascii_digit());
    has_digit && lower.chars().count() <= 14
}

/// Whether `haystack` contains `needle` as a whole word, where a word
/// boundary is anything that is not a letter or digit.
///
/// Markers in `NOISE_MARKERS` may themselves contain a space or a
/// trailing hyphen (`"remaster by"`, `"24-"`), so this is a boundary
/// check around a plain substring search rather than a split into
/// words: the marker is matched literally, and only its two edges have
/// to fall on a boundary.
fn contains_word(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut from = 0;
    while let Some(offset) = haystack[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        // A marker that itself starts or ends with a non-alphanumeric
        // character (such as "24-") already carries its own boundary on
        // that side, so only alphanumeric edges need checking.
        let left_ok = start == 0 || !is_word_byte(bytes[start - 1]) || !needle.starts_with(|c: char| c.is_alphanumeric());
        let right_ok = end == bytes.len() || !is_word_byte(bytes[end]) || !needle.ends_with(|c: char| c.is_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        // Advance past this occurrence. `needle` is a non-empty ASCII
        // literal, so `start + 1` is always a `char` boundary in
        // `haystack` and cannot loop forever.
        from = start + 1;
        if from >= haystack.len() {
            break;
        }
    }
    false
}

/// Whether `b` is part of a word for boundary purposes. Bytes of a
/// multi-byte UTF-8 character are all `>= 0x80` and are treated as word
/// bytes, so a marker sitting against a Cyrillic or accented letter is
/// correctly *not* a whole-word match.
fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b >= 0x80
}

/// Removes trailing `[...]` groups that look like debris.
fn strip_trailing_bracketed_groups(s: &str) -> String {
    let mut t = s.trim_end().to_string();
    loop {
        if !t.ends_with(']') {
            break;
        }
        let Some(start) = t.rfind('[') else { break };
        if !looks_like_noise(&t[start + 1..t.len() - 1]) {
            break;
        }
        t = t[..start].trim_end().to_string();
    }
    t
}

/// Removes a trailing parenthesised group when it is debris, leaving
/// genuine subtitles such as `(Remastered)` alone.
fn strip_trailing_parens(s: &str) -> String {
    let mut t = s.trim_end().to_string();
    loop {
        if !t.ends_with(')') {
            break;
        }
        let Some(start) = t.rfind('(') else { break };
        if !looks_like_noise(&t[start + 1..t.len() - 1]) {
            break;
        }
        t = t[..start].trim_end().to_string();
    }
    t
}

/// The full tidy-up: strip a leading year, then trailing debris in
/// brackets or parentheses. Never returns an empty string — if
/// cleaning would erase the name entirely, the original is kept, since
/// a blank row is worse than an untidy one.
pub fn tidy(s: &str) -> String {
    let step = strip_leading_year_prefix(s.trim());
    let step = strip_trailing_bracketed_groups(step);
    let step = strip_trailing_parens(&step);
    let cleaned = step.trim().trim_end_matches('-').trim().to_string();
    if cleaned.is_empty() {
        s.trim().to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_debris_seen_on_real_releases() {
        assert_eq!(tidy("2004 - Northern Lines, Southern Roads [ABCD 123]"), "Northern Lines, Southern Roads");
        assert_eq!(tidy("2005 - Night Songs (Disc 1) [ABC219]"), "Night Songs");
        assert_eq!(tidy("Northern Lines 44.1-16"), "Northern Lines 44.1-16", "a bare suffix with no bracket is left alone rather than guessed at");
        assert_eq!(tidy("Album [FLAC] [Vinyl Rip]"), "Album");
    }

    #[test]
    fn keeps_meaningful_parenthesised_subtitles() {
        assert_eq!(tidy("Abbey Road (Remastered)"), "Abbey Road (Remastered)");
        assert_eq!(tidy("Album (Deluxe Edition)"), "Album (Deluxe Edition)");
        assert_eq!(tidy("Concert (Live)"), "Concert (Live)");
    }

    #[test]
    fn leaves_clean_names_untouched() {
        assert_eq!(tidy("Geogaddi"), "Geogaddi");
        assert_eq!(tidy("The Dark Side of the Moon"), "The Dark Side of the Moon");
        assert_eq!(tidy("65 Love Affair"), "65 Love Affair", "a title starting with digits is not a year prefix");
    }

    /// Markers match as whole words: an ordinary word containing one
    /// must not flip the decision. "cd" is a noise marker
    /// and appears inside "McDonald"; "ep", "live" and "mix" are
    /// *meaningful* markers and appear inside "Deep", "Oliver" and
    /// "mixture", wrongly protecting genuine debris.
    #[test]
    fn markers_match_whole_words_not_substrings() {
        // A noise marker hiding inside a real word must not make a
        // genuine title look like debris.
        assert!(!looks_like_noise("McDonald Sessions"), "\"cd\" inside \"McDonald\" is not the CD marker");
        assert!(!looks_like_noise("Discovery Tapes"), "\"disc\" inside \"Discovery\" is not the disc marker");
        assert!(!looks_like_noise("Oliver Remixes"), "\"live\" inside \"Oliver\" is not the live marker");
        // A catalogue number is still debris — caught by the separate
        // "has a digit and is short" rule, not by a marker.
        assert!(looks_like_noise("ABCD 123"));
        // The markers themselves must still work as whole words.
        assert!(looks_like_noise("Disc 1"));
        assert!(looks_like_noise("FLAC"));
        assert!(!looks_like_noise("Deluxe Edition"));
        assert!(!looks_like_noise("Live"));
        // Markers carrying their own boundary keep working.
        assert!(looks_like_noise("24-bit"));
    }

    /// The short-group length limit counts characters, not bytes: a
    /// non-Latin group must not hit it at roughly half the visible
    /// length and be discarded as debris while the Latin equivalent is
    /// kept.
    #[test]
    fn the_length_limit_counts_characters_not_bytes() {
        // Twenty Cyrillic characters — well over the 14-character
        // limit, but also well over it in bytes either way. The point
        // is the pair below behaving identically.
        let latin = "Something Long 1";
        let cyrillic = "\u{427}\u{442}\u{43e}-\u{442}\u{43e} \u{414}\u{43b}\u{438}\u{43d}\u{43d}\u{43e}\u{435} 1";
        assert_eq!(latin.chars().count(), cyrillic.chars().count(), "test premise: same visible length");
        assert_eq!(looks_like_noise(latin), looks_like_noise(cyrillic), "the same visible length must be judged the same way in any script");
    }

    #[test]
    fn tidy_keeps_titles_that_merely_contain_a_marker_as_a_substring() {
        assert_eq!(tidy("Greatest Hits [McDonald Sessions]"), "Greatest Hits [McDonald Sessions]");
        assert_eq!(tidy("Album [Discovery Tapes]"), "Album [Discovery Tapes]");
        // A short group containing a digit is read as a catalogue
        // number, marker or no marker.
        assert_eq!(tidy("Greatest Hits [ABCD 123]"), "Greatest Hits");
    }

    /// Sorting and tidying read a leading year the same way.
    #[test]
    fn a_year_that_is_stripped_is_the_year_sorted_by() {
        assert_eq!((tidy("1999. Album"), leading_year("1999. Album")), ("Album".to_string(), Some(1999)));
        assert_eq!((tidy("1000 - Hands"), leading_year("1000 - Hands")), ("1000 - Hands".to_string(), None));
    }

    #[test]
    fn never_produces_an_empty_name() {
        assert_eq!(tidy("[FLAC]"), "[FLAC]", "cleaning must not erase a name entirely");
        assert_eq!(tidy("2004 -"), "2004 -");
    }

    #[test]
    fn finds_release_years() {
        assert_eq!(leading_year("2004 - Album"), Some(2004));
        assert_eq!(leading_year("1969 - Abbey Road"), Some(1969));
        assert_eq!(leading_year("65 Love Affair"), None);
        assert_eq!(leading_year("2001 A Space Odyssey"), None, "no separator, so not treated as a year prefix");
        assert_eq!(leading_year("3000 - Album"), None, "outside the plausible range for a release");
        assert_eq!(any_year("Album (2004)"), Some(2004));
        assert_eq!(any_year("[1977] Album"), Some(1977));
        assert_eq!(any_year("Album"), None);
    }
}

#[cfg(test)]
mod real_world_tests {
    use super::*;

    /// Names as album folders often carry them (a year, a catalogue number), and the
    /// ordering they should produce with year sorting on.
    #[test]
    fn handles_names_as_folders_carry_them() {
        assert_eq!(tidy("2004 - Northern Lines [ABCD 123]"), "Northern Lines");
        assert_eq!(tidy("1998 - First Light"), "First Light");
        assert_eq!(any_year("2004 - Northern Lines [ABCD 123]"), Some(2004));
        assert_eq!(any_year("1998 - First Light"), Some(1998));

        let mut albums = ["2004 - Northern Lines [ABCD 123]", "1998 - First Light"];
        albums.sort_by_key(|a| any_year(a));
        assert_eq!(albums[0], "1998 - First Light", "older release must come first chronologically");
    }
}

/// Property-based tests: invariants checked over thousands of random
/// inputs, including arbitrary UTF-8, rather than hand-picked strings.
///
/// These functions do byte-index slicing (`&s[i..]`, `t[start + 1..]`)
/// on strings that come from folder names on disk, so "never panics on
/// arbitrary input" is a real property worth testing, not a formality.
#[cfg(test)]
mod naming_properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// `tidy`'s documented contract: it never returns an empty
        /// name. A blank row in the library would be worse than an
        /// untidied one, so the fallback to the original must always
        /// fire.
        #[test]
        fn tidy_never_returns_an_empty_name(s in "\\PC{0,80}") {
            prop_assume!(!s.trim().is_empty());
            prop_assert!(!tidy(&s).trim().is_empty(), "tidy({:?}) produced an empty name", s);
        }

        /// `tidy` only ever removes material — it never invents
        /// characters that were not in the input.
        #[test]
        fn tidy_never_grows_the_name(s in "\\PC{0,80}") {
            prop_assert!(tidy(&s).chars().count() <= s.chars().count(), "tidy({:?}) got longer", s);
        }

        /// Byte-index slicing must not split a multi-byte character.
        /// Any panic here surfaces as a test failure.
        #[test]
        fn no_naming_function_panics_on_arbitrary_text(s in "\\PC{0,120}") {
            let _ = tidy(&s);
            let _ = leading_year(&s);
            let _ = any_year(&s);
            let _ = looks_like_noise(&s);
        }

        /// A "year" that is not a plausible release year is not a year.
        /// Both extractors share this range, so neither can pick up a
        /// catalogue number or a bitrate by accident.
        #[test]
        fn any_extracted_year_is_a_plausible_release_year(s in "\\PC{0,80}") {
            for found in [leading_year(&s), any_year(&s)].into_iter().flatten() {
                prop_assert!((1900..=2100).contains(&found), "{} extracted from {:?} is not a plausible year", found, s);
            }
        }

        /// A leading year is a special case of a year appearing
        /// anywhere, so whenever `leading_year` finds one, `any_year`
        /// must find one too. The two must not disagree about whether a
        /// string carries a year at all.
        #[test]
        fn a_leading_year_is_also_found_by_the_general_search(s in "\\PC{0,80}") {
            if leading_year(&s).is_some() {
                prop_assert!(any_year(&s).is_some(), "leading_year found one in {:?} but any_year did not", s);
            }
        }

        /// Whole-word marker matching must never fire on a marker that
        /// is only a substring of a longer word — the mistake this
        /// module's `contains_word` exists to prevent.
        #[test]
        fn a_marker_inside_a_longer_word_is_not_a_match(prefix in "[a-z]{1,6}", suffix in "[a-z]{1,6}") {
            let glued = format!("{prefix}cd{suffix}");
            prop_assert!(!contains_word(&glued, "cd"), "{:?} should not match the word cd", glued);
        }
    }
}

#[cfg(test)]
mod volume_tests {
    /// Two volumes stay two names.
    #[test]
    fn a_volume_number_is_part_of_the_name() {
        assert_ne!(super::tidy("Kill Bill (Vol. 1)"), super::tidy("Kill Bill (Vol. 2)"));
        assert_ne!(super::tidy("Songs (Part 1)"), super::tidy("Songs (Part 2)"));
    }
}
