//! Plain `.m3u`/`.m3u8` playlists — an ordered list of file paths, and
//! for a cue-sheet track its stretch of the file in M3U's `#EXTVLCOPT` lines.
//! A playlist never stores titles, artists, or albums, so
//! reading or writing one is entirely independent of whether the
//! referenced files have any tags at all.

use anyhow::{anyhow, Result};
use std::fs;
use std::path::{Path, PathBuf};

/// One line of a playlist: a file, and for a cue-sheet track the stretch
/// of it that is the track, in seconds from the file's start.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub path: PathBuf,
    pub start: Option<f64>,
    pub stop: Option<f64>,
}

impl Entry {
    pub fn file(path: PathBuf) -> Self {
        Entry { path, start: None, stop: None }
    }
}

/// The M3U extension's words for a stretch of a file, which this player writes and
/// reads so that a cue track keeps its stretch. Written as a path alone,
/// a saved Queue of an image's ten tracks would open as the whole image
/// ten times, each from 0:00.
const START: &str = "#EXTVLCOPT:start-time=";
const STOP: &str = "#EXTVLCOPT:stop-time=";

/// Loads a playlist. Extended-M3U `#EXTINF` lines are accepted and
/// ignored — embedded metadata is never trusted or displayed — only path
/// lines matter, and the `#EXTVLCOPT` start and stop of the line after
/// them. Relative paths resolve against the playlist file's own
/// directory, per the usual M3U convention; a `file://` line is the file
/// it names, and a relative line written on Windows (`Album\01.flac`)
/// has its `\` read as `/`.
///
/// Read through `decode_text`: a playlist written by a player on Windows is often
/// Windows-1251, which `read_to_string` refuses whole, and a UTF-8 BOM
/// would make the first line a path that is not there.
pub fn load(path: &Path) -> Result<Vec<Entry>> {
    let content = crate::text_encoding::decode_text(&fs::read(path)?);
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut out = Vec::new();
    let (mut start, mut stop) = (None, None);
    for line in content.lines() {
        let line = line.trim();
        if let Some(secs) = line.strip_prefix(START) {
            start = secs.trim().parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0);
            continue;
        }
        if let Some(secs) = line.strip_prefix(STOP) {
            stop = secs.trim().parse::<f64>().ok().filter(|s| s.is_finite() && *s >= 0.0);
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let resolved = if line.starts_with("file://") {
            match glib::filename_from_uri(line) {
                Ok((file, _)) => file,
                Err(_) => continue,
            }
        } else {
            let candidate = if line.contains('/') { PathBuf::from(line) } else { PathBuf::from(line.replace('\\', "/")) };
            if candidate.is_absolute() {
                candidate
            } else {
                base.join(candidate)
            }
        };
        out.push(Entry { path: resolved, start: start.take(), stop: stop.take() });
    }
    Ok(out)
}

