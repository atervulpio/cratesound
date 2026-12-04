//! Background duration lookup for the library tree.
//!
//! Track durations aren't knowable from the filesystem alone — finding
//! one means opening the file with GStreamer's Discoverer, too slow to
//! do synchronously for every track while scanning a folder (that would
//! freeze the window on a large library). This resolves durations off
//! the UI thread, a few at a time, and caches results by `TrackKey` so a
//! track's duration is looked up once regardless of how many times the
//! tree gets rebuilt afterward.
//!
//! The cache deliberately lives outside `library::Library` — a `Library`
//! is wholesale rebuilt on every rescan (a filesystem change, an
//! exclusion, adding a root), which would otherwise throw the cache away
//! constantly. Keying by `TrackKey` rather than a bare path also keeps
//! cue-sheet siblings, which share one physical file, correctly
//! distinct.

use crate::library::TrackKey;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
pub struct DurationCache {
    inner: Arc<Mutex<Inner>>,
    work_tx: mpsc::Sender<(TrackKey, PathBuf, Duration)>,
}

struct Inner {
    known: std::collections::HashMap<TrackKey, Duration>,
    /// Keys already dispatched to a worker (or already known), so the
    /// same track isn't queued twice while its lookup is in flight.
    requested: HashSet<TrackKey>,
    /// Keys a worker has finished with, successfully or not — separate
    /// from `known` because a failed lookup never gets a duration, and
    /// without tracking that separately, "still pending" would stay
    /// true forever for anything that fails.
    attempted: HashSet<TrackKey>,
    /// Lookups finished since the start, counting up and never down —
    /// see `resolved`.
    finished: u64,
}

// Durations read at once, by the bounded pool started below. Four is not
// a measured figure.
const WORKER_COUNT: usize = 4;

impl DurationCache {
    pub fn new() -> Self {
        let inner = Arc::new(Mutex::new(Inner { known: Default::default(), requested: Default::default(), attempted: Default::default(), finished: 0 }));

        // A small, fixed worker pool reading duration via GStreamer's
        // Discoverer off the UI thread — bounded rather than one thread
        // per track, so a library with thousands of tracks doesn't
        // spike the OS thread count just because the window opened.
        let (work_tx, work_rx) = mpsc::channel::<(TrackKey, PathBuf, Duration)>();
        let work_rx = Arc::new(Mutex::new(work_rx));
        for _ in 0..WORKER_COUNT {
            let work_rx = work_rx.clone();
            let inner = inner.clone();
            std::thread::spawn(move || loop {
                let job = { work_rx.lock().unwrap().recv() };
                let Ok((key, path, offset)) = job else { break };
                let duration = crate::panic_guard::guard(path.display(), || crate::metadata::read_track_info(&path)).and_then(|r| r.ok()).and_then(|info| info.duration);
                // `offset` is zero for a plain file. For an open-ended
                // cue track (the last one on a sheet, with no known
                // end), it's that track's start offset — subtracting it
                // from the physical file's total duration gives the
                // exact length of that track, since "play to end of
                // file" is precisely what an open-ended cue entry means.
                // A cue track that does have a known end never reaches
                // this worker at all; its duration is computed directly
                // from the sheet.
                let mut inner = inner.lock().unwrap();
                // The track may have been removed from the library
                // while this lookup was in flight. `forget` clears the
                // key from `requested`, so its absence here means
                // exactly that — and writing the result in anyway would
                // resurrect a duration for a track that is gone, which
                // would then be served if the same track were ever
                // added back.
                if !inner.requested.contains(&key) {
                    continue;
                }
                if let Some(total) = duration {
                    let adjusted = total.saturating_sub(offset);
                    inner.known.insert(key.clone(), adjusted);
                }
                inner.attempted.insert(key);
                inner.finished += 1;
            });
        }

        DurationCache { inner, work_tx }
    }

    /// Known duration for `key`, if it's been resolved yet.
    pub fn get(&self, key: &TrackKey) -> Option<Duration> {
        self.inner.lock().unwrap().known.get(key).copied()
    }

