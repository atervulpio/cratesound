//! Lyrics read from a `.lrc` file sitting next to the track.
//!
//! No network is involved, and none will be: this follows the same
//! rule as cover art, where a file already on disk is the source. If
//! the release came with lyrics, they are shown; if not, nothing is
//! shown and nothing is fetched.
//!
//! LRC is a plain text format in which each line is optionally
//! prefixed with one or more timestamps:
//!
//! ```text
//! [ti:Song Title]
//! [00:12.34]First line
//! [00:15.00][01:02.50]A line that recurs
//! ```
//!
//! Both timed and untimed files are accepted — an untimed file is just
//! the words, which is still worth displaying. The Info panel shows the
//! words in time order; nothing follows along with playback.

use std::path::{Path, PathBuf};
use std::time::Duration;

/// One lyric line, with its timestamp when the file provides one.
#[derive(Debug, Clone, PartialEq)]
pub struct LyricLine {
    pub at: Option<Duration>,
    pub text: String,
}

/// Finds the `.lrc` belonging to `track`: the same name with the
/// extension replaced, matched case-insensitively so `Track.LRC` is
/// found too.
///
/// Compared as the bytes the names are, not as text: a track whose name
/// is not UTF-8 — a rip unpacked with a legacy code page — would find
/// no lyrics at all if the name had to be text before it was asked.
pub fn find_lrc(track: &Path) -> Option<PathBuf> {
    let stem = track.file_stem()?.as_encoded_bytes();
    let dir = track.parent()?;
    std::fs::read_dir(dir).ok()?.flatten().map(|entry| entry.path()).find(|path| {
        path.is_file() && path.extension().is_some_and(|e| e.eq_ignore_ascii_case("lrc")) && path.file_stem().is_some_and(|s| s.as_encoded_bytes().eq_ignore_ascii_case(stem))
    })
}

/// Parses a timestamp such as `[00:12.34]` or `[01:02:500]`, returning
/// the offset and the byte index just past the closing bracket.
fn parse_timestamp(s: &str) -> Option<(Duration, usize)> {
    if !s.starts_with('[') {
        return None;
    }
    let close = s.find(']')?;
    let inner = &s[1..close];
    let (mins, rest) = inner.split_once(':')?;
    let minutes: u64 = mins.trim().parse().ok()?;
    // Seconds may be separated from fractions by either '.' or ':'.
    let (secs, frac) = match rest.split_once('.') {
        Some((a, b)) => (a, Some(b)),
        None => match rest.split_once(':') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        },
    };
    let seconds: u64 = secs.trim().parse().ok()?;
    let millis = match frac {
        // A fraction of a second, to the millisecond: one digit is
        // tenths, two hundredths, three thousandths, and digits past the
        // third are finer than a lyric needs. Read whole, `.3456` would
        // be 3456 milliseconds, and the line would go three seconds late.
        Some(f) => {
            let f = f.trim();
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let thousandths = &f[..f.len().min(3)];
            let v: u64 = thousandths.parse().ok()?;
            v * 10u64.pow(3 - thousandths.len() as u32)
        }
        None => 0,
    };
    // Checked arithmetic throughout: `minutes`, `seconds` and `millis`
    // come from an arbitrary `.lrc` file on disk, and this runs on the
    // GTK main thread without a `panic_guard` around it. A timestamp
    // like `[99999999999999999:00.00]` overflows `u64` here, which
    // panics in a debug build and silently wraps to a nonsense value in
    // a release build. A timestamp that cannot be represented is not a
    // timestamp — treat it as unparseable, exactly like malformed text.
    let total_ms = minutes.checked_mul(60_000)?.checked_add(seconds.checked_mul(1000)?)?.checked_add(millis)?;
    Some((Duration::from_millis(total_ms), close + 1))
}

