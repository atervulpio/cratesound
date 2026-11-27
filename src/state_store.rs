//! Saves and restores a small session file, so the application reopens
//! where it was left: which folders are in the library, what was
//! queued, which track was playing and at what position, volume,
//! shuffle/repeat, and a few UI preferences.
//!
//! Stored at `$XDG_CONFIG_HOME/cratesound/state.json`, falling back to
//! `~/.config/cratesound/state.json`. This is session state, not
//! library data — deleting it never affects the music collection
//! itself, consistent with the filesystem being the actual library.

use crate::player::RepeatMode;
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// One saved queue entry. Carries its own display label and trim range
/// rather than just a bare path, so a cue-sheet track restores
/// correctly — several entries can share one physical `path`,
/// distinguished only by their trim range, which a bare path alone
/// couldn't represent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedQueueItem {
    #[serde(with = "crate::serde_path")]
    pub path: PathBuf,
    pub display: String,
    #[serde(default)]
    pub trim_start_secs: Option<f64>,
    #[serde(default)]
    pub trim_end_secs: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedState {
    #[serde(with = "crate::serde_path::list")]
    pub roots: Vec<PathBuf>,
    /// The queue in its base, unshuffled order.
    pub queue: Vec<PersistedQueueItem>,
    /// The order of play, as indices into `queue`. Under shuffle the
    /// Queue panel shows this order, so it is kept: shuffled again at
    /// each launch, the list one had seen would come back in another
    /// order.
    #[serde(default)]
    pub play_order: Option<Vec<usize>>,
    pub current_index: Option<usize>,
    /// The track playing from the library tree, when no Queue entry was:
    /// its album is found again in the library at the next launch, and
    /// `position_secs` is its position. Without it, the launch after an
    /// album heard from the tree would open on the Queue's first entry
    /// instead, as it does for a file saved by an older version, which
    /// does not have it.
    #[serde(default)]
    pub playing_from_the_tree: Option<PersistedQueueItem>,
    pub position_secs: f64,
    #[serde(default = "default_volume")]
    pub volume: f64,
    #[serde(default)]
    pub shuffle: bool,
    #[serde(default)]
    pub repeat: RepeatMode,
    #[serde(default)]
    pub skip_delete_confirmation: bool,
    #[serde(default)]
    pub language: crate::i18n::Language,
    /// Tracks and cue entries hidden via "Remove from Library" — never
    /// touches anything on disk, purely a filter re-applied on every
    /// scan. Persisted so a hidden track stays hidden across restarts
    /// rather than reappearing the moment the library is rescanned.
    #[serde(default)]
    pub excluded: Vec<crate::library::TrackKey>,
    /// Whether the Queue panel was visible when the session was saved.
    /// Defaults to hidden: on a first run the queue is necessarily
    /// empty, and an empty panel taking up a third of the window
    /// teaches nothing about what it's for.
    #[serde(default)]
    pub queue_visible: bool,
    /// Whether closing the window should hide to the system tray
    /// instead of quitting. Defaults to off — quitting is what a close
    /// button is normally expected to do, and tray support varies
    /// between desktops.
    #[serde(default)]
    pub close_to_tray: bool,
    /// Apply ReplayGain tags to the playback volume. On by default: a
    /// file without the tags plays unchanged, so this can only help.
    #[serde(default = "default_true")]
    pub replaygain: bool,
    /// Order albums by the release year in their folder names rather
    /// than alphabetically. Folder names only: the library never reads a
    /// tag.
    #[serde(default)]
    pub sort_albums_by_year: bool,
    /// Show tidied names in the library — a leading year, catalogue
    /// numbers and format markers hidden from view. Never alters
    /// anything on disk.
    #[serde(default)]
    pub tidy_display_names: bool,
}

fn default_true() -> bool {
    true
}

fn default_volume() -> f64 {
    1.0
}

fn state_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("cratesound").join("state.json"))
}

/// Reads the saved session, or `None` if there is none or it is
/// unreadable — a first launch and a corrupt file are handled the same
/// way, by starting fresh.
pub fn load() -> Option<PersistedState> {
    state_path().and_then(|path| load_from(&path))
}

/// Writes the session to disk, creating the config directory if needed.
pub fn save(state: &PersistedState) -> Result<()> {
    let path = state_path().ok_or_else(|| anyhow!("no config directory available"))?;
    save_to(&path, state)
}

