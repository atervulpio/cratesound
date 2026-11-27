//! Watches library root folders for changes — files or directories
//! created, removed, or renamed — and notifies the UI thread so it can
//! rescan.
//!
//! A change anywhere under a watched root triggers a rescan of the
//! whole root rather than an attempt to patch the tree incrementally:
//! directory listings are cheap, and a full rescan keeps the tree an
//! honest, direct reflection of what's actually on disk, never a cache
//! that can quietly drift out of sync with it.

use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::PathBuf;
use std::cell::Cell;
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

/// How long the disk has to be quiet before a change is acted on.
const SETTLE: Duration = Duration::from_millis(1500);
/// And the longest a change waits for quiet: a copy that goes on for
/// minutes still shows up while it runs, a few times a minute.
const LONGEST_WAIT: Duration = Duration::from_secs(15);

pub struct FsWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<()>,
    /// Each root, and whether it was there when the watch was set up.
    roots: Vec<(PathBuf, bool)>,
    /// When the first change not yet acted on came, and the latest.
    unsettled: Cell<Option<(Instant, Instant)>>,
}

impl FsWatcher {
    /// Watches `roots` recursively. Events are coalesced into a single
    /// "something changed" signal, since a rescan is cheap and the UI
    /// only needs to know that one is due, not the precise diff.
    ///
    /// A root that cannot be watched is skipped, and the rest are
    /// watched anyway. Roots do go missing in normal use — an external
    /// drive unplugged, a folder renamed — and the library keeps them
    /// deliberately, so that reconnecting the drive brings the music
    /// back rather than requiring the folder to be added again. Failing
    /// the whole call for one of them would turn that ordinary situation
    /// into a silent loss of live updates for *every* folder: the
    /// callers store this as `FsWatcher::new(..).ok()`, so one absent
    /// drive would leave the tree frozen until the next restart, with
    /// adds and deletes in perfectly healthy folders going unnoticed.
    pub fn new(roots: &[PathBuf]) -> notify::Result<Self> {
        let (tx, rx) = channel::<()>();
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            if res.is_ok() {
                // The receiver lives as long as the watcher, so a send
                // only fails once nobody is listening any more.
                let _ = tx.send(());
            }
        })?;
        for root in roots {
            if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
                eprintln!("cratesound: not watching {} for changes: {e}", root.display());
            }
        }
        Ok(FsWatcher { _watcher: watcher, rx, roots: roots.iter().map(|r| (r.clone(), r.is_dir())).collect(), unsettled: Cell::new(None) })
    }

    /// Whether a root has appeared or gone since the watch was set up.
    ///
    /// A root that is not there cannot be watched, so a drive plugged in
    /// after the start sends no event at all; without this its music
    /// would stay away until the next restart. A drive's watch also ends
    /// when it is unmounted, so the same holds for plugging it in again. The caller
    /// sets up a new watch when this says yes; a `stat` per root is the
    /// whole cost.
    pub fn roots_came_or_went(&self) -> bool {
        self.roots.iter().any(|(root, was_there)| root.is_dir() != *was_there)
    }

    /// Non-blocking drain: returns `true` if at least one change
    /// arrived, coalescing any further pending events.
    fn poll_changed(&self) -> bool {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        changed
    }

    /// Whether the disk changed and has since been quiet for `SETTLE`,
    /// or has been changing for `LONGEST_WAIT` — the moment a rescan is
    /// worth its cost. Said once per change.
    ///
    /// Acting on every change would rescan the whole library, on the
    /// window's thread, every 700 ms for as long as an album was being
    /// copied in, and each rescan would read a folder the copy had half
    /// written.
    pub fn poll_settled(&self) -> bool {
        self.settled_at(Instant::now())
    }

    fn settled_at(&self, now: Instant) -> bool {
        let unsettled = match (self.poll_changed(), self.unsettled.get()) {
            (true, Some((first, _))) => Some((first, now)),
            (true, None) => Some((now, now)),
            (false, kept) => kept,
        };
        let due = unsettled.is_some_and(|(first, last)| now.duration_since(last) >= SETTLE || now.duration_since(first) >= LONGEST_WAIT);
        self.unsettled.set(if due { None } else { unsettled });
        due
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One root that is not there must not cost the others their live
    /// updates.
    #[test]
    fn a_missing_root_does_not_stop_the_others_being_watched() {
        let real = std::env::temp_dir().join(format!("cratesound_watch_test_{}", std::process::id()));
        std::fs::create_dir_all(&real).unwrap();
        let gone = real.join("unplugged-drive");

        let watcher = FsWatcher::new(&[gone, real.clone()]).expect("a missing root must not fail the watcher");

        std::fs::write(real.join("new-track.flac"), b"").unwrap();

        // Filesystem events arrive on their own schedule; this waits
        // for one rather than assuming it has already landed.
        let mut seen = false;
        for _ in 0..100 {
            if watcher.poll_changed() {
                seen = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(seen, "a change in the healthy root should still be noticed");

        std::fs::remove_dir_all(&real).ok();
    }

    /// A rescan reads every folder and every cue sheet. If reading were
    /// a change, each rescan would call up the next one.
    #[test]
    fn reading_the_library_is_not_a_change() {
        let root = std::env::temp_dir().join(format!("cratesound_watch_read_{}", std::process::id()));
        std::fs::create_dir_all(root.join("Artist/Album")).unwrap();
        std::fs::write(root.join("Artist/Album/sheet.cue"), b"FILE \"a.flac\" WAVE\n").unwrap();
        let watcher = FsWatcher::new(std::slice::from_ref(&root)).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        watcher.poll_changed();

        let mut library = crate::library::Library::new();
        library.add_root(root.clone());
        library.rescan();
        std::thread::sleep(Duration::from_millis(500));
        let changed = watcher.poll_changed();
        std::fs::remove_dir_all(&root).ok();
        assert!(!changed, "a rescan woke the watcher");
    }

    /// A change is acted on once the disk is quiet, or once it has been
    /// changing for long enough — not on every event of a copy.
    #[test]
    fn a_change_waits_for_the_disk_to_settle() {
        let root = std::env::temp_dir().join(format!("cratesound_watch_settle_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let watcher = FsWatcher::new(std::slice::from_ref(&root)).unwrap();
        std::fs::write(root.join("a.flac"), b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while watcher.unsettled.get().is_none() && Instant::now() < deadline {
            watcher.settled_at(Instant::now());
            std::thread::sleep(Duration::from_millis(20));
        }
        // The rest of that one write's events, let in before the clock
        // below is made up. Arriving during it, they would count as
        // changes at the made-up times, and so would removing the folder
        // at this point.
        std::thread::sleep(Duration::from_millis(200));
        watcher.poll_changed();
        let (first, _) = watcher.unsettled.get().expect("the change arrived");
        let half_second_quiet = !watcher.settled_at(first + Duration::from_millis(500));
        let settled = watcher.settled_at(first + SETTLE);
        let said_once = !watcher.settled_at(first + SETTLE * 2);
        std::fs::remove_dir_all(&root).ok();
        assert!(half_second_quiet, "half a second after, the disk is not yet quiet");
        assert!(settled, "quiet for the settle time: now");
        assert!(said_once, "and said once");

        // A change that never stops is still acted on.
        let busy = FsWatcher::new(&[]).unwrap();
        let start = Instant::now();
        busy.unsettled.set(Some((start, start + LONGEST_WAIT)));
        assert!(busy.settled_at(start + LONGEST_WAIT), "changing for the longest wait: now, quiet or not");
    }

    /// A drive plugged in after the start is noticed.
    #[test]
    fn a_root_that_appears_is_noticed() {
        let base = std::env::temp_dir().join(format!("cratesound_watch_appears_{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let drive = base.join("drive");
        let watcher = FsWatcher::new(std::slice::from_ref(&drive)).unwrap();
        assert!(!watcher.roots_came_or_went());
        std::fs::create_dir_all(&drive).unwrap();
        let came = watcher.roots_came_or_went();
        std::fs::remove_dir_all(&base).ok();
        assert!(came, "the root appeared and nothing said so");
    }
}
