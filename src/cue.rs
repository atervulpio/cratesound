//! A minimal `.cue` sheet parser.
//!
//! Solves a specific, common problem: a needle-drop rip saved as one or
//! more continuous audio files (FLAC/WAV/APE) plus a `.cue` sidecar that
//! marks where each track actually starts. Without reading the sheet,
//! each file would show up as one long, undivided "track".
//!
//! A sheet can declare more than one `FILE` section — the usual shape
//! for a two-sided vinyl rip is exactly two, one per side, each with its
//! own tracks. Every section is expanded independently: a track's end
//! boundary is always the next track's start *within the same file*,
//! never reaching across into the next one.
//!
//! Deliberately dependency-free of GStreamer or GTK — this is pure
//! parsing, matching `library.rs`'s own separation of concerns.

use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct CueTrackEntry {
    pub number: u32,
    pub title: String,
    pub start: Duration,
}

/// One `FILE` section of a sheet, and the tracks declared inside it.
#[derive(Debug, Clone)]
pub struct CueFileSection {
    pub audio_file: PathBuf,
    pub tracks: Vec<CueTrackEntry>,
}

#[derive(Debug, Clone)]
pub struct CueSheet {
    /// In declaration order — for a two-sided rip, Side A's section
    /// ahead of Side B's, matching disc/track numbering.
    pub files: Vec<CueFileSection>,
}

/// Parses a `.cue` file. Returns `None` if it can't be read at all, or
/// declares no `FILE` section with at least one track in it.
pub fn parse(cue_path: &Path) -> Option<CueSheet> {
    let raw = std::fs::read(cue_path).ok()?;
    let text = crate::text_encoding::decode_text(&raw);
    let base_dir = cue_path.parent().unwrap_or_else(|| Path::new("."));

    let mut files: Vec<CueFileSection> = Vec::new();
    let mut current_file_name: Option<String> = None;
    let mut current_file_tracks: Vec<CueTrackEntry> = Vec::new();
    let mut current_track: Option<(u32, String)> = None; // (number, title)
    let mut current_index01: Option<Duration> = None;
    // INDEX 00, the pregap, kept apart from INDEX 01: it is only a
    // fallback start, and only inside the file it was written under.
    let mut current_pregap: Option<Duration> = None;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        let upper = line.to_ascii_uppercase();

        if let Some(rest) = strip_keyword(&upper, line, "FILE ") {
            // A track that has not reached its INDEX 01 yet belongs to
            // the next file, not this one. That is the "gaps appended to
            // the previous track" layout EAC writes by default for one
            // file per track: TRACK 02 and its INDEX 00 sit at the end of
            // 01.wav, then FILE "02.wav", then INDEX 01 00:00:00. Flushed
            // here, track 02 would become the two-second gap at the end of
            // 01.wav, its real INDEX 01 would be dropped, and every file
            // after it would be shifted by one track.
            if current_index01.is_some() {
                flush_track(&mut current_track, &mut current_index01, &mut current_pregap, &mut current_file_tracks);
            }
            current_pregap = None;
            flush_file(&mut current_file_name, &mut current_file_tracks, &mut files, base_dir);
            current_file_name = parse_file_name(rest);
        } else if let Some(rest) = strip_keyword(&upper, line, "TRACK ") {
            flush_track(&mut current_track, &mut current_index01, &mut current_pregap, &mut current_file_tracks);
            let number: u32 = rest.split_whitespace().next().and_then(|s| s.parse().ok()).unwrap_or(0);
            current_track = Some((number, format!("Track {number:02}")));
        } else if let Some(rest) = strip_keyword(&upper, line, "TITLE ") {
            // `TITLE ""` is no title: taken, it would leave a blank row in
            // the tree and "Artist — Album — " on the now-playing line.
            if let Some((_, title)) = current_track.as_mut() {
                if let Some(t) = parse_quoted(rest).filter(|t| !t.trim().is_empty()) {
                    *title = t;
                }
            }
        } else if let Some(rest) = strip_keyword(&upper, line, "INDEX ") {
            let mut parts = rest.split_whitespace();
            let index_number = parts.next();
            let timestamp = parts.next().and_then(parse_timestamp);
            // INDEX 01 is the track's real start. INDEX 00 marks the
            // pregap and is only used as a fallback for sheets that
            // omit INDEX 01 entirely — unusual, but taking it keeps the
            // track visible instead of silently dropping it.
            // As a number: `INDEX 1` is written by some tools, and read
            // as the text "01" it would be no index, every track would be
            // dropped, and the album would play as one long track.
            match index_number.and_then(|n| n.parse::<u32>().ok()) {
                Some(1) => current_index01 = timestamp,
                Some(0) => current_pregap = timestamp,
                _ => {}
            }
        }
    }
    flush_track(&mut current_track, &mut current_index01, &mut current_pregap, &mut current_file_tracks);
    flush_file(&mut current_file_name, &mut current_file_tracks, &mut files, base_dir);

    if files.is_empty() {
        return None;
    }
    // One image renamed after its sheet was written — the sheet says
    // `Artist - Album.wav`, the folder holds `CDImage.flac` beside
    // `CDImage.cue` — is the audio file named as the sheet is.
    if let ([only], Some(stem)) = (files.as_mut_slice(), cue_path.file_stem()) {
        if !only.audio_file.is_file() {
            let mut by_sheet = std::ffi::OsString::from(stem);
            by_sheet.push(".wav");
            let found = resolve_audio_file(&base_dir.join(by_sheet));
            if found.is_file() {
                only.audio_file = found;
            }
        }
    }
    for file in &mut files {
        file.tracks.sort_by_key(|t| t.number);
    }
    Some(CueSheet { files })
}