// `load_from`/`save_to` exist so the tests can point at a temporary
// directory by passing a path, rather than by mutating
// `XDG_CONFIG_HOME` in the process environment. `std::env::set_var` is
// a data race when any other thread is running — which, in a test
// binary, is every other test — and is `unsafe` from edition 2024
// onwards. Two tests setting and removing the same variable
// concurrently would pass by luck of scheduling, not correctness.

/// A file that is there and cannot be read as a session is moved aside
/// to `state.json.bad` before anything else happens. Treated as no file,
/// it would be replaced by the first autosave twenty seconds later, and
/// the library folders, exclusions and Queue it held — whatever had made
/// it unreadable, a hand edit or a bad disk block — would be gone for
/// good.
///
/// A file that is there and cannot be opened at all — its permissions
/// changed, a disk error — is moved aside the same way. Only a file that
/// is not there is no session: read as one, such a file would be
/// replaced by the first autosave too.
fn load_from(path: &std::path::Path) -> Option<PersistedState> {
    let raw = match std::fs::read(path) {
        Ok(raw) => Some(raw),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => {
            eprintln!("cratesound: the saved session is there but could not be opened ({e})");
            None
        }
    };
    let parsed = raw.as_deref().and_then(|raw| std::str::from_utf8(raw).ok()).and_then(|text| serde_json::from_str(text).ok());
    if parsed.is_none() {
        let mut aside = path.as_os_str().to_os_string();
        aside.push(".bad");
        match std::fs::rename(path, &aside) {
            Ok(()) => eprintln!("cratesound: the saved session could not be read; it is kept as {}", std::path::Path::new(&aside).display()),
            Err(e) => eprintln!("cratesound: the saved session could not be read, nor moved aside ({e})"),
        }
    }
    parsed
}