    /// Whether any requested lookups are still outstanding.
    #[cfg(test)]
    fn has_pending(&self) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.requested.len() > inner.attempted.len()
    }

    /// Forgets everything known about `keys`, so a track removed from the
    /// library leaves no trace behind — and so re-adding it later looks
    /// its duration up afresh instead of serving whatever was cached
    /// under the same key.
    ///
    /// `requested` and `attempted` are cleared alongside `known`: leaving
    /// a key in either would make a re-added track permanently "already
    /// handled", and its duration would never be looked up again.
    pub fn forget(&self, keys: &HashSet<TrackKey>) {
        if keys.is_empty() {
            return;
        }
        let mut inner = self.inner.lock().unwrap();
        inner.known.retain(|k, _| !keys.contains(k));
        inner.requested.retain(|k| !keys.contains(k));
        inner.attempted.retain(|k| !keys.contains(k));
    }

    /// How many lookups have finished since the start. Callers compare
    /// this across ticks to know when to redraw.
    ///
    /// A count that only goes up, not the number of durations known,
    /// which also goes *down* when a track is forgotten: one removed and
    /// one resolved in the same tick would leave that number where it
    /// was, and the new duration would not be drawn until something else
    /// redrew.
    pub fn resolved(&self) -> u64 {
        self.inner.lock().unwrap().finished
    }

    /// Queues a background lookup for `key` if it hasn't been requested
    /// yet. `offset` is the cue-track start (zero for a plain file) —
    /// see the worker loop above for why it matters.
    pub fn request(&self, key: TrackKey, path: PathBuf, offset: Duration) {
        let mut inner = self.inner.lock().unwrap();
        if inner.requested.contains(&key) {
            return;
        }
        inner.requested.insert(key.clone());
        drop(inner);
        let _ = self.work_tx.send((key, path, offset));
    }
}

impl Default for DurationCache {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn pending_clears_even_when_lookup_fails() {
        let cache = DurationCache::new();
        // A path that doesn't exist: the worker's Discoverer call fails,
        // so this key never lands in `known` — without tracking
        // "attempted" separately, `has_pending` would stay true forever.
        let key = TrackKey::File(PathBuf::from("/nonexistent/cratesound-test-track.flac"));
        cache.request(key.clone(), PathBuf::from("/nonexistent/cratesound-test-track.flac"), Duration::ZERO);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while cache.has_pending() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!cache.has_pending(), "has_pending should clear once the (failed) lookup completes");
        assert!(cache.get(&key).is_none(), "a failed lookup should not fabricate a duration");
    }

    /// A lookup already running when the track is removed must not
    /// write its answer in afterwards.
    ///
    /// The worker is genuinely in flight here, so the check has to wait
    /// for it rather than for `has_pending` — which `forget` clears
    /// immediately by emptying `requested`, long before the worker is
    /// done. A second key requested afterwards acts as the marker: once
    /// *it* has been attempted every worker has been through the loop
    /// at least once, and a short grace period covers the rest.
    #[test]
    fn a_lookup_still_running_when_a_track_is_forgotten_leaves_nothing_behind() {
        let cache = DurationCache::new();
        let dir = std::env::temp_dir().join(format!("cratesound_dur_race_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("track.flac");
        std::fs::write(&path, b"").unwrap();
        let doomed = TrackKey::File(path.clone());

        cache.request(doomed.clone(), path.clone(), Duration::ZERO);
        // Removed while the worker is still busy with it.
        cache.forget(&HashSet::from([doomed.clone()]));

        let marker_path = dir.join("marker.flac");
        std::fs::write(&marker_path, b"").unwrap();
        let marker = TrackKey::File(marker_path.clone());
        cache.request(marker.clone(), marker_path, Duration::ZERO);

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !cache.inner.lock().unwrap().attempted.contains(&marker) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));

        let inner = cache.inner.lock().unwrap();
        assert!(inner.attempted.contains(&marker), "test premise: the workers ran");
        assert!(!inner.known.contains_key(&doomed), "a forgotten track must not get its duration written in behind the removal");
        assert!(!inner.attempted.contains(&doomed), "nor be marked as handled, which would stop it ever being looked up again");
        drop(inner);

        std::fs::remove_dir_all(&dir).ok();
    }

    /// A track removed from the library must leave nothing behind — not
    /// its duration, and not the "already handled" marks either, or
    /// re-adding it later would serve stale data and never look it up
    /// again.
    #[test]
    fn forgetting_a_track_clears_it_from_every_set() {
        let cache = DurationCache::new();
        let gone = TrackKey::File(PathBuf::from("/nonexistent/cratesound-forget-me.flac"));
        let kept = TrackKey::File(PathBuf::from("/nonexistent/cratesound-keep-me.flac"));

        cache.request(gone.clone(), PathBuf::from("/nonexistent/cratesound-forget-me.flac"), Duration::ZERO);
        cache.request(kept.clone(), PathBuf::from("/nonexistent/cratesound-keep-me.flac"), Duration::ZERO);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while cache.has_pending() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        // Both paths are deliberately nonexistent, so both lookups fail
        // and nothing ever reaches `known` — which is why this checks the
        // sets directly rather than watching `resolved`, which counts a
        // failed lookup the same as a found one.
        cache.forget(&HashSet::from([gone.clone()]));

        {
            let inner = cache.inner.lock().unwrap();
            assert!(!inner.known.contains_key(&gone), "a forgotten track kept its duration");
            assert!(!inner.requested.contains(&gone), "a forgotten track stayed marked as requested");
            assert!(!inner.attempted.contains(&gone), "a forgotten track stayed marked as attempted");
            assert!(inner.attempted.contains(&kept), "forgetting one track must not disturb another");
        }
    }
}
