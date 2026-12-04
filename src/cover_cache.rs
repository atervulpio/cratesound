//! Background album-cover thumbnail lookup for the library tree,
//! mirroring `duration_cache.rs`'s design closely: a small, fixed
//! worker pool reads covers off the UI thread — one representative
//! track per album is enough, since an embedded cover is normally the
//! same across every track of a release — and results are cached
//! independently of library rescans, so a cover is only ever fetched
//! once per album per session.
//!
//! Deliberately stores raw bytes, not a decoded `gdk::Texture` — GTK
//! textures are tied to the main thread, so decoding happens later, when
//! a tree row actually binds the result (see `ui/tree_model.rs`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct CoverCache {
    inner: Arc<Mutex<Inner>>,
    work_tx: mpsc::Sender<(PathBuf, PathBuf)>,
}

struct Inner {
    /// `None` means "checked, no cover found" — still worth caching so
    /// the file isn't re-read every time the row scrolls back into
    /// view.
    known: HashMap<PathBuf, Option<Vec<u8>>>,
    requested: HashSet<PathBuf>,
    attempted: HashSet<PathBuf>,
    /// Lookups finished since the start, never counting down — see
    /// `resolved`.
    finished: u64,
}

// Covers read at once: a small fixed pool, so that opening a large
// library starts no thread per album (as in `duration_cache`). Two is
// not a measured figure.
const WORKER_COUNT: usize = 2;

impl CoverCache {
    pub fn new() -> Self {
        let inner = Arc::new(Mutex::new(Inner { known: Default::default(), requested: Default::default(), attempted: Default::default(), finished: 0 }));

        let (work_tx, work_rx) = mpsc::channel::<(PathBuf, PathBuf)>();
        let work_rx = Arc::new(Mutex::new(work_rx));
        for _ in 0..WORKER_COUNT {
            let work_rx = work_rx.clone();
            let inner = inner.clone();
            std::thread::spawn(move || loop {
                let job = { work_rx.lock().unwrap().recv() };
                let Ok((album_key, representative_track)) = job else { break };
                // A cover.jpg/folder.png/etc sitting in the album's own
                // folder takes priority — cheaper to read (no GStreamer
                // Discoverer needed), and a deliberately placed separate
                // file is at least as strong a signal for "this is the
                // cover" as whatever happens to be embedded in one
                // track's tags.
                // The release folder first, then the folder the
                // representative track actually sits in — for a
                // multi-disc set those differ, the tracks being down in
                // `CD1/`, and the artwork can be in either.
                let on_disk = crate::library::cover_for(&album_key, &representative_track);
                let cover = match on_disk {
                    Some(cover_path) => crate::panic_guard::guard(cover_path.display(), || std::fs::read(&cover_path)).and_then(|r| r.ok()),
                    None => crate::panic_guard::guard(representative_track.display(), || crate::metadata::read_track_info(&representative_track)).and_then(|r| r.ok()).and_then(|info| info.cover),
                };
                let mut inner = inner.lock().unwrap();
                // Gone from the library while the read was in flight —
                // `retain_albums` drops the key from `requested`, so its
                // absence says so. See `duration_cache.rs`'s worker for
                // the same guard and the same reasoning.
                if !inner.requested.contains(&album_key) {
                    continue;
                }
                inner.known.insert(album_key.clone(), cover);
                inner.attempted.insert(album_key);
                inner.finished += 1;
            });
        }

        CoverCache { inner, work_tx }
    }

    /// Known cover bytes for `album_path`, if resolved. `Some(None)`
    /// means "resolved, no cover found"; plain `None` means "not
    /// resolved yet, call `request`".
    pub fn get(&self, album_path: &Path) -> Option<Option<Vec<u8>>> {
        self.inner.lock().unwrap().known.get(album_path).cloned()
    }

    /// Queues a background lookup for `album_path` — using
    /// `representative_track`, any one track from that album, typically
    /// the first — if it hasn't been requested yet.
    pub fn request(&self, album_path: PathBuf, representative_track: PathBuf) {
        let mut inner = self.inner.lock().unwrap();
        if inner.requested.contains(&album_path) {
            return;
        }
        inner.requested.insert(album_path.clone());
        drop(inner);
        let _ = self.work_tx.send((album_path, representative_track));
    }

    /// Drops every cached cover whose album is no longer in `keep`.
    ///
    /// Phrased as "keep these" rather than "forget those" on purpose: a
    /// removal that names what to drop has to be given exactly the right
    /// list, and one album missed leaves a stale cover behind for good.
    /// Given the albums the library still has, anything else is by
    /// definition gone.
    ///
    /// `requested` and `attempted` go with `known`: a path left in
    /// either would count as already handled, and an album put back
    /// later would never have its cover looked up again.
    pub fn retain_albums(&self, keep: &HashSet<PathBuf>) {
        let mut inner = self.inner.lock().unwrap();
        inner.known.retain(|path, _| keep.contains(path));
        inner.requested.retain(|path| keep.contains(path));
        inner.attempted.retain(|path| keep.contains(path));
    }