/// The session replaced whole (`whole_file`): a session file half written is read as no session, and the library
/// folders, the exclusions and the Queue would be gone; the autosave runs to survive a crash, never to cause that.
fn save_to(path: &std::path::Path, state: &PersistedState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::whole_file::replace(path, serde_json::to_string_pretty(state)?.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_then_load_roundtrips() {
        // Writes into a temporary directory of its own. No process
        // environment is touched, so this is safe to run in parallel
        // with every other test.
        let tmp = unique_temp_dir("roundtrip");
        let path = tmp.join("cratesound").join("state.json");

        let original = PersistedState {
            roots: vec![PathBuf::from("/music/one"), PathBuf::from("/music/two")],
            queue: vec![
                PersistedQueueItem { path: PathBuf::from("/music/one/Artist/Album/01 - Track.flac"), display: "Artist — Album — Track".to_string(), trim_start_secs: None, trim_end_secs: None },
                PersistedQueueItem {
                    path: PathBuf::from("/music/one/Artist/Vinyl Side/side.flac"),
                    display: "Artist — Vinyl Side — Second Song".to_string(),
                    trim_start_secs: Some(180.0),
                    trim_end_secs: Some(360.0),
                },
            ],
            current_index: Some(1),
            play_order: Some(vec![1, 0]),
            playing_from_the_tree: Some(PersistedQueueItem { path: PathBuf::from("/music/one/Artist/Album/02 - Other.flac"), display: "Artist — Album — Other".to_string(), trim_start_secs: None, trim_end_secs: None }),
            position_secs: 42.5,
            volume: 0.75,
            shuffle: true,
            repeat: RepeatMode::Album,
            skip_delete_confirmation: true,
            language: crate::i18n::Language::Spanish,
            excluded: vec![crate::library::TrackKey::File(PathBuf::from("/music/Artist/Album/skip.flac")), crate::library::TrackKey::Cue(PathBuf::from("/music/Artist/Vinyl/side.flac"), 13_000)],
            queue_visible: true,
            close_to_tray: true,
            replaygain: false,
            sort_albums_by_year: true,
            tidy_display_names: true,
        };
        save_to(&path, &original).expect("save should succeed");
        let loaded = load_from(&path).expect("load should find what was just saved");

        assert_eq!(loaded.roots, original.roots);
        assert_eq!(loaded.queue, original.queue);
        assert_eq!(loaded.current_index, original.current_index);
        assert_eq!(loaded.play_order, original.play_order);
        assert_eq!(loaded.playing_from_the_tree, original.playing_from_the_tree);
        assert!((loaded.position_secs - original.position_secs).abs() < 1e-9);
        assert!((loaded.volume - original.volume).abs() < 1e-9);
        assert_eq!(loaded.shuffle, original.shuffle);
        assert_eq!(loaded.repeat, original.repeat);
        assert_eq!(loaded.skip_delete_confirmation, original.skip_delete_confirmation);
        assert_eq!(loaded.language, original.language);
        assert_eq!(loaded.excluded, original.excluded);
        assert_eq!(loaded.queue_visible, original.queue_visible);
        assert_eq!(loaded.close_to_tray, original.close_to_tray);
        assert_eq!(loaded.replaygain, original.replaygain);
        assert_eq!(loaded.sort_albums_by_year, original.sort_albums_by_year);
        assert_eq!(loaded.tidy_display_names, original.tidy_display_names);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A session file written by an older version, which knows only
    /// plain strings for paths, has to keep loading — the second form is
    /// only for names a plain string cannot hold.
    #[test]
    fn a_session_file_written_the_old_way_still_loads() {
        let tmp = unique_temp_dir("old_format");
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("state.json");
        std::fs::write(
            &path,
            r#"{
              "roots": ["/music/one", "/music/two"],
              "queue": [{"path": "/music/one/a.flac", "display": "A"}],
              "current_index": 0,
              "position_secs": 12.5,
              "volume": 0.8,
              "excluded": [{"File": "/music/one/hidden.flac"}, {"Cue": ["/music/one/side.flac", 13000]}]
            }"#,
        )
        .unwrap();

        let loaded = load_from(&path).expect("an older session file must still load");
        assert_eq!(loaded.roots, vec![PathBuf::from("/music/one"), PathBuf::from("/music/two")]);
        assert_eq!(loaded.queue[0].path, PathBuf::from("/music/one/a.flac"));
        assert_eq!(loaded.excluded, vec![crate::library::TrackKey::File(PathBuf::from("/music/one/hidden.flac")), crate::library::TrackKey::Cue(PathBuf::from("/music/one/side.flac"), 13_000)]);
        assert!((loaded.volume - 0.8).abs() < 1e-9);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The whole session is not lost to one filename that is not UTF-8.
    /// `serde`'s own `PathBuf` handling fails on those, and `serde_json`
    /// abandons the entire document when any field fails — so through it
    /// a single such name in the queue, in the hidden-track list or among
    /// the library folders would mean nothing at all saved: not the
    /// folders, not the queue, not the volume or the chosen language, for
    /// as long as that entry was there.
    #[test]
    fn a_filename_that_is_not_utf8_does_not_cost_the_whole_session() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = unique_temp_dir("not_utf8");
        let path = tmp.join("state.json");
        let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"/music/Bad\xffArtist/track.flac"));
        assert!(odd.to_str().is_none(), "test premise: this name is not UTF-8");

        let original = PersistedState {
            roots: vec![PathBuf::from("/music"), odd.clone()],
            queue: vec![PersistedQueueItem { path: odd.clone(), display: "odd".to_string(), trim_start_secs: None, trim_end_secs: None }],
            excluded: vec![crate::library::TrackKey::File(odd.clone()), crate::library::TrackKey::Cue(odd.clone(), 5_000)],
            volume: 0.3,
            language: crate::i18n::Language::Russian,
            ..Default::default()
        };

        save_to(&path, &original).expect("an odd filename must not stop the session being written");
        let loaded = load_from(&path).expect("and it must load again");

        assert_eq!(loaded.roots, original.roots, "the folder list survives, odd name and all");
        assert_eq!(loaded.queue, original.queue);
        assert_eq!(loaded.excluded, original.excluded, "a hidden track stays hidden");
        assert!((loaded.volume - 0.3).abs() < 1e-9, "and everything else in the file is saved too");
        assert_eq!(loaded.language, crate::i18n::Language::Russian);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A file that cannot be opened is kept aside, not overwritten; a
    /// save that fails leaves no scratch file.
    #[test]
    fn an_unopenable_session_is_kept_and_a_failed_save_leaves_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = unique_temp_dir("unopenable");
        std::fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("state.json");
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let opened = std::fs::read(&path).is_ok();
        let loaded = load_from(&path);
        let kept = tmp.join("state.json.bad").exists();

        let target = tmp.join("taken");
        std::fs::create_dir_all(target.join("inside")).unwrap();
        let saved = save_to(&target, &PersistedState::default());
        let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().flatten().map(|e| e.file_name()).filter(|n| n.to_string_lossy().contains(".tmp")).collect();
        let _ = std::fs::set_permissions(tmp.join("state.json.bad"), std::fs::Permissions::from_mode(0o644));
        std::fs::remove_dir_all(&tmp).ok();
        if opened {
            return; // run as a user who reads anything: the premise does not hold
        }
        assert!(loaded.is_none());
        assert!(kept, "moved aside, not left for the autosave to replace");
        assert!(saved.is_err(), "test premise: a directory cannot be replaced by a file");
        assert!(left.is_empty(), "{left:?}");
    }

    #[test]
    fn missing_file_loads_as_none() {
        let tmp = unique_temp_dir("missing");
        assert!(load_from(&tmp.join("cratesound").join("state.json")).is_none());
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn a_corrupt_file_loads_as_none_rather_than_failing() {
        let tmp = unique_temp_dir("corrupt");
        let path = tmp.join("state.json");
        std::fs::create_dir_all(&tmp).unwrap();
        std::fs::write(&path, "{ this is not json").unwrap();
        assert!(load_from(&path).is_none(), "a corrupt session must start fresh, not abort startup");
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// The failure this guards against: a save cut short — a crash, a
    /// kill, a full disk — must not take the previous session with it.
    ///
    /// Testing it by actually killing a process mid-write is not
    /// something a unit test can do, so this checks the property that
    /// makes such a kill survivable: the session file is *replaced*,
    /// never written into. A write in place keeps the same inode and
    /// passes through a truncated state; a rename puts a wholly written
    /// file in the old one's place and gives it a new inode. The number
    /// changing is the difference between the two.
    #[test]
    fn saving_replaces_the_session_file_rather_than_writing_into_it() {
        use std::os::unix::fs::MetadataExt;

        let tmp = unique_temp_dir("replaced");
        let path = tmp.join("state.json");

        let first = PersistedState { roots: vec![PathBuf::from("/music")], volume: 0.5, ..Default::default() };
        save_to(&path, &first).expect("the first save should succeed");
        let before = std::fs::metadata(&path).unwrap().ino();

        let second = PersistedState { roots: vec![PathBuf::from("/music"), PathBuf::from("/more")], volume: 0.25, ..Default::default() };
        save_to(&path, &second).expect("the second save should succeed");
        let after = std::fs::metadata(&path).unwrap().ino();

        assert_ne!(before, after, "a save must swap a finished file into place, not truncate the live one");

        let loaded = load_from(&path).expect("the new session must load");
        assert_eq!(loaded.roots, second.roots);
        assert!((loaded.volume - 0.25).abs() < 1e-9);

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// And a save that completes cleans up after itself, rather than
    /// growing a second file beside the session for ever.
    #[test]
    fn a_completed_save_leaves_no_scratch_file_behind() {
        let tmp = unique_temp_dir("no_scratch");
        let path = tmp.join("state.json");
        save_to(&path, &PersistedState::default()).expect("save should succeed");

        let left: Vec<_> = std::fs::read_dir(&tmp).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left.len(), 1, "only the session file should remain, found {left:?}");
        assert_eq!(left[0], "state.json");

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// A directory unique to this test *and* this run, so parallel
    /// tests and repeated runs cannot collide. Process id alone is not
    /// enough — the tests in this module all share one.
    fn unique_temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("cratesound_test_{label}_{}_{n}", std::process::id()))
    }

    /// An unreadable session is kept, not written over.
    #[test]
    fn an_unreadable_session_is_moved_aside_and_kept() {
        let dir = std::env::temp_dir().join(format!("cratesound_state_bad_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, b"{\"roots\": [\"/music\"], broken").unwrap();
        assert!(load_from(&path).is_none());
        let kept = std::fs::read(dir.join("state.json.bad"));
        let gone = !path.exists();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(kept.unwrap(), b"{\"roots\": [\"/music\"], broken");
        assert!(gone, "the name is free for the next save");
    }
}