/// Parses LRC text into lines, sorted by timestamp where present.
/// Metadata tags such as `[ti:...]` are skipped: they name the song
/// rather than form part of it — except `[offset:±ms]`, which moves every
/// timestamp in the file, a positive value making the words come sooner.
///
/// A line without a time in a timed file stays after the timed line it
/// followed. Sorted as time zero, every such line — a blank-verse
/// refrain, a speaker's name — would jump to the top of the song.
pub fn parse(text: &str) -> Vec<LyricLine> {
    let mut offset_ms: i64 = 0;
    // Each line with the time it sorts by: its own, or the one before it.
    let mut out: Vec<(Duration, LyricLine)> = Vec::new();
    let mut last_time = Duration::ZERO;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let mut rest = line;
        let mut stamps: Vec<Duration> = Vec::new();
        // A line may carry several timestamps, meaning the same words
        // recur at each of them.
        while let Some((at, consumed)) = parse_timestamp(rest) {
            stamps.push(at);
            rest = rest[consumed..].trim_start();
        }
        if stamps.is_empty() {
            // Metadata tags look like `[xx:value]` but failed to parse
            // as a time: a short word of letters before the colon. A
            // line such as `[Verse 2: Anna]` is part of the song, not a
            // tag.
            let is_tag = line.strip_prefix('[').and_then(|l| l.split_once(':')).is_some_and(|(key, _)| (1..=8).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_alphabetic() || b == b'#'));
            if is_tag && line.ends_with(']') {
                if let Some(value) = line.strip_prefix("[offset:").and_then(|v| v.strip_suffix(']')) {
                    offset_ms = value.trim().parse().unwrap_or(0);
                }
                continue;
            }
            out.push((last_time, LyricLine { at: None, text: line.to_string() }));
        } else {
            last_time = stamps[0];
            let words = rest.trim().to_string();
            for at in stamps {
                out.push((at, LyricLine { at: Some(at), text: words.clone() }));
            }
        }
    }
    // Stable, so lines sorting at the same time keep the file's order.
    out.sort_by_key(|(sort_at, _)| *sort_at);
    out.into_iter()
        .map(|(_, mut line)| {
            line.at = line.at.map(|at| shift(at, offset_ms));
            line
        })
        .collect()
}

/// `at` moved earlier by `offset_ms` (later for a negative offset),
/// never before the start.
fn shift(at: Duration, offset_ms: i64) -> Duration {
    let ms = at.as_millis() as i128 - offset_ms as i128;
    Duration::from_millis(ms.clamp(0, u64::MAX as i128) as u64)
}