fn flush_track(current: &mut Option<(u32, String)>, current_index01: &mut Option<Duration>, current_pregap: &mut Option<Duration>, tracks: &mut Vec<CueTrackEntry>) {
    let start = current_index01.take().or(current_pregap.take());
    *current_pregap = None;
    if let (Some((number, title)), Some(start)) = (current.take(), start) {
        tracks.push(CueTrackEntry { number, title, start });
    }
}

/// `FILE "name.flac" WAVE`, or without quotes `FILE name.flac WAVE`. The
/// last word is the file's type and not part of its name; read through
/// `parse_quoted`, an unquoted name would keep it, name a file that is
/// not there, and the sheet would be ignored without a word.
fn parse_file_name(rest: &str) -> Option<String> {
    let rest = rest.trim();
    if rest.starts_with('"') {
        return parse_quoted(rest);
    }
    match rest.rsplit_once(char::is_whitespace) {
        Some((name, _file_type)) => Some(name.trim_end().to_string()),
        None if !rest.is_empty() => Some(rest.to_string()),
        None => None,
    }
}

fn flush_file(current_file_name: &mut Option<String>, current_file_tracks: &mut Vec<CueTrackEntry>, files: &mut Vec<CueFileSection>, base_dir: &Path) {
    if let Some(name) = current_file_name.take() {
        if !current_file_tracks.is_empty() {
            files.push(CueFileSection { audio_file: audio_file_named(base_dir, &name), tracks: std::mem::take(current_file_tracks) });
        }
    }
    current_file_tracks.clear();
}

/// The file a `FILE` line names, from the sheet's folder. A sheet
/// written on Windows separates folders with `\` (`CD1\side.flac`), and
/// may name the file where it was ripped (`C:\Rips\side.wav`); read as
/// one name, neither would be found and the album would be one long
/// track. The
/// name with `/` for `\`; else the file's own name beside the sheet.
fn audio_file_named(base_dir: &Path, name: &str) -> PathBuf {
    let name = name.replace('\\', "/");
    let as_written = resolve_audio_file(&base_dir.join(&name));
    if as_written.is_file() {
        return as_written;
    }
    match Path::new(&name).file_name() {
        Some(own) => {
            let beside = resolve_audio_file(&base_dir.join(own));
            if beside.is_file() {
                beside
            } else {
                as_written
            }
        }
        None => as_written,
    }
}