    /// Lets go of an album's cover bytes once the caller has turned
    /// them into something of its own.
    ///
    /// The bytes exist to be handed to the UI thread, which is the only
    /// place that can decode them; once it has a texture, keeping the
    /// original JPEG is holding a second copy of a picture already in
    /// memory in the form that gets used. A sleeve scan is a few
    /// hundred kilobytes, and a cache that never let go of one would
    /// quietly gather all of them over a long scroll through a large
    /// library.
    ///
    /// The album is forgotten outright rather than marked as
    /// "handed over": if whatever took the bytes still has its texture
    /// it will never ask again, and if it somehow does ask, a fresh
    /// lookup is the right answer and costs one directory read.
    pub fn release_bytes(&self, album_path: &Path) {
        let mut inner = self.inner.lock().unwrap();
        if !matches!(inner.known.get(album_path), Some(Some(_))) {
            return;
        }
        inner.known.remove(album_path);
        inner.requested.remove(album_path);
        inner.attempted.remove(album_path);
    }

    /// Forgets the albums that came back without a cover, so they are
    /// looked up again.
    ///
    /// "No cover" is an answer about what is on disk at the moment it
    /// was given, and this application treats the disk as the truth: a
    /// `cover.jpg` dropped into an album folder while the window is
    /// open should show up, the same way an added track does. Without
    /// this the negative answer would be kept for the whole session, and
    /// the artwork would appear only after a restart.
    ///
    /// Only the negative answers. Re-reading every cover on every
    /// filesystem event would mean decoding artwork again for the whole
    /// visible library whenever anything under a root is written to —
    /// during a large copy, over and over. An album that already has
    /// its cover keeps it.
    pub fn forget_missing(&self) {
        let mut inner = self.inner.lock().unwrap();
        let missing: HashSet<PathBuf> = inner.known.iter().filter(|(_, cover)| cover.is_none()).map(|(path, _)| path.clone()).collect();
        if missing.is_empty() {
            return;
        }
        inner.known.retain(|path, _| !missing.contains(path));
        inner.requested.retain(|path| !missing.contains(path));
        inner.attempted.retain(|path| !missing.contains(path));
    }

    /// How many lookups have finished since the start; callers compare
    /// it across ticks to know when to redraw.
    ///
    /// Not the size of `attempted`, which falls every time the tree
    /// takes an album's bytes (`release_bytes`) and rises every time a
    /// lookup lands: one of each in the same tick would leave that where
    /// it was, and the cover that had just arrived would not be drawn
    /// until some other change happened to redraw the rows.
    pub fn resolved(&self) -> u64 {
        self.inner.lock().unwrap().finished
    }
}

impl Default for CoverCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `cover.jpg` dropped into a folder while the window is open has
    /// to be able to appear. The "no cover" answer is therefore
    /// discarded when the disk changes, while an album that already has
    /// its artwork keeps it — re-reading everything on every filesystem
    /// event would mean decoding the whole visible library's artwork
    /// again during any large copy.
    #[test]
    fn forgetting_the_albums_with_no_cover_leaves_the_ones_that_have_one() {
        let cache = CoverCache::new();
        let with_art = PathBuf::from("/music/Has A Cover");
        let without = PathBuf::from("/music/Has None");
        {
            let mut inner = cache.inner.lock().unwrap();
            inner.known.insert(with_art.clone(), Some(vec![1, 2, 3]));
            inner.known.insert(without.clone(), None);
            for path in [&with_art, &without] {
                inner.requested.insert(path.clone());
                inner.attempted.insert(path.clone());
            }
        }

        cache.forget_missing();

        let inner = cache.inner.lock().unwrap();
        assert_eq!(inner.known.get(&with_art), Some(&Some(vec![1, 2, 3])), "an album that has its cover is left alone");
        assert!(!inner.known.contains_key(&without), "the album with no cover is asked about again");
        assert!(!inner.requested.contains(&without), "and is not still marked as already requested");
        assert!(!inner.attempted.contains(&without));
        assert!(inner.requested.contains(&with_art));
    }

    /// Covers are dropped for albums the library no longer has, and only
    /// for those. Written against the sets directly because a real cover
    /// lookup needs a file on disk with artwork in it.
    #[test]
    fn albums_that_are_gone_lose_their_covers() {
        let cache = CoverCache::new();
        let kept = PathBuf::from("/music/Kept Album");
        let gone = PathBuf::from("/music/Deleted Album");
        {
            let mut inner = cache.inner.lock().unwrap();
            inner.known.insert(kept.clone(), Some(vec![1, 2, 3]));
            inner.known.insert(gone.clone(), Some(vec![4, 5, 6]));
            inner.requested.insert(kept.clone());
            inner.requested.insert(gone.clone());
            inner.attempted.insert(kept.clone());
            inner.attempted.insert(gone.clone());
        }

        cache.retain_albums(&HashSet::from([kept.clone()]));

        let inner = cache.inner.lock().unwrap();
        assert!(inner.known.contains_key(&kept), "an album still in the library lost its cover");
        assert!(!inner.known.contains_key(&gone), "a removed album kept its cover");
        assert!(!inner.requested.contains(&gone), "a removed album stayed marked as requested");
        assert!(!inner.attempted.contains(&gone), "a removed album stayed marked as attempted");
    }
}