/// Loads and parses the lyrics for `track`, if a `.lrc` is present.
pub fn load_for(track: &Path) -> Option<Vec<LyricLine>> {
    let path = find_lrc(track)?;
    let text = crate::text_encoding::decode_text(&std::fs::read(path).ok()?);
    let lines = parse(&text);
    if lines.is_empty() {
        None
    } else {
        Some(lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fractions past three digits are thousandths and finer; a line in
    /// brackets with words before its colon is part of the song.
    #[test]
    fn a_long_fraction_and_a_bracketed_line_are_read_as_meant() {
        let lines = parse("[ar:Someone]\n[00:12.3456]Late?\n[Verse 2: Anna]\n[00:13.5]Next\n");
        let read: Vec<(Option<u128>, &str)> = lines.iter().map(|l| (l.at.map(|d| d.as_millis()), l.text.as_str())).collect();
        assert_eq!(read, vec![(Some(12_345), "Late?"), (None, "[Verse 2: Anna]"), (Some(13_500), "Next")]);
    }

    /// A Windows-1251 `.lrc` gives its lyrics. Read as UTF-8, it would
    /// fail on the first non-UTF-8 byte and the panel would show no
    /// lyrics, indistinguishable from the file not being there.
    #[test]
    fn a_windows_1251_file_is_read_rather_than_discarded() {
        // "[00:12.34]Privet" ("Hello", in Cyrillic) as Windows-1251 bytes.
        let mut raw: Vec<u8> = b"[00:12.34]".to_vec();
        raw.extend_from_slice(&[0xCF, 0xF0, 0xE8, 0xE2, 0xE5, 0xF2]);
        assert!(std::str::from_utf8(&raw).is_err(), "test premise: these bytes are not UTF-8");

        let decoded = crate::text_encoding::decode_text(&raw);
        assert_eq!(decoded, "[00:12.34]\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");

        let lines = parse(&decoded);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].text, "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
        assert_eq!(lines[0].at, Some(Duration::from_millis(12_340)));
    }

    /// UTF-8 is still read as UTF-8, with or without a byte-order mark
    /// — the fallback must never take over a file that was already
    /// fine.
    #[test]
    fn utf8_is_untouched_by_the_fallback() {
        assert_eq!(crate::text_encoding::decode_text("[00:01.00]\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".as_bytes()), "[00:01.00]\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice("\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}".as_bytes());
        assert_eq!(crate::text_encoding::decode_text(&with_bom), "\u{41f}\u{440}\u{438}\u{432}\u{435}\u{442}", "the mark itself is not part of the words");
        assert_eq!(crate::text_encoding::decode_text(b"plain ascii"), "plain ascii");
    }

    #[test]
    fn parses_a_timed_file() {
        let lines = parse("[ti:Some Song]\n[00:12.34]First line\n[00:15.00]Second line\n");
        assert_eq!(lines.len(), 2, "the metadata tag must not become a lyric line");
        assert_eq!(lines[0].text, "First line");
        assert_eq!(lines[0].at, Some(Duration::from_millis(12_340)));
        assert_eq!(lines[1].at, Some(Duration::from_millis(15_000)));
    }

    #[test]
    fn parses_an_untimed_file() {
        let lines = parse("Just the words\nAnd another line\n");
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].at, None);
        assert_eq!(lines[0].text, "Just the words");
    }

    #[test]
    fn handles_repeated_timestamps_on_one_line() {
        let lines = parse("[00:10.00][01:00.00]Chorus\n");
        assert_eq!(lines.len(), 2, "a line with two timestamps appears at both");
        assert_eq!(lines[0].at, Some(Duration::from_secs(10)));
        assert_eq!(lines[1].at, Some(Duration::from_secs(60)));
        assert_eq!(lines[1].text, "Chorus");
    }

    #[test]
    fn accepts_both_fraction_separators_and_widths() {
        assert_eq!(parse_timestamp("[00:12.34]x").unwrap().0, Duration::from_millis(12_340));
        assert_eq!(parse_timestamp("[00:12.5]x").unwrap().0, Duration::from_millis(12_500));
        assert_eq!(parse_timestamp("[00:12:500]x").unwrap().0, Duration::from_millis(12_500));
        assert_eq!(parse_timestamp("[01:00]x").unwrap().0, Duration::from_secs(60));
    }

    /// An untimed line between timed ones stays where the file put it.
    #[test]
    fn an_untimed_line_stays_after_the_line_it_followed() {
        let lines = parse("[00:20.00]Second\n[00:10.00]First\n(spoken)\n[00:30.00]Third\n");
        let texts: Vec<&str> = lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["First", "(spoken)", "Second", "Third"]);
    }

    /// `[offset:]` moves every time; a positive offset brings the words
    /// sooner, and none goes before the start.
    #[test]
    fn the_offset_tag_moves_every_timestamp() {
        let lines = parse("[offset:+500]\n[00:00.20]Early\n[00:10.00]Later\n");
        assert_eq!(lines.iter().map(|l| l.at).collect::<Vec<_>>(), vec![Some(Duration::ZERO), Some(Duration::from_millis(9_500))]);
        let lines = parse("[offset:-250]\n[00:10.00]Later\n");
        assert_eq!(lines[0].at, Some(Duration::from_millis(10_250)));
    }

    /// A track whose name is not UTF-8 finds its lyrics.
    #[test]
    fn a_track_whose_name_is_not_text_finds_its_lyrics() {
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!("cratesound_lrc_bytes_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join(std::ffi::OsStr::from_bytes(b"\xcf\xe5\xf1\xed\xff.flac"));
        let lrc = dir.join(std::ffi::OsStr::from_bytes(b"\xcf\xe5\xf1\xed\xff.lrc"));
        std::fs::write(&track, b"").unwrap();
        std::fs::write(&lrc, "[00:01.00]Hello\n").unwrap();
        let found = find_lrc(&track);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(found, Some(lrc));
    }

    /// `minutes * 60_000` must not overflow `u64` on a timestamp from an
    /// arbitrary `.lrc` file — that would be a panic in a debug build, a
    /// silently wrapped nonsense value in a release build. This runs on
    /// the GTK main thread with no `panic_guard` around it.
    #[test]
    fn an_absurd_timestamp_is_rejected_rather_than_overflowing() {
        assert_eq!(parse_timestamp("[99999999999999999:00.00]x"), None);
        assert_eq!(parse_timestamp("[18446744073709551615:00.00]x"), None);
        assert_eq!(parse_timestamp("[0:18446744073709551615.00]x"), None);
        // Ordinary timestamps must be entirely unaffected.
        assert_eq!(parse_timestamp("[00:12.34]x").unwrap().0, Duration::from_millis(12_340));
        assert_eq!(parse_timestamp("[99:59.99]x").unwrap().0, Duration::from_millis(99 * 60_000 + 59_990));
    }

    /// The whole parser must survive a hostile file without panicking.
    #[test]
    fn parsing_never_panics_on_malformed_input() {
        for text in ["[99999999999999999:00.00]Words", "[[[[", "]]]]", "[:]", "[--:--]x", "[00:]", "\u{0}[0:0]x"] {
            let _ = parse(text);
        }
    }

    #[test]
    fn finds_the_sidecar_file_case_insensitively() {
        let dir = std::env::temp_dir().join(format!("cratesound_lrc_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let track = dir.join("01 - Song.flac");
        std::fs::write(&track, b"").unwrap();
        assert_eq!(find_lrc(&track), None, "no lyrics file yet");

        let lrc = dir.join("01 - Song.LRC");
        std::fs::write(&lrc, "[00:01.00]Hello\n").unwrap();
        assert_eq!(find_lrc(&track), Some(lrc), "an upper-case extension must still be found");

        let loaded = load_for(&track).expect("lyrics should load");
        assert_eq!(loaded[0].text, "Hello");

        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Property-based tests: `.lrc` files are written by other software and
/// may be malformed or hostile, and this parser runs on the GTK main
/// thread with no panic guard around it. "Never panics" is therefore a
/// real requirement.
#[cfg(test)]
mod lyrics_properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn parsing_arbitrary_text_never_panics(text in "\\PC{0,200}") {
            let _ = parse(&text);
        }

        /// Specifically targets the timestamp arithmetic, using text
        /// shaped like a timestamp so the generator actually reaches
        /// the code path that could overflow.
        #[test]
        fn timestamp_like_input_never_panics(m in "[0-9]{0,20}", s in "[0-9]{0,20}", f in "[0-9]{0,20}") {
            let _ = parse_timestamp(&format!("[{m}:{s}.{f}]text"));
            let _ = parse_timestamp(&format!("[{m}:{s}]text"));
        }

        /// Any timestamp that does parse is representable — the
        /// property unchecked arithmetic would break.
        #[test]
        fn parsed_timestamps_are_representable(m in 0u64..100_000, s in 0u64..100_000) {
            if let Some((d, _)) = parse_timestamp(&format!("[{m}:{s}.00]x")) {
                prop_assert_eq!(d, Duration::from_millis(m * 60_000 + s * 1000));
            }
        }

        /// The timed lines come out in time order, wherever the
        /// untimed ones sit between them.
        #[test]
        fn parsed_lines_come_out_in_time_order(text in "\\PC{0,200}") {
            let times: Vec<Duration> = parse(&text).iter().filter_map(|l| l.at).collect();
            for pair in times.windows(2) {
                prop_assert!(pair[0] <= pair[1], "lyrics came out unordered: {:?} then {:?}", pair[0], pair[1]);
            }
        }
    }
}