/// The file a sheet's `FILE` line means, as it is on disk.
///
/// A sheet is written once, when the disc is ripped, and names the file
/// as it was then — `Album.wav` — while what sits beside it now is
/// `Album.flac` or `Album.ape`, because the rip was compressed and the
/// sheet was not touched. And a sheet written on Windows may say
/// `Side A.FLAC` for `side a.flac`. Taken literally, both would name a
/// file that is not there, the sheet would be skipped, and the album
/// would show as one long track. So: the name as written; else the same name in another
/// case; else the same name with another audio extension. The name as
/// written is kept when none of those is there, so the sheet still says
/// what it asked for.
fn resolve_audio_file(named: &Path) -> PathBuf {
    if named.is_file() {
        return named.to_path_buf();
    }
    let (Some(dir), Some(wanted_name), Some(wanted_stem)) = (named.parent(), named.file_name(), named.file_stem()) else { return named.to_path_buf() };
    let same_ignoring_case = |a: &std::ffi::OsStr, b: &std::ffi::OsStr| a.as_encoded_bytes().eq_ignore_ascii_case(b.as_encoded_bytes());
    let Ok(entries) = std::fs::read_dir(dir) else { return named.to_path_buf() };
    let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path()).filter(|p| p.is_file()).collect();
    files.sort();
    if let Some(found) = files.iter().find(|p| p.file_name().is_some_and(|n| same_ignoring_case(n, wanted_name))) {
        return found.clone();
    }
    // In the order the library lists audio kinds, so the answer does
    // not depend on the order the directory happens to be read in.
    crate::library::AUDIO_EXTENSIONS
        .iter()
        .find_map(|ext| files.iter().find(|p| p.file_stem().is_some_and(|stem| same_ignoring_case(stem, wanted_stem)) && p.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))))
        .cloned()
        .unwrap_or_else(|| named.to_path_buf())
}

fn strip_keyword<'a>(upper_line: &str, original_line: &'a str, keyword: &str) -> Option<&'a str> {
    // `keyword` is a fixed ASCII literal, so its byte length matches the
    // matched prefix's length in `original_line` regardless of casing —
    // safe to slice by it directly.
    if upper_line.starts_with(keyword) {
        Some(original_line[keyword.len()..].trim())
    } else {
        None
    }
}

fn parse_quoted(s: &str) -> Option<String> {
    let s = s.trim();
    if let Some(rest) = s.strip_prefix('"') {
        rest.find('"').map(|end| rest[..end].to_string())
    } else if !s.is_empty() {
        Some(s.to_string())
    } else {
        None
    }
}