/// Saves entries as an `.m3u8` playlist, UTF-8: a path a line, with a
/// cue track's stretch on the lines before it.
///
/// A track under the playlist's own folder is written relative to it,
/// so the two can be moved together; any other is written whole. A path
/// written relative through `..`, as far as `/` if need be, would name
/// nothing at all once the playlist moved anywhere else.
pub fn save(path: &Path, entries: &[Entry]) -> Result<()> {
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    let mut content = String::from("#EXTM3U\n");
    for entry in entries {
        // A path that is not valid UTF-8 cannot be written into a UTF-8
        // playlist as itself. `to_string_lossy` would put replacement
        // characters in its place, producing a line that looks like a
        // path and refers to nothing — the playlist would load back
        // silently short by one track, with no way to tell which. Such
        // a track is skipped, and said so on stderr.
        let written = entry.path.strip_prefix(base).unwrap_or(&entry.path);
        match written.to_str() {
            Some(text) => {
                if let Some(start) = entry.start {
                    content.push_str(&format!("{START}{start:.3}\n"));
                }
                if let Some(stop) = entry.stop {
                    content.push_str(&format!("{STOP}{stop:.3}\n"));
                }
                // A line that begins with `#` is a comment. A track
                // named `#1 Crush.flac` beside the playlist is written
                // as `./#1 Crush.flac`, or it would load back as nothing.
                if text.starts_with('#') {
                    content.push_str("./");
                }
                content.push_str(text);
                content.push('\n');
            }
            None => eprintln!("cratesound: leaving {} out of the playlist — its name is not valid UTF-8", written.display()),
        }
    }
    crate::whole_file::replace(path, content.as_bytes()).map_err(|e| anyhow!("failed to write playlist: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: Vec<PathBuf>) -> Vec<Entry> {
        paths.into_iter().map(Entry::file).collect()
    }

    fn paths(entries: Vec<Entry>) -> Vec<PathBuf> {
        entries.into_iter().map(|e| e.path).collect()
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cratesound_playlist_{label}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A playlist saved over another is replaced whole, never written into: a write in place keeps the file's inode
    /// and passes through a truncated file, which a crash would leave; a rename gives a new one. Nothing is left
    /// beside it.
    #[test]
    fn saving_over_a_playlist_replaces_it_whole() {
        use std::os::unix::fs::MetadataExt;
        let dir = temp_dir("replaced");
        let playlist = dir.join("queue.m3u8");
        save(&playlist, &files(vec![dir.join("a.flac")])).unwrap();
        let before = std::fs::metadata(&playlist).unwrap().ino();
        save(&playlist, &files(vec![dir.join("b.flac"), dir.join("c.flac")])).unwrap();
        assert_ne!(before, std::fs::metadata(&playlist).unwrap().ino(), "the playlist was written into, not replaced");
        assert_eq!(paths(load(&playlist).unwrap()), vec![dir.join("b.flac"), dir.join("c.flac")]);
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, vec![std::ffi::OsString::from("queue.m3u8")], "a scratch file left beside it");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A name that begins with `#` survives the round trip.
    #[test]
    fn a_track_named_with_a_hash_loads_back() {
        let dir = temp_dir("hash");
        let playlist = dir.join("queue.m3u8");
        let tracks = vec![dir.join("#1 Crush.flac")];
        save(&playlist, &files(tracks.clone())).unwrap();
        assert_eq!(paths(load(&playlist).unwrap()), tracks);
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A Windows-1251 playlist and a UTF-8 one with a BOM both load.
    #[test]
    fn a_legacy_or_bom_playlist_loads() {
        let dir = temp_dir("encodings");
        let cp1251 = dir.join("old.m3u");
        // "/Kino.flac", the name in Cyrillic, in Windows-1251.
        std::fs::write(&cp1251, [b"#EXTM3U\n/".as_slice(), &[0xCA, 0xE8, 0xED, 0xEE], b".flac\n"].concat()).unwrap();
        assert_eq!(paths(load(&cp1251).unwrap()), vec![PathBuf::from("/\u{41a}\u{438}\u{43d}\u{43e}.flac")]);
        let bom = dir.join("bom.m3u8");
        std::fs::write(&bom, [&[0xEF, 0xBB, 0xBF][..], b"/a.flac\n"].concat()).unwrap();
        assert_eq!(paths(load(&bom).unwrap()), vec![PathBuf::from("/a.flac")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_saved_playlist_loads_back_as_the_same_tracks() {
        let dir = temp_dir("roundtrip");
        let playlist = dir.join("queue.m3u8");
        let tracks = vec![dir.join("Artist/Album/01 - One.flac"), dir.join("Artist/Album/02 - Two.flac")];

        save(&playlist, &files(tracks.clone())).expect("save should succeed");
        assert_eq!(paths(load(&playlist).expect("load should succeed")), tracks);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// Paths are written relative to the playlist's own folder, which
    /// is what keeps the playlist working when the whole tree is moved
    /// or copied somewhere else.
    #[test]
    fn paths_are_written_relative_and_resolve_against_the_playlist() {
        let dir = temp_dir("relative");
        let playlist = dir.join("queue.m3u8");
        save(&playlist, &[Entry::file(dir.join("Album/01 - One.flac"))]).unwrap();

        let text = std::fs::read_to_string(&playlist).unwrap();
        assert!(text.contains("Album/01 - One.flac"), "expected a relative path, got: {text}");
        assert!(!text.contains(dir.to_str().unwrap()), "the absolute prefix should not be in the file: {text}");

        // Moved wholesale to a new home, the playlist still points at
        // its tracks.
        let moved = temp_dir("relative_moved");
        let moved_playlist = moved.join("queue.m3u8");
        std::fs::copy(&playlist, &moved_playlist).unwrap();
        assert_eq!(paths(load(&moved_playlist).unwrap()), vec![moved.join("Album/01 - One.flac")]);

        std::fs::remove_dir_all(&dir).ok();
        std::fs::remove_dir_all(&moved).ok();
    }

    /// Extended-M3U metadata lines are accepted and ignored: only the
    /// paths matter, and embedded titles are never trusted.
    #[test]
    fn extinf_lines_and_comments_are_skipped() {
        let dir = temp_dir("extinf");
        let playlist = dir.join("list.m3u");
        std::fs::write(&playlist, "#EXTM3U\n#EXTINF:214,Some Artist - Some Title\nAlbum/01.flac\n\n# a comment\n/elsewhere/02.flac\n").unwrap();

        assert_eq!(paths(load(&playlist).unwrap()), vec![dir.join("Album/01.flac"), PathBuf::from("/elsewhere/02.flac")], "relative lines resolve against the playlist, absolute ones are left alone");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A name that is not valid UTF-8 is left out with a note, rather
    /// than written as replacement characters — a line that looks like
    /// a path and refers to nothing.
    #[test]
    fn a_non_utf8_name_is_left_out_rather_than_mangled() {
        use std::os::unix::ffi::OsStrExt;
        let dir = temp_dir("non_utf8");
        let playlist = dir.join("list.m3u8");
        let broken = dir.join(std::ffi::OsStr::from_bytes(b"bad\xff name.flac"));
        assert!(broken.to_str().is_none(), "test premise: this name is not valid UTF-8");

        save(&playlist, &files(vec![dir.join("fine.flac"), broken])).unwrap();
        assert_eq!(paths(load(&playlist).unwrap()), vec![dir.join("fine.flac")], "the readable track is still there, the unwritable one is simply absent");

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A cue track keeps its stretch of the file through a save and a
    /// load, in the words other players read too; a track elsewhere on the disk is
    /// written whole; a `file://` line and a Windows line are files.
    #[test]
    fn a_cue_track_keeps_its_stretch_and_a_distant_track_its_whole_path() {
        let dir = temp_dir("stretch");
        let playlist = dir.join("queue.m3u8");
        let entries = vec![
            Entry { path: dir.join("Album/image.flac"), start: Some(0.0), stop: Some(229.293) },
            Entry { path: dir.join("Album/image.flac"), start: Some(229.293), stop: None },
            Entry::file(PathBuf::from("/elsewhere/Band/03.flac")),
        ];
        save(&playlist, &entries).unwrap();
        let text = std::fs::read_to_string(&playlist).unwrap();
        assert!(text.contains("#EXTVLCOPT:start-time=229.293\nAlbum/image.flac"), "{text}");
        assert!(text.contains("\n/elsewhere/Band/03.flac"), "not ../../.. to the root: {text}");
        assert_eq!(load(&playlist).unwrap(), entries);

        std::fs::write(&playlist, "file:///music/A%20B/01.flac\nAlbum\\02.flac\n").unwrap();
        assert_eq!(paths(load(&playlist).unwrap()), vec![PathBuf::from("/music/A B/01.flac"), dir.join("Album/02.flac")]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_playlist_that_is_not_there_is_an_error_not_a_panic() {
        assert!(load(&PathBuf::from("/nonexistent/cratesound/list.m3u8")).is_err());
    }
}