/// `mm:ss:ff`, where `ff` is CD frames — 75 per second under the Red
/// Book standard, not video frames.
fn parse_timestamp(s: &str) -> Option<Duration> {
    let mut parts = s.split(':');
    let mm: u64 = parts.next()?.parse().ok()?;
    let ss: u64 = parts.next()?.parse().ok()?;
    let ff: u64 = parts.next()?.parse().ok()?;
    // 75 frames make a second. A larger count is not a frame, and it
    // would also go round the ceiling below, which only weighs `mm:ss`.
    if ff >= 75 {
        return None;
    }
    // Checked: `mm` comes from an arbitrary `.cue` file on disk, and
    // `mm * 60` overflows `u64` for a large enough value — a panic in a
    // debug build, a silently wrapped nonsense offset in a release one.
    // A timestamp that cannot be represented is treated as unparseable,
    // the same as malformed text.
    let total_secs = mm.checked_mul(60)?.checked_add(ss)?;
    // A cue timestamp is an offset into an audio file, so a value
    // beyond any plausible recording is not a timestamp — it is
    // corruption, or a file that was never a cue sheet.
    //
    // Rejecting it matters beyond tidiness: an offset survives as a
    // `Duration` all the way to `ClockTime::from_nseconds(start
    // .as_nanos() as u64)` (`ui/controls.rs`, `ui/mod.rs`), where a
    // large enough value silently wraps and produces a meaningless
    // seek. `MAX_PLAUSIBLE_SECS` is deliberately far above any real
    // album side or DJ set rather than a tight bound.
    const MAX_PLAUSIBLE_SECS: u64 = 24 * 60 * 60;
    if total_secs > MAX_PLAUSIBLE_SECS {
        return None;
    }
    Some(Duration::from_secs_f64(total_secs as f64 + ff as f64 / 75.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn write_temp_cue(name: &str, contents: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cratesound_cue_test_{name}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sheet.cue");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(contents.as_bytes()).unwrap();
        path
    }

    #[test]
    fn parses_a_typical_single_file_sheet() {
        let cue = r#"
FILE "side a.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Intro"
    PERFORMER "Some Band"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Second Song"
    INDEX 00 02:58:50
    INDEX 01 03:00:00
"#;
        let path = write_temp_cue("typical", cue);
        std::fs::write(path.parent().unwrap().join("side a.flac"), b"").unwrap();
        let sheet = parse(&path).expect("should parse");
        assert_eq!(sheet.files.len(), 1);
        let tracks = &sheet.files[0].tracks;
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].title, "Intro");
        assert_eq!(tracks[0].start, Duration::from_secs(0));
        assert_eq!(tracks[1].title, "Second Song");
        assert_eq!(tracks[1].start, Duration::from_secs(180));
        assert!(sheet.files[0].audio_file.ends_with("side a.flac"));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// EAC's default sheet for one file per track, "gaps appended to
    /// the previous track": each track's INDEX 00 sits at the end of the
    /// file before it, and its INDEX 01 at the start of its own.
    #[test]
    fn gaps_appended_to_the_previous_track_keep_each_track_in_its_own_file() {
        let cue = r#"
FILE "01.wav" WAVE
  TRACK 01 AUDIO
    TITLE "One"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Two"
    INDEX 00 04:10:20
FILE "02.wav" WAVE
    INDEX 01 00:00:00
  TRACK 03 AUDIO
    TITLE "Three"
    INDEX 00 03:01:00
FILE "03.wav" WAVE
    INDEX 01 00:00:00
"#;
        let path = write_temp_cue("gaps_appended", cue);
        let sheet = parse(&path).expect("should parse");
        let shape: Vec<(String, Vec<(&str, Duration)>)> = sheet.files.iter().map(|f| (f.audio_file.file_name().unwrap().to_string_lossy().into_owned(), f.tracks.iter().map(|t| (t.title.as_str(), t.start)).collect())).collect();
        assert_eq!(
            shape,
            vec![
                ("01.wav".to_string(), vec![("One", Duration::ZERO)]),
                ("02.wav".to_string(), vec![("Two", Duration::ZERO)]),
                ("03.wav".to_string(), vec![("Three", Duration::ZERO)]),
            ]
        );
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// The pregap is still the fallback start of a track that never
    /// names its INDEX 01, inside its own file.
    #[test]
    fn a_track_with_only_a_pregap_starts_at_the_pregap() {
        let cue = "FILE \"a.flac\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  INDEX 00 01:00:00\n";
        let path = write_temp_cue("pregap_only", cue);
        let sheet = parse(&path).expect("should parse");
        assert_eq!(sheet.files[0].tracks.iter().map(|t| t.start).collect::<Vec<_>>(), vec![Duration::ZERO, Duration::from_secs(60)]);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    /// Without quotes, the file's type is the last word and not part of
    /// its name.
    #[test]
    fn an_unquoted_file_name_leaves_its_type_behind() {
        assert_eq!(parse_file_name("CDImage.wav WAVE").as_deref(), Some("CDImage.wav"));
        assert_eq!(parse_file_name("\"side a.flac\" WAVE").as_deref(), Some("side a.flac"));
        assert_eq!(parse_file_name("lonely.flac").as_deref(), Some("lonely.flac"));
        assert_eq!(parse_file_name("").as_deref(), None);
    }

    /// A frame count is 0 to 74. Anything larger would also slip round
    /// the 24-hour ceiling, which weighs only minutes and seconds.
    #[test]
    fn a_frame_count_past_74_is_not_a_timestamp() {
        assert!(parse_timestamp("00:00:74").is_some());
        assert!(parse_timestamp("00:00:75").is_none());
        assert!(parse_timestamp("00:00:99999999999999").is_none());
    }

    /// A sheet that names the rip before it was compressed, or in the
    /// case Windows wrote it in, finds the file that is really there.
    #[test]
    fn a_sheet_finds_its_file_under_another_extension_or_case() {
        let path = write_temp_cue("renamed", "FILE \"Album.wav\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\nFILE \"SIDE B.FLAC\" WAVE\n TRACK 02 AUDIO\n  INDEX 01 00:00:00\n");
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::write(dir.join("Album.flac"), b"").unwrap();
        std::fs::write(dir.join("Album.log"), b"").unwrap();
        std::fs::write(dir.join("side b.flac"), b"").unwrap();
        let sheet = parse(&path).expect("should parse");
        let files: Vec<PathBuf> = sheet.files.iter().map(|f| f.audio_file.clone()).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(files, vec![dir.join("Album.flac"), dir.join("side b.flac")]);
    }

    /// `INDEX 1` is index one; `TITLE ""` is no title.
    #[test]
    fn a_one_digit_index_and_an_empty_title_are_read_as_meant() {
        let path = write_temp_cue("one_digit", "FILE \"img.flac\" WAVE\n TRACK 01 AUDIO\n  TITLE \"\"\n  INDEX 1 00:00:00\n TRACK 02 AUDIO\n  TITLE \"Two\"\n  INDEX 1 03:00:00\n");
        let sheet = parse(&path).expect("should parse");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
        let tracks: Vec<(&str, u64)> = sheet.files[0].tracks.iter().map(|t| (t.title.as_str(), t.start.as_secs())).collect();
        assert_eq!(tracks, vec![("Track 01", 0), ("Two", 180)]);
    }

    /// A Windows sheet's `CD1\side.flac` and `C:\Rips\side.wav`, and an
    /// image renamed after its sheet was written, are found.
    #[test]
    fn a_windows_name_and_a_renamed_image_are_found() {
        let path = write_temp_cue("windows", "FILE \"CD1\\side.flac\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\nFILE \"C:\\Rips\\other.wav\" WAVE\n TRACK 02 AUDIO\n  INDEX 01 00:00:00\n");
        let dir = path.parent().unwrap().to_path_buf();
        std::fs::create_dir_all(dir.join("CD1")).unwrap();
        std::fs::write(dir.join("CD1/side.flac"), b"").unwrap();
        std::fs::write(dir.join("other.flac"), b"").unwrap();
        let sheet = parse(&path).expect("should parse");
        let files: Vec<PathBuf> = sheet.files.iter().map(|f| f.audio_file.clone()).collect();
        assert_eq!(files, vec![dir.join("CD1/side.flac"), dir.join("other.flac")]);

        let renamed = dir.join("CDImage.cue");
        std::fs::write(&renamed, "FILE \"Artist - Album.wav\" WAVE\n TRACK 01 AUDIO\n  INDEX 01 00:00:00\n").unwrap();
        std::fs::write(dir.join("CDImage.flac"), b"").unwrap();
        let sheet = parse(&renamed).expect("should parse");
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(sheet.files[0].audio_file, dir.join("CDImage.flac"));
    }

    /// The real shape of a two-sided vinyl rip: one `.cue`, two `FILE`
    /// sections, each with several tracks of its own.
    #[test]
    fn parses_two_sided_vinyl_rip_with_multiple_files() {
        let cue = r#"
PERFORMER "Example Artist"
TITLE "Example Album"
FILE "Side 1.flac" WAVE
  TRACK 01 AUDIO
    TITLE "Opening"
    INDEX 01 00:00:00
  TRACK 02 AUDIO
    TITLE "Second Track"
    INDEX 01 03:49:22
  TRACK 03 AUDIO
    TITLE "Third Track"
    INDEX 01 07:53:61
FILE "Side 2.flac" WAVE
  TRACK 04 AUDIO
    TITLE "Fourth Track"
    INDEX 01 00:00:00
  TRACK 05 AUDIO
    TITLE "Fifth Track"
    INDEX 01 02:35:25
"#;
        let path = write_temp_cue("twosided", cue);
        let dir = path.parent().unwrap();
        std::fs::write(dir.join("Side 1.flac"), b"").unwrap();
        std::fs::write(dir.join("Side 2.flac"), b"").unwrap();

        let sheet = parse(&path).expect("two-sided sheet should parse");
        assert_eq!(sheet.files.len(), 2, "should see both FILE sections");
        assert_eq!(sheet.files[0].tracks.len(), 3);
        assert_eq!(sheet.files[1].tracks.len(), 2);
        assert_eq!(sheet.files[0].tracks[0].title, "Opening");
        assert_eq!(sheet.files[1].tracks[0].title, "Fourth Track");
        // Side 2's first track starts at 0:00 within side 2's own file —
        // must not be confused with a continuation of side 1's timeline.
        assert_eq!(sheet.files[1].tracks[0].start, Duration::from_secs(0));
        assert!(sheet.files[0].audio_file.to_string_lossy().contains("Side 1"));
        assert!(sheet.files[1].audio_file.to_string_lossy().contains("Side 2"));

        std::fs::remove_dir_all(dir).ok();
    }

    /// `mm * 60` must not overflow `u64` on a timestamp from an
    /// arbitrary `.cue` file, and `Duration::from_secs_f64` panics on a
    /// value outside its representable range.
    #[test]
    fn an_absurd_cue_timestamp_is_rejected_rather_than_overflowing() {
        // Genuinely overflows `mm * 60`.
        assert_eq!(parse_timestamp("18446744073709551615:00:00"), None);
        // Does not overflow, but is an offset of ~190 billion years,
        // which wraps to garbage further down the pipeline.
        assert_eq!(parse_timestamp("99999999999999999:00:00"), None);
        // The longest genuinely plausible sheet still parses.
        assert!(parse_timestamp("1439:59:00").is_some(), "just under 24h must still be accepted");
        // Ordinary timestamps must be entirely unaffected.
        assert_eq!(parse_timestamp("00:00:00"), Some(Duration::from_secs(0)));
        assert_eq!(parse_timestamp("03:00:00"), Some(Duration::from_secs(180)));
        assert_eq!(parse_timestamp("02:58:50"), Some(Duration::from_secs_f64(178.0 + 50.0 / 75.0)));
    }

    /// A sheet written in Windows-1251, which is what a rip off a
    /// Russian-language tracker tends to be. The keywords are ASCII and
    /// always parsed either way; read as UTF-8, every track title would
    /// be lost, replaced by one replacement character per Cyrillic byte.
    #[test]
    fn a_windows_1251_sheet_keeps_its_titles() {
        let dir = std::env::temp_dir().join(format!("cratesound_cue_test_cp1251_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sheet.cue");

        // FILE "side a.flac" WAVE / TRACK 01 AUDIO / TITLE "Progulka" in Cyrillic ("A walk") / INDEX 01 00:00:00
        let mut bytes: Vec<u8> = b"FILE \"side a.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"".to_vec();
        bytes.extend_from_slice(&[0xCF, 0xF0, 0xEE, 0xE3, 0xF3, 0xEB, 0xEA, 0xE0]); // "Progulka", in Windows-1251
        bytes.extend_from_slice(b"\"\r\n    INDEX 01 00:00:00\r\n");
        assert!(std::str::from_utf8(&bytes).is_err(), "test premise: the sheet is not UTF-8");

        std::fs::write(&path, bytes).unwrap();
        std::fs::write(dir.join("side a.flac"), b"").unwrap();

        let sheet = parse(&path).expect("a Windows-1251 sheet should parse");
        assert_eq!(sheet.files[0].tracks[0].title, "\u{41f}\u{440}\u{43e}\u{433}\u{443}\u{43b}\u{43a}\u{430}", "the title must survive, not come back as replacement characters");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn parses_utf16_le_with_bom() {
        // Simulates the common case of a ripping tool saving UTF-16 LE
        // with a byte-order mark. A plain lossy-UTF8 decode of these
        // bytes would turn every ASCII character into noise (each one
        // followed by a 0x00 byte), destroying every keyword.
        let cue_text = "FILE \"side a.flac\" WAVE\r\n  TRACK 01 AUDIO\r\n    TITLE \"Intro\"\r\n    INDEX 01 00:00:00\r\n";
        let mut bytes: Vec<u8> = vec![0xFF, 0xFE];
        for unit in cue_text.encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        let dir = std::env::temp_dir().join(format!("cratesound_cue_test_utf16_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sheet.cue");
        std::fs::write(&path, bytes).unwrap();
        std::fs::write(dir.join("side a.flac"), b"").unwrap();

        let sheet = parse(&path).expect("UTF-16 LE sheet should still parse");
        assert_eq!(sheet.files.len(), 1);
        assert_eq!(sheet.files[0].tracks.len(), 1);
        assert_eq!(sheet.files[0].tracks[0].title, "Intro");
        std::fs::remove_dir_all(&dir).ok();
    }
}

/// Property-based tests: cue sheets are third-party files, often with
/// unusual encodings, so the parser must degrade rather than panic.
#[cfg(test)]
mod cue_properties {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn timestamp_parsing_never_panics(mm in "[0-9]{0,20}", ss in "[0-9]{0,20}", ff in "[0-9]{0,20}") {
            let _ = parse_timestamp(&format!("{mm}:{ss}:{ff}"));
        }

        #[test]
        fn arbitrary_timestamp_text_never_panics(s in "\\PC{0,40}") {
            let _ = parse_timestamp(&s);
        }

        /// Any timestamp that parses is a plausible offset into an
        /// audio file — the ceiling that stops an absurd value wrapping
        /// to garbage when it is later converted to nanoseconds.
        #[test]
        fn parsed_offsets_are_plausible(mm in 0u64..100_000, ss in 0u64..100, ff in 0u64..75) {
            if let Some(d) = parse_timestamp(&format!("{mm}:{ss}:{ff}")) {
                prop_assert!(d.as_secs() <= 24 * 60 * 60, "{:?} is longer than any real recording", d);
                prop_assert!(d.as_nanos() <= u64::MAX as u128, "{:?} does not survive conversion to nanoseconds", d);
            }
        }

        /// Parsing a whole sheet of arbitrary bytes never panics, and
        /// tracks always come out ordered by number. Written to a real
        /// file because `parse` also owns the encoding detection
        /// (UTF-8/UTF-16 with or without BOM), which is itself a source
        /// of slicing bugs worth covering.
        #[test]
        fn parsing_a_sheet_never_panics_and_stays_ordered(bytes in prop::collection::vec(any::<u8>(), 0..400)) {
            let dir = std::env::temp_dir().join(format!("cratesound_cue_prop_{}", std::process::id()));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("sheet.cue");
            std::fs::write(&path, bytes).unwrap();
            if let Some(sheet) = parse(&path) {
                for file in &sheet.files {
                    for pair in file.tracks.windows(2) {
                        prop_assert!(pair[0].number <= pair[1].number, "cue tracks came out unordered");
                    }
                }
            }
            std::fs::remove_file(&path).ok();
            // And the directory too. Every run of these tests is a new process
            // and so a new name, and each directory left behind would stay in
            // the temporary folder, empty, until a reboot. A test leaves no
            // litter in a place it does not own, whatever the litter costs.
            std::fs::remove_dir(&dir).ok();
        }
    }
}
