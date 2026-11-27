//! Playback engine built on GStreamer's `playbin3` element.
//!
//! Gapless playback is implemented via the `about-to-finish` signal:
//! shortly before the current stream ends, GStreamer asks for the next
//! URI, which is set directly on the same playbin, avoiding a full
//! re-open of the audio device.
//!
//! Cue-sheet tracks (see `cue.rs`) share one physical file across
//! several `QueueItem`s, each carrying a `trim` range (start, optional
//! end) into that file. Playing one issues a ranged seek instead of a
//! plain "play from zero"; reaching the end of that range produces a
//! real end-of-stream, advanced past exactly like an ordinary track
//! boundary.
//!
//! ## Queue vs. "what's actually playing"
//!
//! The Queue (`queue`/`play_order`/`position_in_order`) is purely a
//! user-curated list — nothing populates it automatically except an
//! explicit drag-and-drop or a "Shuffle Play" action (see
//! `Player::play_shuffled`). Double-clicking a track in the library
//! tree plays it standalone, entirely independent of the Queue.
//!
//! To make "remove the currently-playing track from the Queue without
//! interrupting playback" and "play something standalone" both work
//! cleanly, `now_playing` is tracked as its own field, updated only
//! when the pipeline is actually told to load something. It's the
//! single source of truth for what's playing right now — `queue`/
//! `play_order` bookkeeping exists only to answer what Next/Previous
//! should do, and editing the Queue itself never touches `now_playing`.

use anyhow::{anyhow, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use rand::seq::SliceRandom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum RepeatMode {
    #[default]
    Off,
    Track,
    Album,
    Playlist,
}

/// Start (and optional end) offset into a `QueueItem`'s physical file.
/// `None` for a normal, whole-file track.
pub type TrimRange = (gst::ClockTime, Option<gst::ClockTime>);

/// One entry in a flat play queue. Album repeat is expressed as a
/// contiguous run of the queue sharing the same `album_path` — the
/// player never needs to know about the tree structure beyond that.
#[derive(Debug, Clone)]
pub struct QueueItem {
    pub path: PathBuf,
    pub album_path: PathBuf,
    pub display: String,
    /// The same information as `display`, kept apart for consumers that
    /// want the parts separately rather than one joined string —
    /// currently just MPRIS metadata, whose title/artist/album fields
    /// are meant to be distinct, not a pre-formatted line.
    pub title: String,
    pub artist: String,
    pub album: String,
    pub trim: Option<TrimRange>,
}

impl QueueItem {
    /// What the item is called on screen: its own title, or the whole
    /// `display` line when it has none.
    pub fn shown_title(&self) -> &str {
        if self.title.is_empty() { &self.display } else { &self.title }
    }

    /// "Artist · Album", leaving out a part that is empty: the grey line
    /// under the title in the transport bar, and over each album in the
    /// Queue.
    pub fn artist_and_album(&self) -> String {
        [self.artist.as_str(), self.album.as_str()].into_iter().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ")
    }
}

/// The player's shared mutable state. `Debug` so the property tests can
/// report the generated state that broke an invariant.
#[derive(Debug)]
struct Inner {
    queue: Vec<QueueItem>,
    /// Order in which `queue` indices are played: identity order when
    /// not shuffled, a permutation when shuffled.
    play_order: Vec<usize>,
    /// Index *into `play_order`*, for queue-based navigation. `None`
    /// means queue-based navigation isn't active — either nothing is
    /// playing, or an album-scoped context (`scoped`, below) is.
    position_in_order: Option<usize>,
    /// Set when a track was played standalone (double-clicked in the
    /// tree): the whole album it came from, plus an index into it, so
    /// Next/Previous can browse the rest of that album without ever
    /// touching the Queue. Entirely independent of `queue`/`play_order`
    /// — see the module-level docs above.
    scoped: Option<(Vec<QueueItem>, usize)>,
    /// What's actually loaded in the pipeline right now, independent of
    /// queue bookkeeping — the single source of truth for display and
    /// for `Player::current_item`.
    now_playing: Option<QueueItem>,
    repeat: RepeatMode,
    shuffle: bool,
    /// When the last explicit seek was issued. `check_stalled_completion`
    /// ignores a track sitting at its end for a short while afterward:
    /// deliberately dragging the slider to the last moments of a track
    /// is not the same event as that track running out on its own, and
    /// treating it as one would skip to the next track the instant
    /// someone scrubbed near the end.
    last_seek_at: Option<std::time::Instant>,
    /// The volume the user set. Kept separately from what the pipeline
    /// is told, so ReplayGain can scale the output without the slider
    /// appearing to move by itself.
    user_volume: f64,
    /// ReplayGain multiplier for the current track; 1.0 when
    /// normalisation is off or the file carries no gain tags. Set every
    /// time a track is loaded or heard (see `load_item`), not by the
    /// window's timer, which looks every half second: the first half
    /// second of a quiet track after a loud one would play at the loud
    /// one's gain.
    replaygain_multiplier: f64,
    replaygain_enabled: bool,
    /// Set when the track playing was removed from the Queue: then
    /// `position_in_order` points at the entry that took its place, which
    /// is the next to be played and not the one playing. Next plays it
    /// rather than stepping past it, which would skip the one after it.
    /// Cleared by every load.
    cursor_before: bool,
    /// Errors since a stream last started. A broken file under Repeat
    /// Track would be reloaded, fail and be reloaded for ever; past this many
    /// errors in a row with nothing heard, playback stops instead.
    consecutive_errors: usize,
    /// The tracks set into the pipeline by `about-to-finish` and not yet
    /// heard, oldest first. `about-to-finish` comes seconds before the
    /// end — when the old file has been read, not played: 1.7 to 2.3 s
    /// as measured — and committing the hand-off there would put the next
    /// title on screen and in MPRIS while the old track still played, and
    /// make a Next pressed in those seconds skip the track that was about
    /// to start. Each is committed on a `StreamStart`, which GStreamer
    /// posts when the new stream reaches the output.
    ///
    /// More than one, because a track shorter than that lead asks for
    /// its own successor before its start has been heard: counted from
    /// what was heard, the successor would be that short track again, and
    /// it would play three times (`what_is_heard`). Any load drops them all.
    pending_gapless: std::collections::VecDeque<GaplessCommit>,
    /// Whether the loaded track's own `StreamStart` has reached this
    /// thread. The first one after a load is that track beginning; only
    /// a later one is a hand-off being heard. Taken for a hand-off, the
    /// loaded track's own start would commit its successor whenever
    /// `about-to-finish` had already come — every track shorter than the
    /// lead — and the window would show each track one early.
    start_heard: bool,
    /// A prepared hand-off whose file could not be opened. GStreamer says
    /// so as it opens it — at `about-to-finish`, two seconds before the
    /// track playing ends — and the track playing goes on to its end and
    /// stops there, with no end of stream. Stopping at the error would
    /// cut those seconds off. `check_stalled_completion` goes on past it once
    /// the track playing has stopped.
    failed_hand_off: Option<GaplessCommit>,
    /// Whether the pipeline was last asked to play rather than to hold
    /// still. An error on a load that was to hold still — the session's
    /// track put back paused at launch — is not a reason to start the
    /// next one aloud: with the music drive not yet mounted, the player
    /// would go through the whole Queue at login and the place would be
    /// lost.
    playing_wanted: bool,
    /// What Play starts when nothing is loaded: the track Stop stopped,
    /// or the album that ran to its end, from its first track. Without
    /// it, Play after either would start the Queue's first entry, whatever
    /// the Queue held and however long ago it was filled.
    at_rest: Option<AtRest>,
    /// Where the last completion check found the track near its end, so
    /// the next can tell a stall from a track still playing its last
    /// moments. See `check_stalled_completion`.
    near_end_position: Option<gst::ClockTime>,
    /// When the pipeline last said which streams the file being loaded
    /// holds (its stream collection): milliseconds from `epoch()` plus
    /// one, nought for not since the load began. Set on GStreamer's own
    /// thread through the bus's sync messages, so an atomic and not a
    /// field under this lock: that thread takes the lock already for the
    /// gapless hand-off. `apply_load` reads it to tell a slow file from a
    /// load whose preparation was lost.
    collection_at: Arc<AtomicU64>,
}

impl Inner {
    /// Nothing queued, nothing playing. The one place the whole state is
    /// spelled out: the player and every test start from here.
    fn new() -> Self {
        Inner {
            queue: Vec::new(),
            play_order: Vec::new(),
            position_in_order: None,
            scoped: None,
            now_playing: None,
            repeat: RepeatMode::Off,
            shuffle: false,
            last_seek_at: None,
            user_volume: 1.0,
            replaygain_multiplier: 1.0,
            replaygain_enabled: true,
            cursor_before: false,
            consecutive_errors: 0,
            pending_gapless: std::collections::VecDeque::new(),
            start_heard: false,
            failed_hand_off: None,
            playing_wanted: false,
            at_rest: None,
            near_end_position: None,
            collection_at: Arc::new(AtomicU64::new(0)),
        }
    }
}

/// The moment the process first asked, from which `collection_at` counts.
fn epoch() -> std::time::Instant {
    static EPOCH: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *EPOCH.get_or_init(std::time::Instant::now)
}

/// Builds a `ClockTime` from a nanosecond count, without the one value
/// that would take the process down.
///
/// `ClockTime::from_nseconds` asserts its argument is not
/// `u64::MAX` — that value is `GST_CLOCK_TIME_NONE`, the marker for "no
/// time at all", and building a `ClockTime` from it panics. Which is
/// precisely the value that saturating arithmetic and saturating
/// float-to-integer casts produce when they overflow, so every place
/// that carefully saturates to avoid wrapping would land on the one
/// number that is worse than a wrap.
///
/// Two of those places take their input from outside the process: the
/// saved session file, whose numbers are plain JSON anyone can edit and
/// which a partial write could leave absurd, and MPRIS `SetPosition`,
/// which any program on the session bus may call with any `i64` it
/// likes. Both reach this on the GTK main thread, so a panic here would
/// take the whole application down — at startup, in the session's
/// case, on every launch until somebody found and deleted the file.
///
/// Clamped rather than rejected: a nonsense position asks the pipeline
/// to seek somewhere it cannot go, which fails as a seek and leaves
/// playback where it was. That is a bad request handled; a panic is
/// not.
pub(crate) fn clock_from_nanos(nanos: impl Into<u128>) -> gst::ClockTime {
    let max = gst::ClockTime::MAX.nseconds() as u128;
    gst::ClockTime::from_nseconds(nanos.into().min(max) as u64)
}

/// Locks shared player state, recovering from a poisoned mutex.
///
/// The lock is taken from two threads: the GTK main thread for every
/// transport command, and GStreamer's streaming thread for the
/// `about-to-finish` handler. A panic on either while holding it would
/// poison the mutex permanently, and with `lock().unwrap()` every
/// subsequent call — that is, every play, pause, seek, next and
/// previous — would panic in turn. The player would be bricked for the
/// rest of the session by one unrelated failure.
///
/// Recovering is sound here because `Inner` holds only indices, flags
/// and cloned `QueueItem`s. There is no half-updated invariant a panic
/// could leave behind that is worse than losing all playback control;
/// the worst case is a stale position, which the next command corrects.
fn lock_state(state: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records what the pipeline is being told to load. Everything that
/// belonged to the track before it — a prepared gapless hand-off, the
/// last position seen near its end, a removed Queue entry's place — is
/// about that track and goes with it.
fn now_loading(st: &mut Inner, item: Option<QueueItem>) {
    if item.is_some() {
        st.at_rest = None;
    }
    st.cursor_before = false;
    st.pending_gapless.clear();
    st.start_heard = false;
    st.failed_hand_off = None;
    st.near_end_position = None;
    st.now_playing = item;
}

/// What Play starts once nothing is loaded. See `Inner::at_rest`.
#[derive(Debug, Clone)]
enum AtRest {
    /// This Queue entry, found again by what it is: the Queue can be
    /// edited while nothing plays.
    Queue(QueueItem),
    /// An album played from the tree, and a place in it.
    Scoped(Vec<QueueItem>, usize),
}

/// How playback came to rest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Rest {
    /// Stop: Play starts the same track again, as MPRIS says it should.
    ByHand,
    /// The end of the Queue or of the album: Play starts it again from
    /// its beginning.
    AtTheEnd,
}

/// Nothing is loaded and nothing is next: the end of the Queue or of an
/// album played from the tree, or Stop. Next and Previous go grey, as
/// the window promises they do when nothing plays. Left holding the
/// album, Previous after its last track would play the one before it,
/// and Next and Previous would stay lit over an empty transport. What Play
/// starts again is kept in `at_rest`.
fn finished(st: &mut Inner, how: Rest) {
    let queue_entry = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).cloned();
    let rest = match (queue_entry, st.scoped.take()) {
        (Some(entry), _) => Some(match how {
            Rest::ByHand => AtRest::Queue(entry),
            Rest::AtTheEnd => AtRest::Queue(st.play_order.first().and_then(|&i| st.queue.get(i)).cloned().unwrap_or(entry)),
        }),
        (None, Some((items, at))) => Some(AtRest::Scoped(items, if how == Rest::ByHand { at } else { 0 })),
        (None, None) => st.at_rest.take(),
    };
    st.position_in_order = None;
    st.playing_wanted = false;
    now_loading(st, None);
    st.at_rest = rest;
}

/// What Play starts with nothing loaded, made the current one: the
/// place playback came to rest at (`at_rest`), or else the Queue from
/// its first entry in play order.
fn start_again(st: &mut Inner) -> Option<QueueItem> {
    match st.at_rest.take() {
        Some(AtRest::Scoped(items, at)) if !items.is_empty() => {
            let at = at.min(items.len() - 1);
            let item = items[at].clone();
            st.position_in_order = None;
            st.scoped = Some((items, at));
            now_loading(st, Some(item.clone()));
            Some(item)
        }
        Some(AtRest::Queue(entry)) => {
            let found = st.play_order.iter().position(|&i| st.queue.get(i).is_some_and(|q| q.path == entry.path && q.trim == entry.trim));
            match found {
                Some(pos) => {
                    st.scoped = None;
                    st.position_in_order = Some(pos);
                    now_loading(st, Some(entry.clone()));
                    Some(entry)
                }
                None => start_from_beginning(st),
            }
        }
        _ => start_from_beginning(st),
    }
}

pub struct Player {
    playbin: gst::Element,
    state: Arc<Mutex<Inner>>,
    /// The bus watch lives as long as this is held. gstreamer-rs removes
    /// a watch when its guard is dropped, so a guard dropped on the line
    /// that made it (`let _ =`) would leave the player never hearing an
    /// end of stream, an error or a stream starting. A gapless hand-off
    /// is committed on the last of those, so the first track's title
    /// would stay on screen while the second played over and over, every
    /// `about-to-finish` choosing "the one after the first" again
    /// (`what_is_heard`).
    bus_watch: std::cell::OnceCell<gst::bus::BusWatchGuard>,
}

impl Player {
    pub fn new() -> Result<Self> {
        gst::init().map_err(|e| anyhow!("gstreamer init failed: {e}"))?;
        let playbin = gst::ElementFactory::make("playbin3").build().or_else(|_| gst::ElementFactory::make("playbin").build()).map_err(|e| anyhow!("failed to create playbin: {e}"))?;
        let state = Arc::new(Mutex::new(Inner::new()));
        // The stream collection's moment, for `apply_load`: on the
        // posting thread, the bus's own watch left as it is.
        if let Some(bus) = playbin.bus() {
            bus.enable_sync_message_emission();
            let seen = lock_state(&state).collection_at.clone();
            bus.connect_sync_message(Some("stream-collection"), move |_, _| {
                seen.store(epoch().elapsed().as_millis() as u64 + 1, Ordering::SeqCst);
            });
        }

        // Gapless playback: pre-set the next URI when GStreamer signals
        // it's about to run out of stream. This signal fires on
        // GStreamer's own streaming thread, not the main thread — the
        // only safe operation from here is the one GStreamer itself
        // sanctions for this purpose, setting the `uri` property, which
        // playbin picks up internally without any explicit state change
        // on this end. A full pipeline state cycle (Null → Paused →
        // seek → Playing) — what a naive "just reload the track" would
        // need for Repeat Track or a cue track's seek — is not safe to
        // run synchronously from this thread: a signal handler invoked
        // mid state-change that then blocks on completing another state
        // change reentrantly can deadlock or corrupt the pipeline's
        // internal bookkeeping. Those cases are deliberately left to
        // `install_bus_watch`'s end-of-stream handling instead, which
        // runs on the main thread and can safely do a full reload, at
        // the minor cost of not being bit-perfect-gapless for a
        // repeated single track or a cue-to-cue transition.
        let state_for_signal = state.clone();
        let playbin_weak = playbin.downgrade();
        playbin.connect("about-to-finish", false, move |_| {
            if let Some(pb) = playbin_weak.upgrade() {
                let mut st = lock_state(&state_for_signal);
                if let Some(commit) = peek_gapless_advance(&st) {
                    if let Ok(uri) = glib::filename_to_uri(&commit.item().path, None) {
                        pb.set_property("uri", uri.as_str());
                        st.pending_gapless.push_back(commit);
                    }
                }
            }
            None
        });

        Ok(Player { playbin, state, bus_watch: std::cell::OnceCell::new() })
    }

    /// Handles end-of-stream and decode/IO errors from the pipeline.
    /// This is the safety net behind gapless "about-to-finish": if a
    /// file is missing, corrupt, or in an unsupported codec, GStreamer
    /// reports it here instead of the pipeline just going silent, and
    /// playback skips ahead automatically rather than getting stuck.
    /// It's also the mechanism that actually advances between cue-sheet
    /// tracks (via the end-of-stream a ranged seek's stop bound
    /// produces) and between Repeat Track loops.
    pub fn install_bus_watch(&self) {
        let Some(bus) = self.playbin.bus() else { return };
        if self.bus_watch.get().is_some() {
            return;
        }
        let playbin_weak = self.playbin.downgrade();
        let state = self.state.clone();
        let watch = bus.add_watch_local(move |_bus, msg| {
            let Some(pb) = playbin_weak.upgrade() else { return glib::ControlFlow::Continue };
            match msg.view() {
                gst::MessageView::Error(err) => {
                    eprintln!("cratesound: playback error on {:?}: {} ({:?})", err.src().map(|s| s.path_string()), err.error(), err.debug());
                    let next = {
                        let mut st = lock_state(&state);
                        // A hand-off already failed: the same failure said
                        // again (GStreamer posts it twice), or the track
                        // playing stopping, which the stall check sees.
                        if st.failed_hand_off.is_some() {
                            return glib::ControlFlow::Continue;
                        }
                        // A load that was to hold still stays where it is,
                        // its track still the one shown: Play tries it
                        // again, and goes on past it if it fails then.
                        if !st.playing_wanted {
                            drop(st);
                            pb.set_state(gst::State::Null).ok();
                            return glib::ControlFlow::Continue;
                        }
                        st.consecutive_errors += 1;
                        // With a hand-off waiting, the error is that file's,
                        // and the track playing still has its last seconds
                        // to play. Stopping here would cut them off, and
                        // counting on from the track playing would load the
                        // broken file a second time.
                        if let Some(commit) = st.pending_gapless.pop_front() {
                            st.pending_gapless.clear();
                            st.failed_hand_off = Some(commit);
                            return glib::ControlFlow::Continue;
                        }
                        let failed = st.now_playing.clone();
                        advance_or_repeat(&mut st).filter(|next| !gives_up_after_error(&st, failed.as_ref(), next))
                    };
                    pb.set_state(gst::State::Null).ok();
                    match next {
                        Some(item) => {
                            let _ = load_item(&pb, &state, &item, gst::ClockTime::ZERO, gst::State::Playing);
                        }
                        None => finished(&mut lock_state(&state), Rest::AtTheEnd),
                    }
                }
                gst::MessageView::StreamStart(_) => {
                    // A gapless hand-off is heard from here on, so this is
                    // where it becomes what plays — and where its own
                    // ReplayGain takes over, within the time the message
                    // takes to reach this thread.
                    let handed_off = stream_started(&mut lock_state(&state));
                    if let Some(path) = handed_off {
                        apply_gain(&pb, &state, Some(&path));
                    }
                }
                gst::MessageView::Eos(_) => {
                    crate::trace("EOS message received from the pipeline");
                    let next = advance_or_repeat(&mut lock_state(&state));
                    match next {
                        Some(item) => {
                            let _ = load_item(&pb, &state, &item, gst::ClockTime::ZERO, gst::State::Playing);
                        }
                        None => {
                            pb.set_state(gst::State::Null).ok();
                            finished(&mut lock_state(&state), Rest::AtTheEnd);
                        }
                    }
                }
                _ => {}
            }
            glib::ControlFlow::Continue
        });
        match watch {
            Ok(guard) => {
                let _ = self.bus_watch.set(guard);
            }
            Err(e) => eprintln!("cratesound: could not watch the pipeline's bus: {e}"),
        }
    }

    /// Loads `item` with its own ReplayGain already applied, so that the
    /// first moment of it is heard at its own level.
    fn load(&self, item: &QueueItem, offset: gst::ClockTime, target: gst::State) -> Result<()> {
        load_item(&self.playbin, &self.state, item, offset, target)
    }

    /// Replaces the whole queue and starts playing from `start_index`.
    pub fn set_queue(&self, items: Vec<QueueItem>, start_index: usize) -> Result<()> {
        match self.set_queue_internal(items, start_index) {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => Ok(()),
        }
    }

    /// Like `set_queue`, but loads the track paused at `position`
    /// instead of playing it immediately — used to restore a session on
    /// startup without audio starting the moment the window appears.
    /// `position` is relative to the queue item's own start (already
    /// trim-relative for a cue track), matching what `Player::position`
    /// itself reports.
    ///
    /// With no `start_index` the Queue is put back and nothing is loaded:
    /// nothing in it was playing. Loading the first entry would open the
    /// window on a track nobody had been listening to, and Play would
    /// start it.
    ///
    /// `order` is the order of play the session kept: a shuffled Queue
    /// comes back in the order the panel showed, not shuffled again.
    /// Anything that is not an order of exactly these entries is not
    /// used, and a new one is made.
    pub fn restore_queue(&self, items: Vec<QueueItem>, start_index: Option<usize>, order: Option<Vec<usize>>, position: gst::ClockTime) -> Result<()> {
        let item = {
            let mut st = lock_state(&self.state);
            st.scoped = None;
            st.queue = items;
            st.play_order = match order.filter(|o| is_an_order_of(o, st.queue.len())) {
                Some(order) if st.shuffle => order,
                _ => build_order(st.queue.len(), st.shuffle, start_index),
            };
            st.position_in_order = start_index.and_then(|start| st.play_order.iter().position(|&i| i == start));
            let item = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).cloned();
            now_loading(&mut st, item.clone());
            item
        };
        match item {
            Some(item) => self.load(&item, position, gst::State::Paused),
            None => Ok(()),
        }
    }

    /// Like `play_scoped`, paused at `position`: the session's track from
    /// the tree, put back at launch with its album around it.
    pub fn restore_scoped(&self, items: Vec<QueueItem>, start_index: usize, position: gst::ClockTime) -> Result<()> {
        match self.scope_internal(items, start_index) {
            Some(item) => self.load(&item, position, gst::State::Paused),
            None => Ok(()),
        }
    }

    /// The track playing from the library tree, when that is what plays
    /// rather than a Queue entry — what the session keeps of it.
    pub fn playing_from_the_tree(&self) -> Option<QueueItem> {
        let st = lock_state(&self.state);
        if st.position_in_order.is_some() || st.scoped.is_none() {
            return None;
        }
        st.now_playing.clone()
    }

    /// Replaces the queue with `items` in a freshly randomized order and
    /// starts playing — the action behind "Shuffle Play" on an artist,
    /// album, or the whole library. Unlike `set_queue`, no particular
    /// item is pinned to play first: the whole order is random.
    ///
    /// The list itself is shuffled, so the Queue panel shows the order it
    /// plays in, and the shuffle mode is left as it was set. Switching the
    /// mode on and leaving it on — saved, and back at every launch — would
    /// make every album played afterwards come in a random order unless
    /// somebody noticed the button and switched it off.
    pub fn play_shuffled(&self, items: Vec<QueueItem>) -> Result<()> {
        let item = {
            let mut st = lock_state(&self.state);
            let mut items = items;
            items.shuffle(&mut rand::thread_rng());
            st.scoped = None;
            st.queue = items;
            st.play_order = build_order(st.queue.len(), st.shuffle, None);
            start_from_beginning(&mut st)
        };
        match item {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => Ok(()),
        }
    }

    /// Plays `items[start_index]` with Next/Previous browsing the rest
    /// of `items`, entirely independent of the Queue, which is left
    /// completely untouched. Used when double-clicking a track in the
    /// library tree: `items` is that track's whole album, so
    /// Next/Previous behave as expected without requiring the album to
    /// be queued up first.
    pub fn play_scoped(&self, items: Vec<QueueItem>, start_index: usize) -> Result<()> {
        match self.scope_internal(items, start_index) {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => Ok(()),
        }
    }

    fn scope_internal(&self, items: Vec<QueueItem>, start_index: usize) -> Option<QueueItem> {
        let mut st = lock_state(&self.state);
        st.position_in_order = None;
        let item = if items.is_empty() {
            st.scoped = None;
            None
        } else {
            let clamped = start_index.min(items.len() - 1);
            let item = items[clamped].clone();
            st.scoped = Some((items, clamped));
            Some(item)
        };
        now_loading(&mut st, item.clone());
        item
    }

    fn set_queue_internal(&self, items: Vec<QueueItem>, start_index: usize) -> Option<QueueItem> {
        let mut st = lock_state(&self.state);
        st.scoped = None;
        st.queue = items;
        st.play_order = build_order(st.queue.len(), st.shuffle, Some(start_index));
        st.position_in_order = st.play_order.iter().position(|&i| i == start_index);
        let item = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).cloned();
        now_loading(&mut st, item.clone());
        item
    }

    /// Appends to the Queue without affecting playback at all — nothing
    /// starts if nothing is currently playing, since the Queue is
    /// purely a list until the user acts on it.
    pub fn enqueue(&self, item: QueueItem) {
        let mut st = lock_state(&self.state);
        st.queue.push(item);
        let new_idx = st.queue.len() - 1;
        st.play_order.push(new_idx);
    }

    /// Removes one item from the Queue by its stable queue-order index.
    /// Never touches playback — even removing the entry for the track
    /// currently playing leaves the audio running; only future
    /// Next/Previous navigation is affected, picking up as if that
    /// entry had never been there.
    pub fn remove_from_queue(&self, queue_index: usize) {
        remove_from_queue_in(&mut lock_state(&self.state), queue_index);
    }

    /// Moves the entry at place `from` of the order of play to place
    /// `to` — the places the Queue panel shows, which is the order of
    /// play. Never touches playback.
    pub fn move_in_play_order(&self, from: usize, to: usize) {
        move_in_play_order_in(&mut lock_state(&self.state), from, to);
    }

    /// The Queue in the order it plays, each entry with its index in the
    /// Queue: what the Queue panel shows and a saved playlist keeps.
    /// Under shuffle the Queue's own order is not the order anything
    /// plays in, so it is not what the panel shows.
    pub fn queue_in_play_order(&self) -> Vec<(usize, QueueItem)> {
        let st = lock_state(&self.state);
        st.play_order.iter().filter_map(|&i| st.queue.get(i).map(|item| (i, item.clone()))).collect()
    }

    /// The order of play, as Queue indices — what the session keeps, so
    /// that a shuffled Queue comes back in the order it was shown in.
    pub fn play_order(&self) -> Vec<usize> {
        lock_state(&self.state).play_order.clone()
    }

    /// Jumps directly to a specific queue-order index — used by the
    /// Queue panel's "play this" action — and starts playing it
    /// immediately.
    pub fn jump_to_queue_index(&self, queue_index: usize) -> Result<()> {
        let item = {
            let mut st = lock_state(&self.state);
            // The order goes on from the entry chosen, shuffled or not: the
            // Queue panel shows the order of play, and a row chosen in
            // it plays what is shown after it.
            let Some(pos) = st.play_order.iter().position(|&i| i == queue_index) else { return Ok(()) };
            st.scoped = None;
            st.position_in_order = Some(pos);
            let item = st.queue.get(queue_index).cloned();
            now_loading(&mut st, item.clone());
            item
        };
        match item {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => Ok(()),
        }
    }

    /// Clears the Queue list itself. Does not stop playback if something
    /// is currently playing, consistent with removing from the Queue
    /// never interrupting audio — it only removes future Next/Previous
    /// targets.
    pub fn clear_queue(&self) {
        let mut st = lock_state(&self.state);
        st.queue.clear();
        st.play_order.clear();
        st.position_in_order = None;
        st.cursor_before = false;
    }

    /// Play with nothing loaded: the track Stop stopped, the album that
    /// ran to its end from its first track, or else the Queue from its
    /// first entry in play order (see `start_again`).
    ///
    /// Returns `Ok(false)` when there is genuinely nothing to start — the
    /// caller can then leave the transport alone rather than reporting a
    /// failure, since an empty Queue is a normal state, not an error.
    pub fn play_from_rest(&self) -> Result<bool> {
        let item = start_again(&mut lock_state(&self.state));
        match item {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing).map(|()| true),
            None => Ok(false),
        }
    }

    pub fn pause(&self) -> Result<()> {
        lock_state(&self.state).playing_wanted = false;
        self.playbin.set_state(gst::State::Paused).map_err(|e| anyhow!(e.to_string()))?;
        Ok(())
    }

    pub fn resume(&self) -> Result<()> {
        lock_state(&self.state).playing_wanted = true;
        self.playbin.set_state(gst::State::Playing).map_err(|e| anyhow!(e.to_string()))?;
        Ok(())
    }

    pub fn stop(&self) -> Result<()> {
        self.playbin.set_state(gst::State::Null).map_err(|e| anyhow!(e.to_string()))?;
        finished(&mut lock_state(&self.state), Rest::ByHand);
        Ok(())
    }

    /// Whether Next/Previous have anywhere to go right now: queue-based
    /// navigation, or an album-scoped context from double-clicking a
    /// track (see `play_scoped`). `false` only when nothing at all is
    /// playing, which the UI uses to grey out Next/Previous rather than
    /// have them silently do nothing.
    pub fn has_navigable_context(&self) -> bool {
        let st = lock_state(&self.state);
        st.position_in_order.is_some() || st.scoped.is_some()
    }

    pub fn next(&self) -> Result<()> {
        let next = {
            let mut st = lock_state(&self.state);
            if st.position_in_order.is_none() && st.scoped.is_none() {
                return Ok(()); // nothing playing, no defined "next"
            }
            // An explicit "Next" always advances, even with Repeat Track on
            // — repeat-track should only affect what happens automatically
            // at end-of-stream, not an intentional manual skip.
            let saved_repeat = st.repeat;
            if saved_repeat == RepeatMode::Track {
                st.repeat = RepeatMode::Off;
            }
            let next = advance_or_repeat(&mut st);
            st.repeat = saved_repeat;
            next
        };
        match next {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => {
                self.playbin.set_state(gst::State::Null).map_err(|e| anyhow!(e.to_string()))?;
                finished(&mut lock_state(&self.state), Rest::AtTheEnd);
                Ok(())
            }
        }
    }

    pub fn previous(&self) -> Result<()> {
        let item = step_back(&mut lock_state(&self.state));
        match item {
            Some(item) => self.load(&item, gst::ClockTime::ZERO, gst::State::Playing),
            None => Ok(()),
        }
    }

    /// Sets the user's volume. This is the value the slider shows and
    /// the value persisted across sessions; any ReplayGain adjustment
    /// is applied underneath it (see `pipeline_volume`), so
    /// normalisation never makes the slider move on its own.
    pub fn set_volume(&self, linear: f64) {
        // `clamp` passes `NaN` through unchanged, and MPRIS lets any
        // program on the session bus write `Volume`. A value that is not
        // a number is not a volume: it is refused, as the MPRIS
        // specification lets a player refuse a write it cannot honour.
        if !linear.is_finite() {
            return;
        }
        let mut st = lock_state(&self.state);
        st.user_volume = linear.clamp(0.0, 1.0);
        push_volume(&self.playbin, &st);
    }

    pub fn volume(&self) -> f64 {
        lock_state(&self.state).user_volume
    }

    /// Turns ReplayGain normalisation on or off, taking effect at once
    /// for the track already playing.
    pub fn set_replaygain(&self, enabled: bool) {
        let playing = {
            let mut st = lock_state(&self.state);
            st.replaygain_enabled = enabled;
            st.now_playing.as_ref().map(|i| i.path.clone())
        };
        apply_gain(&self.playbin, &self.state, playing.as_deref());
    }

    /// Seeks to `position` measured from the start of the current queue
    /// item — already trim-relative, the same frame of reference
    /// `Player::position`/`Player::duration` use. For a cue track, the
    /// trim's end bound is re-applied too, since a plain seek would
    /// otherwise clear it and let playback run past the virtual track's
    /// boundary into whatever comes next in the physical file.
    pub fn seek(&self, position: gst::ClockTime) -> Result<()> {
        let trim = {
            let mut st = lock_state(&self.state);
            st.last_seek_at = Some(std::time::Instant::now());
            st.now_playing.as_ref().and_then(|i| i.trim)
        };
        seek_with_trim(&self.playbin, trim, position)
    }

    /// Position within the current queue item — already adjusted for a
    /// cue track's start offset, so `0` means the start of this virtual
    /// track, not the start of the physical file.
    pub fn position(&self) -> Option<gst::ClockTime> {
        let raw = self.playbin.query_position::<gst::ClockTime>()?;
        let trim_start = self.current_item().and_then(|i| i.trim).map(|(s, _)| s).unwrap_or(gst::ClockTime::ZERO);
        Some(raw.saturating_sub(trim_start))
    }

    /// Duration of the current queue item — for a cue track, the length
    /// of just that virtual track, not the whole underlying file.
    pub fn duration(&self) -> Option<gst::ClockTime> {
        let trim = self.current_item().and_then(|i| i.trim);
        match trim {
            Some((start, Some(end))) => Some(end.saturating_sub(start)),
            Some((start, None)) => self.playbin.query_duration::<gst::ClockTime>().map(|d| d.saturating_sub(start)),
            None => self.playbin.query_duration::<gst::ClockTime>(),
        }
    }

    pub fn is_playing(&self) -> bool {
        self.playbin.current_state() == gst::State::Playing
    }

    /// The way on when the pipeline stops without saying so.
    ///
    /// The bus watch hears an end of stream (see `bus_watch`); two stops
    /// post nothing, and this is the way on from them:
    ///
    /// - a prepared hand-off whose file failed to open
    ///   (`failed_hand_off`): the track playing goes on to its end and
    ///   the pipeline waits there, playing nothing, for ever;
    /// - a track that stops moving within a moment of its end.
    ///
    /// Polled by the window's half-second timer. A stall is a position
    /// that has not moved since the last look; near the end and still
    /// moving is a track playing its last moments. With nothing failed,
    /// it acts only when no hand-off is waiting or coming, so it never
    /// stands in the way of a working gapless transition.
    ///
    /// It acts once per stall and needs no mark to remember it did: what
    /// it does either loads a track, which starts the watch afresh, or
    /// stops the pipeline, which the first line below then sees.
    pub fn check_stalled_completion(&self) {
        const NEAR_END_MARGIN: gst::ClockTime = gst::ClockTime::from_mseconds(300);

        if !self.is_playing() {
            return;
        }
        let Some(pos) = self.position() else { return };
        let dur = self.duration();
        let next = {
            let mut st = lock_state(&self.state);
            let near_end = dur.is_some_and(|dur| dur.nseconds() > 0 && pos + NEAR_END_MARGIN >= dur);
            // After a hand-off failed, the track playing stopping anywhere
            // is its end: the error may have been its own.
            if !near_end && st.failed_hand_off.is_none() {
                st.near_end_position = None;
                return;
            }
            let stalled = has_stalled(st.near_end_position, pos);
            st.near_end_position = Some(pos);
            if !stalled {
                return;
            }
            // A seek that lands near the end of a track is a deliberate
            // action, not the track running out — give the pipeline a
            // moment to settle there before this is willing to treat that
            // position as a finished track.
            if st.last_seek_at.is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(1200)) {
                return;
            }
            if st.now_playing.is_none() {
                return;
            }
            if let Some(failed) = st.failed_hand_off.take() {
                // The failed file is where the cursor goes, so that the way
                // on is counted from it and it is not tried again.
                let failed_item = failed.item().clone();
                commit_gapless(&mut st, failed);
                crate::trace("stalled after a failed hand-off — going on past it");
                advance_or_repeat(&mut st).filter(|next| !gives_up_after_error(&st, Some(&failed_item), next))
            } else {
                if !st.pending_gapless.is_empty() || peek_gapless_advance(&st).is_some() {
                    return;
                }
                crate::trace("stalled at the end with no end of stream — going on");
                advance_or_repeat(&mut st)
            }
        };
        match next {
            Some(item) => {
                let _ = self.load(&item, gst::ClockTime::ZERO, gst::State::Playing);
            }
            None => {
                self.playbin.set_state(gst::State::Null).ok();
                finished(&mut lock_state(&self.state), Rest::AtTheEnd);
            }
        }
    }

    pub fn set_repeat(&self, mode: RepeatMode) {
        lock_state(&self.state).repeat = mode;
    }

    /// Toggles shuffle for the existing queue order, permuting
    /// `play_order` in place. Separate from `play_shuffled`, which
    /// builds a brand new shuffled queue from scratch — this only
    /// changes the order Next/Previous walk through whatever is already
    /// queued.
    pub fn set_shuffle(&self, on: bool) {
        set_shuffle_in(&mut lock_state(&self.state), on);
    }

    /// What's actually loaded in the pipeline right now — the single
    /// source of truth for "now playing" display, independent of Queue
    /// bookkeeping (see the module-level docs above).
    pub fn current_item(&self) -> Option<QueueItem> {
        lock_state(&self.state).now_playing.clone()
    }

    /// Index of the currently playing track within `queue_snapshot`'s
    /// order — `None` whenever a standalone track is playing, since it
    /// isn't necessarily in the Queue at all. The Queue panel uses this
    /// to know not to highlight any row.
    pub fn current_queue_index(&self) -> Option<usize> {
        current_queue_index_in(&lock_state(&self.state))
    }

    pub fn repeat(&self) -> RepeatMode {
        lock_state(&self.state).repeat
    }

    pub fn shuffle(&self) -> bool {
        lock_state(&self.state).shuffle
    }

    pub fn queue_snapshot(&self) -> Vec<QueueItem> {
        lock_state(&self.state).queue.clone()
    }
}

/// The Queue entry the cursor is on, when it is what plays. The cursor
/// can rest on an entry that is not: the playing entry removed from the
/// end of the order leaves it on the one before, and a hand-off whose
/// track had left the Queue leaves it where it was. Taken as playing,
/// that entry would be drawn as playing in the panel, and a session saved
/// then would restore onto it.
fn current_queue_index_in(st: &Inner) -> Option<usize> {
    if st.cursor_before {
        return None; // what plays has left the Queue
    }
    let index = st.position_in_order.and_then(|p| st.play_order.get(p)).copied()?;
    let (entry, playing) = (st.queue.get(index)?, st.now_playing.as_ref()?);
    (entry.path == playing.path && entry.trim == playing.trim).then_some(index)
}

/// See [`Player::load`]. A free function because the bus watch and the
/// streaming thread reach the pipeline through a weak reference and the
/// shared state, not through `Player`.
fn load_item(playbin: &gst::Element, state: &Mutex<Inner>, item: &QueueItem, offset: gst::ClockTime, target: gst::State) -> Result<()> {
    // The old stream is stopped before anything else. Until it is, its
    // streaming thread can still ask for a hand-off — `about-to-finish`
    // coming while the new track's tags are read below — counted from
    // the new track's place, and the new track's start would then commit it.
    playbin.set_state(gst::State::Null).ok();
    let seen = {
        let mut st = lock_state(state);
        st.pending_gapless.clear();
        st.start_heard = false;
        st.failed_hand_off = None;
        st.playing_wanted = target == gst::State::Playing;
        st.collection_at.clone()
    };
    apply_gain(playbin, state, Some(&item.path));
    apply_load(playbin, &item.path, item.trim, offset, target, &seen)
}

/// Reads the ReplayGain of `path` — none when normalisation is off or
/// nothing is there — keeps it, and hands the pipeline its product with
/// the volume set on the slider. The tags are read with the lock let go: the
/// streaming thread takes the same lock for the gapless hand-off.
fn apply_gain(playbin: &gst::Element, state: &Mutex<Inner>, path: Option<&Path>) {
    let enabled = lock_state(state).replaygain_enabled;
    let multiplier = match (enabled, path) {
        (true, Some(path)) => crate::panic_guard::guard(path.display(), || crate::replaygain::read(path)).map(|info| info.multiplier()).unwrap_or(1.0),
        _ => 1.0,
    };
    let mut st = lock_state(state);
    st.replaygain_multiplier = multiplier;
    push_volume(playbin, &st);
}

fn push_volume(playbin: &gst::Element, st: &Inner) {
    playbin.set_property("volume", pipeline_volume(st.user_volume, st.replaygain_multiplier));
}

/// What the pipeline is told: the user's volume times the ReplayGain
/// multiplier, in the range playbin takes (0 to 10). The ceiling is
/// playbin's and not 1.0: a quiet track's positive gain, already held
/// under its peak and under +12 dB by `ReplayGainInfo`, is what makes it
/// as loud as the loud ones.
fn pipeline_volume(user: f64, gain: f64) -> f64 {
    (user * gain).clamp(0.0, 10.0)
}

/// Shared seek logic: `position` is relative to `trim`'s start (or to
/// file-zero when there's no trim), and the trim's end bound, if any, is
/// always re-applied so a mid-track seek can't escape a cue track's
/// range.
fn seek_with_trim(playbin: &gst::Element, trim: Option<TrimRange>, position: gst::ClockTime) -> Result<()> {
    let trim_start = trim.map(|(s, _)| s).unwrap_or(gst::ClockTime::ZERO);
    // Saturating: `position` can come from a saved session file, and a
    // `ClockTime` sum that overflows panics.
    let target = trim_start.saturating_add(position);
    let (end_type, end_val) = match trim.and_then(|(_, e)| e) {
        Some(e) => (gst::SeekType::Set, e),
        None => (gst::SeekType::None, gst::ClockTime::ZERO),
    };
    playbin.seek(1.0, gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::SeekType::Set, target, end_type, end_val).map_err(|e| anyhow!(e.to_string()))
}

/// Loads `path` into `playbin`, applies `trim` (if any) offset by
/// `extra_offset` (used for session restore: "resume N seconds into
/// this track"), and leaves the pipeline in `target_state` (Paused or
/// Playing). Always passes through Paused-with-preroll first — required
/// for the seek to land reliably, and negligible overhead for local
/// files even when the caller wants Playing.
fn apply_load(playbin: &gst::Element, path: &Path, trim: Option<TrimRange>, extra_offset: gst::ClockTime, target_state: gst::State, seen: &AtomicU64) -> Result<()> {
    let uri = glib::filename_to_uri(path, None).map_err(|e| anyhow!(e.to_string()))?;
    // Waits until PAUSED-with-preroll is actually reached, since a seek
    // issued too early can be silently dropped; local files preroll in
    // milliseconds. **A preparation lost**: GStreamer's `playbin3`
    // (1.28) switches the file's reading side on before its decoding
    // side, and under load the reading side's thread can push the first
    // sound into a decoder not yet ready, which drops it; the pipeline
    // then waits for an end that never fills, at Ready with Paused
    // pending. Waited out for 5 s and stepped to Playing on top of it, it
    // can deadlock against the reading thread (two listening tests in four
    // runs of the suite under heavy load). The sign of it, and of nothing
    // else: the file's streams are found and still nothing is ready 1 s
    // on. Then the file is loaded
    // again, twice at most. A file slow to come (a disk spinning up) has
    // not had its streams found yet, so it is waited for, up to 15 s.
    for attempt in 0..3 {
        playbin.set_state(gst::State::Null).ok();
        seen.store(0, Ordering::SeqCst);
        playbin.set_property("uri", uri.as_str());
        playbin.set_state(gst::State::Paused).map_err(|e| anyhow!("failed to prepare playback: {e}"))?;
        let began = std::time::Instant::now();
        let lost = loop {
            let (got, _, _) = playbin.state(gst::ClockTime::from_mseconds(50));
            if got != Ok(gst::StateChangeSuccess::Async) {
                // Ready, or failed: a failure is the bus watch's to answer.
                break false;
            }
            let found = seen.load(Ordering::SeqCst);
            if found > 0 && epoch().elapsed().as_millis() as u64 + 1 > found + 1000 {
                break true;
            }
            if began.elapsed() > std::time::Duration::from_secs(15) {
                return Err(anyhow!("{} was not ready to play after 15 s", path.display()));
            }
        };
        if !lost {
            break;
        }
        if attempt == 2 {
            return Err(anyhow!("{} lost its preparation three times", path.display()));
        }
        eprintln!("cratesound: {} found its streams but was not ready 1 s on; loading it again", path.display());
    }
    if trim.is_some() || extra_offset > gst::ClockTime::ZERO {
        seek_with_trim(playbin, trim, extra_offset)?;
    }
    if target_state == gst::State::Playing {
        playbin.set_state(gst::State::Playing).map_err(|e| anyhow!("failed to start playback: {e}"))?;
    }
    Ok(())
}

/// Whether there's a "plain next" item — linear queue advance, or
/// linear album-scoped advance, with no Repeat Track loop and no seek
/// needed — that's safe to gaplessly pre-set via `about-to-finish`'s
/// sanctioned "set the uri property" pattern. Deliberately narrow:
/// Album/Playlist-repeat wraparound, and anything needing a seek (a cue
/// track's trim), are left for the end-of-stream bus handler instead,
/// which can safely perform a full pipeline reload — see `Player::new`
/// for why `about-to-finish` itself can't.
#[derive(Debug)]
enum GaplessCommit {
    Queue(usize, QueueItem),
    Scoped(usize, QueueItem),
}

impl GaplessCommit {
    fn item(&self) -> &QueueItem {
        match self {
            GaplessCommit::Queue(_, item) | GaplessCommit::Scoped(_, item) => item,
        }
    }
}

/// A `StreamStart` reached this thread: the loaded track's own, the
/// first time after a load, and after that a hand-off being heard.
/// Returns the file a hand-off made what plays, whose ReplayGain is the
/// caller's to apply.
fn stream_started(st: &mut Inner) -> Option<PathBuf> {
    st.consecutive_errors = 0;
    if !std::mem::replace(&mut st.start_heard, true) {
        return None;
    }
    let commit = st.pending_gapless.pop_front()?;
    Some(commit_gapless(st, commit))
}

/// The hand-off `about-to-finish` prepared, made true now that the new
/// stream is heard. Returns the file now playing. Hand-offs prepared
/// after it stay waiting: each has a start of its own to come.
fn commit_gapless(st: &mut Inner, commit: GaplessCommit) -> PathBuf {
    let path = commit.item().path.clone();
    match commit {
        GaplessCommit::Queue(pos, item) => {
            // The Queue can be edited, or its order shuffled again, in the
            // seconds between a hand-off being prepared and heard, and the
            // position it was prepared at may hold another entry by then.
            // The cursor goes where this track still is; where it is no
            // longer in the Queue it stays, and Next goes on from there.
            let holds = |p: usize| st.play_order.get(p).and_then(|&i| st.queue.get(i)).is_some_and(|q| q.path == item.path && q.trim == item.trim);
            if let Some(found) = std::iter::once(pos).chain(0..st.play_order.len()).find(|&p| holds(p)) {
                st.position_in_order = Some(found);
                st.cursor_before = false;
            }
            st.now_playing = Some(item);
        }
        GaplessCommit::Scoped(pos, item) => {
            if let Some((_, at)) = st.scoped.as_mut() {
                *at = pos;
            }
            st.now_playing = Some(item);
        }
    }
    st.near_end_position = None;
    path
}

/// Whether a track near its end has stopped moving. Near the end alone
/// is every track's last moments: acting on that would cut up to 300 ms
/// off every track with nothing gapless after it — each cue-sheet
/// boundary, Repeat Track, every wrap — and reload. A stall is a position that
/// has not moved since the last look, half a second ago.
fn has_stalled(last_seen: Option<gst::ClockTime>, now: gst::ClockTime) -> bool {
    const STILL: gst::ClockTime = gst::ClockTime::from_mseconds(50);
    last_seen.is_some_and(|last| now <= last.saturating_add(STILL))
}

fn peek_gapless_advance(st: &Inner) -> Option<GaplessCommit> {
    if st.repeat == RepeatMode::Track {
        return None;
    }
    // Counted on from the last hand-off still waiting to be heard, when
    // there is one: that is the track the pipeline is now reading. From
    // what was last heard, a track shorter than the read-ahead would be
    // its own successor, and play three times.
    let (queue_next, scoped_from) = match st.pending_gapless.back() {
        Some(GaplessCommit::Queue(pos, item)) => (Some((pos + 1, Some(&item.album_path))), None),
        Some(GaplessCommit::Scoped(pos, _)) => (None, Some(*pos)),
        None => {
            let current_album = if st.cursor_before { st.now_playing.as_ref() } else { st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)) }.map(|q| &q.album_path);
            (st.position_in_order.map(|pos| (if st.cursor_before { pos } else { pos + 1 }, current_album)), st.scoped.as_ref().map(|(_, pos)| *pos))
        }
    };
    if let Some((next_pos, current_album)) = queue_next {
        let &next_idx = st.play_order.get(next_pos)?;
        let item = st.queue.get(next_idx)?.clone();
        if item.trim.is_some() {
            return None;
        }
        // Repeat Album must never leave the album it is repeating. The
        // next entry in `play_order` is only a valid gapless target if
        // it belongs to the same album as what is playing now; crossing
        // that boundary is the wrap case, which needs a full reload and
        // is left to `advance_index` on the end-of-stream path.
        //
        // Without this check the gapless path silently overrides the
        // album-boundary logic in `advance_index`: `about-to-finish`
        // fires *before* end-of-stream, so it commits the next album's
        // first track and `advance_index` never gets to run. See the
        // test `repeat_album_never_gaplessly_crosses_into_
        // the_next_album` below.
        if st.repeat == RepeatMode::Album && current_album != Some(&item.album_path) {
            return None;
        }
        return Some(GaplessCommit::Queue(next_pos, item));
    }
    if let (Some(pos), Some((items, _))) = (scoped_from, &st.scoped) {
        let next_pos = pos + 1;
        let item = items.get(next_pos)?.clone();
        if item.trim.is_some() {
            return None;
        }
        return Some(GaplessCommit::Scoped(next_pos, item));
    }
    None
}

/// Whether the error handler should stop rather than load `next`: the
/// same entry that just failed (Repeat Track), or more errors in a row
/// than there are entries to try (every file in a repeated list broken).
fn gives_up_after_error(st: &Inner, failed: Option<&QueueItem>, next: &QueueItem) -> bool {
    let same = failed.is_some_and(|f| f.path == next.path && f.trim == next.trim);
    let entries = st.scoped.as_ref().map_or(st.queue.len(), |(items, _)| items.len());
    same || st.consecutive_errors > entries
}

/// Advances to the next track — queue-based if `position_in_order` is
/// active, otherwise within the current album-scoped context (see
/// `Player::play_scoped`) if one is active, otherwise nothing to do.
/// Updates whichever position field is relevant along with
/// `now_playing`, returning what should be loaded next, if anything.
fn advance_or_repeat(st: &mut Inner) -> Option<QueueItem> {
    let result = if st.position_in_order.is_some() {
        advance_index(st)
    } else if st.scoped.is_some() {
        advance_scoped(st)
    } else {
        None
    };
    if std::env::var_os("CRATESOUND_TRACE").is_some() {
        crate::trace(&format!(
            "advance_or_repeat -> {:?} (queue_pos={:?}, scoped_pos={:?}, repeat={:?})",
            result.as_ref().map(|i| i.display.as_str()),
            st.position_in_order,
            st.scoped.as_ref().map(|(items, pos)| format!("{pos}/{}", items.len())),
            st.repeat
        ));
    }
    // The end of an album played from the tree is the end, as the end of
    // the Queue is (`advance_index` lets go of its position).
    // Play starts that album again from its first track.
    if result.is_none() {
        if let Some((items, _)) = st.scoped.take() {
            st.at_rest = Some(AtRest::Scoped(items, 0));
        }
    }
    // Whatever this returns is about to be loaded — see `now_loading`.
    now_loading(st, result.clone());
    result
}

/// The Queue's first entry in play order, made the current one — what
/// Play starts with nothing loaded, and where Shuffle Play begins.
fn start_from_beginning(st: &mut Inner) -> Option<QueueItem> {
    let item = st.play_order.first().and_then(|&i| st.queue.get(i)).cloned()?;
    st.scoped = None;
    st.position_in_order = Some(0);
    now_loading(st, Some(item.clone()));
    Some(item)
}

/// A new play order for the Queue, shuffled or not, that keeps the
/// entry the cursor is on.
fn set_shuffle_in(st: &mut Inner, on: bool) {
    st.shuffle = on;
    let current = st.position_in_order.and_then(|p| st.play_order.get(p)).copied();
    st.play_order = build_order(st.queue.len(), on, current);
    st.position_in_order = current.and_then(|c| st.play_order.iter().position(|&i| i == c));
}

/// Steps back one track — queue-based if that is what is active,
/// otherwise within the album-scoped context (see
/// [`Player::play_scoped`]) — and returns what should be loaded, if
/// anything.
///
/// The mirror of [`advance_or_repeat`], and a free function over
/// `Inner` for the same reason: this is index arithmetic with several
/// corners (the first track, an empty queue, wrapping under repeat) and
/// inline in a method it could not be tested without a live GStreamer
/// pipeline.
///
/// At the first track, Playlist repeat wraps to the last; scoped
/// playback wraps under Album repeat too, since there the album *is*
/// the list. Otherwise the first track stays where it is and is simply
/// restarted, which is what pressing Previous at the start of a record
/// should do.
fn step_back(st: &mut Inner) -> Option<QueueItem> {
    if let Some(pos) = st.position_in_order {
        if pos > 0 {
            st.position_in_order = Some(pos - 1);
        } else if st.repeat == RepeatMode::Playlist && !st.play_order.is_empty() {
            st.position_in_order = Some(st.play_order.len() - 1);
        }
        let item = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).cloned();
        now_loading(st, item.clone());
        return item;
    }
    if let Some((items, pos)) = st.scoped.clone() {
        let new_pos = if pos > 0 {
            pos - 1
        } else if matches!(st.repeat, RepeatMode::Album | RepeatMode::Playlist) && !items.is_empty() {
            items.len() - 1
        } else {
            pos
        };
        let item = items.get(new_pos).cloned();
        st.scoped = Some((items, new_pos));
        now_loading(st, item.clone());
        return item;
    }
    None // nothing playing, so no defined "previous"
}

/// Moves within the current album-scoped list, honoring repeat mode.
/// Assumes `st.scoped` is `Some`; callers check via `advance_or_repeat`.
fn advance_scoped(st: &mut Inner) -> Option<QueueItem> {
    let (items, pos) = st.scoped.clone()?;
    if items.is_empty() {
        st.scoped = None;
        return None;
    }
    // Every mode is named rather than tested with `if`, so that adding a
    // fifth one is a compile error here instead of silently behaving like
    // `Off`.
    match st.repeat {
        RepeatMode::Track => return items.get(pos).cloned(),
        RepeatMode::Off | RepeatMode::Album | RepeatMode::Playlist => {}
    }
    if pos + 1 < items.len() {
        let item = items[pos + 1].clone();
        st.scoped = Some((items, pos + 1));
        return Some(item);
    }
    // Reaching the end of the album: Album and Playlist repeat both just
    // mean "loop this list" in a scoped, queue-free context.
    match st.repeat {
        RepeatMode::Album | RepeatMode::Playlist => {
            let item = items[0].clone();
            st.scoped = Some((items, 0));
            Some(item)
        }
        // `Track` already returned above; `Off` stops at the end.
        RepeatMode::Off | RepeatMode::Track => None,
    }
}

/// The index bookkeeping behind [`Player::remove_from_queue`], as a
/// free function over `Inner`.
///
/// Split out from the method so it can be property-tested directly:
/// exercising it through `Player` would need a live GStreamer pipeline,
/// and this is pure arithmetic over indices, which is exactly the part
/// worth testing exhaustively.
fn remove_from_queue_in(st: &mut Inner, queue_index: usize) {
    if queue_index >= st.queue.len() {
        return;
    }
    let removed_pos_in_order = st.play_order.iter().position(|&i| i == queue_index);
    st.queue.remove(queue_index);
    st.play_order.retain(|&i| i != queue_index);
    // Every queue index above the removed one shifts down by one, since
    // `Vec::remove` closed the gap in `queue` itself.
    for i in st.play_order.iter_mut() {
        if *i > queue_index {
            *i -= 1;
        }
    }
    st.position_in_order = match (st.position_in_order, removed_pos_in_order) {
        (Some(pos), Some(removed)) if pos == removed => {
            // What follows now sits in the removed entry's slot, and has
            // not been played. At the end of the order there is nothing
            // after it: the cursor stays on the last entry, which has.
            st.cursor_before = pos < st.play_order.len();
            if st.play_order.is_empty() {
                None
            } else {
                Some(pos.min(st.play_order.len() - 1))
            }
        }
        (Some(pos), Some(removed)) if pos > removed => Some(pos - 1),
        (Some(pos), _) => Some(pos),
        (None, _) => None,
    };
}

/// Moves the Queue entry at index `from` to index `to`, the play order
/// following each entry: not shuffled, [`move_in_play_order_in`] moves
/// the list with it. A free function over `Inner`, split out for the
/// same reason as [`remove_from_queue_in`].
/// The bookkeeping behind [`Player::move_in_play_order`]. Not shuffled,
/// the order is the list and the list is moved; shuffled, the order is
/// moved and the list stays. Either way the cursor stays on the entry it
/// was on.
fn move_in_play_order_in(st: &mut Inner, from: usize, to: usize) {
    if !st.shuffle {
        let (Some(&from), Some(&to)) = (st.play_order.get(from), st.play_order.get(to)) else { return };
        move_queue_item_in(st, from, to);
        return;
    }
    if from >= st.play_order.len() || to >= st.play_order.len() || from == to {
        return;
    }
    let tracked = st.position_in_order.and_then(|p| st.play_order.get(p)).copied();
    let entry = st.play_order.remove(from);
    st.play_order.insert(to, entry);
    st.position_in_order = tracked.and_then(|t| st.play_order.iter().position(|&i| i == t));
}

fn move_queue_item_in(st: &mut Inner, from: usize, to: usize) {
    if from >= st.queue.len() || to >= st.queue.len() || from == to {
        return;
    }
    let currently_tracked = st.position_in_order.and_then(|p| st.play_order.get(p)).copied();

    let item = st.queue.remove(from);
    st.queue.insert(to, item);

    // Relabels a queue index for the shift `Vec::remove`+`Vec::insert`
    // just performed on `queue` itself.
    let relabel = |i: usize| -> usize {
        if i == from {
            to
        } else if from < to && i > from && i <= to {
            i - 1
        } else if to < from && i >= to && i < from {
            i + 1
        } else {
            i
        }
    };
    if st.shuffle {
        for idx in st.play_order.iter_mut() {
            *idx = relabel(*idx);
        }
    } else {
        // Not shuffled, the play order is the list as it stands. Relabelled
        // instead, it would keep the old order under new numbers: a row
        // dragged in the panel would change nothing about what plays after
        // what.
        st.play_order = (0..st.queue.len()).collect();
    }
    st.position_in_order = currently_tracked.map(relabel).and_then(|new_idx| st.play_order.iter().position(|&i| i == new_idx));
}

/// Moves to the next track in `play_order`, honoring repeat mode, and
/// returns it, also updating `position_in_order`. Assumes queue-based
/// navigation is active (`position_in_order.is_some()`); callers check
/// that via `advance_or_repeat`; held by `queue_properties` and the tests
/// below.
fn advance_index(st: &mut Inner) -> Option<QueueItem> {
    if st.queue.is_empty() {
        // Clearing the position matters: leaving it set with an empty
        // `play_order` breaks well-formedness (`well_formed` in the
        // tests), which asks that a position always name an entry.
        st.position_in_order = None;
        return None;
    }
    let cur_idx = st.position_in_order.and_then(|p| st.play_order.get(p)).copied();
    if std::mem::take(&mut st.cursor_before) {
        // The playing entry was removed; the one that took its place is
        // next, whatever the repeat mode, since there is nothing left to
        // repeat.
        return cur_idx.and_then(|i| st.queue.get(i)).cloned();
    }

    // Every mode is named rather than tested with `if`. A fifth mode added
    // to `RepeatMode` stops compiling at this line, which is the whole
    // point: the alternative is that it silently inherits plain
    // advance-to-next behaviour and nobody is asked what it should do.
    match st.repeat {
        RepeatMode::Track => return cur_idx.and_then(|i| st.queue.get(i)).cloned(),
        RepeatMode::Album => {
            if let Some(item) = advance_within_album(st, cur_idx) {
                return Some(item);
            }
            // No next track inside this album: fall through to the
            // step-or-stop logic below, exactly as before.
        }
        // `Off` stops at the end of the order, `Playlist` wraps to its
        // start. The `match` below tells those two apart by name.
        RepeatMode::Off | RepeatMode::Playlist => {}
    }

    match st.position_in_order {
        Some(pos) if pos + 1 < st.play_order.len() => {
            st.position_in_order = Some(pos + 1);
            let i = st.play_order[pos + 1];
            st.queue.get(i).cloned()
        }
        _ if st.repeat == RepeatMode::Playlist && !st.play_order.is_empty() => {
            st.position_in_order = Some(0);
            let i = st.play_order[0];
            st.queue.get(i).cloned()
        }
        _ => {
            st.position_in_order = None;
            None
        }
    }
}

/// The `RepeatMode::Album` walk: the next entry of the same album in
/// play order, round to its first once it runs out. `None` means this
/// album has no answer and the caller should fall through to ordinary
/// advance.
///
/// Searched for, not stepped to. With shuffle on, an album's tracks are
/// scattered through the play order; looking only at the very next
/// entry, and going back to the album's first when that one belonged to
/// another album, would play the album's first track over and over
/// whenever its second was not right behind it.
///
/// `.get()` throughout: this runs from the end-of-stream path, where an
/// out-of-bounds panic would end playback outright, and "don't advance"
/// costs nothing next to betting a panic on the invariant.
fn advance_within_album(st: &mut Inner, cur_idx: Option<usize>) -> Option<QueueItem> {
    let album = st.queue.get(cur_idx?)?.album_path.clone();
    let pos = st.position_in_order?;
    let len = st.play_order.len();
    let in_album = |p: usize| st.play_order.get(p).and_then(|&i| st.queue.get(i)).is_some_and(|q| q.album_path == album);
    let next = (1..=len).map(|step| (pos + step) % len).find(|&p| in_album(p))?;
    st.position_in_order = Some(next);
    st.play_order.get(next).and_then(|&i| st.queue.get(i)).cloned()
}

/// Whether `order` holds each of `0..len` exactly once.
fn is_an_order_of(order: &[usize], len: usize) -> bool {
    let mut seen = vec![false; len];
    order.len() == len && order.iter().all(|&i| i < len && !std::mem::replace(&mut seen[i], true))
}

fn build_order(len: usize, shuffle: bool, keep_first: Option<usize>) -> Vec<usize> {
    let mut order: Vec<usize> = (0..len).collect();
    if shuffle {
        let mut rng = rand::thread_rng();
        order.shuffle(&mut rng);
        if let Some(first) = keep_first {
            if let Some(pos) = order.iter().position(|&i| i == first) {
                order.swap(0, pos);
            }
        }
    }
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `ClockTime::from_nseconds` panics on exactly one value —
    /// `u64::MAX`, which is GStreamer's "no time at all" marker — and
    /// that is the value saturating arithmetic produces on overflow.
    /// Every construction from an untrusted number goes through this.
    #[test]
    fn building_a_clock_time_from_an_impossible_number_clamps_instead_of_panicking() {
        assert_eq!(clock_from_nanos(0u64), gst::ClockTime::ZERO);
        assert_eq!(clock_from_nanos(42_000_000_000u64).seconds(), 42);
        assert_eq!(clock_from_nanos(u64::MAX), gst::ClockTime::MAX, "the one value that panics must come back as the largest one that does not");
        assert_eq!(clock_from_nanos(u64::MAX - 1), gst::ClockTime::MAX);
        assert_eq!(clock_from_nanos(u128::MAX), gst::ClockTime::MAX);
    }

    fn item(name: &str) -> QueueItem {
        QueueItem { path: PathBuf::from(format!("/music/{name}")), album_path: PathBuf::from("/music"), display: name.to_string(), title: name.to_string(), artist: "Test Artist".to_string(), album: "Test Album".to_string(), trim: None }
    }

    /// `n` entries, in order, the cursor on the first.
    pub(super) fn fresh_inner(n: usize) -> Inner {
        queue_of((0..n).map(|i| item(&format!("t{i}"))).collect())
    }

    /// The given entries, in order, the cursor on the first.
    fn queue_of(queue: Vec<QueueItem>) -> Inner {
        let mut st = Inner::new();
        st.play_order = (0..queue.len()).collect();
        st.queue = queue;
        st.position_in_order = Some(0);
        st
    }

    // The tests below call `remove_from_queue_in` and
    // `move_queue_item_in` — the functions the application itself uses
    // — rather than a copy of that arithmetic living here. A copy would
    // be identical at the time it was written, and quietly free to stay
    // right while the real one went wrong, since nothing would compare
    // the two.

    /// The hand-off waits for the new stream to be heard: until then the
    /// old track is what plays, and what Next and Previous start from.
    #[test]
    fn a_gapless_hand_off_is_committed_when_the_stream_starts_and_not_before() {
        let mut st = fresh_inner(3);
        let first = st.queue[0].clone();
        now_loading(&mut st, Some(first));
        let commit = peek_gapless_advance(&st).expect("t1 follows t0");
        st.pending_gapless.push_back(commit);
        assert_eq!(st.now_playing.as_ref().map(|i| i.display.as_str()), Some("t0"), "t0 is still what is heard");
        assert_eq!(st.position_in_order, Some(0));
        assert_eq!(stream_started(&mut st), None, "the first start after a load is t0's own");
        assert_eq!(st.now_playing.as_ref().map(|i| i.display.as_str()), Some("t0"));
        assert_eq!(stream_started(&mut st), Some(PathBuf::from("/music/t1")), "the next is the hand-off");
        assert_eq!(st.now_playing.as_ref().map(|i| i.display.as_str()), Some("t1"));
        assert_eq!(st.position_in_order, Some(1));
    }

    /// Next pressed in the seconds between the two plays the next track,
    /// and the prepared hand-off is dropped rather than committed later.
    #[test]
    fn next_before_the_stream_starts_plays_the_next_track_and_drops_the_hand_off() {
        let mut st = fresh_inner(3);
        let first = st.queue[0].clone();
        now_loading(&mut st, Some(first));
        st.pending_gapless.extend(peek_gapless_advance(&st));
        assert_eq!(advance_or_repeat(&mut st).map(|i| i.display), Some("t1".to_string()), "t1 was not skipped");
        assert!(st.pending_gapless.is_empty());
    }

    /// Near the end and still moving is a track playing its last
    /// moments; near the end and not moving is a stall.
    #[test]
    fn only_a_position_that_stopped_moving_is_a_stall() {
        let at = gst::ClockTime::from_mseconds;
        assert!(!has_stalled(None, at(179_800)), "the first look has nothing to compare with");
        assert!(!has_stalled(Some(at(179_700)), at(180_200)), "half a second of music played since");
        assert!(has_stalled(Some(at(179_900)), at(179_900)), "the same place twice");
        assert!(has_stalled(Some(at(179_900)), at(179_930)), "a few milliseconds of jitter is still a stall");
    }

    /// **The premise of the hand-off, asked of GStreamer itself.** The
    /// commit waits for `StreamStart`; if a gapless switch did not post
    /// one, the old title would stay up for the whole next track. Two
    /// short files played through a real playbin into a `fakesink` —
    /// nothing reaches a sound card — must give two.
    #[test]
    fn a_gapless_switch_posts_stream_start() {
        gst::init().unwrap();
        let dir = std::env::temp_dir().join(format!("cratesound_gapless_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let make = |name: &str| {
            let path = dir.join(name);
            let status = std::process::Command::new("gst-launch-1.0").args(["-q", "audiotestsrc", "num-buffers=10", "!", "audioconvert", "!", "wavenc", "!", "filesink", &format!("location={}", path.display())]).status().expect("gst-launch-1.0");
            assert!(status.success());
            glib::filename_to_uri(&path, None).unwrap().to_string()
        };
        let (first, second) = (make("one.wav"), make("two.wav"));

        let playbin = gst::ElementFactory::make("playbin3").build().or_else(|_| gst::ElementFactory::make("playbin").build()).unwrap();
        let sink = gst::ElementFactory::make("fakesink").property("sync", false).build().unwrap();
        playbin.set_property("audio-sink", &sink);
        playbin.set_property("uri", first.as_str());
        let handed_off = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = handed_off.clone();
        playbin.connect("about-to-finish", false, move |values| {
            if !flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let pb = values[0].get::<gst::Element>().unwrap();
                pb.set_property("uri", second.as_str());
            }
            None
        });
        playbin.set_state(gst::State::Playing).unwrap();
        let bus = playbin.bus().unwrap();
        let mut starts = 0;
        let mut ended = false;
        while let Some(msg) = bus.timed_pop(gst::ClockTime::from_seconds(10)) {
            match msg.view() {
                gst::MessageView::StreamStart(_) => starts += 1,
                gst::MessageView::Eos(_) => {
                    ended = true;
                    break;
                }
                gst::MessageView::Error(e) => panic!("the pipeline failed: {}", e.error()),
                _ => {}
            }
        }
        playbin.set_state(gst::State::Null).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(ended, "the two files never finished");
        assert!(handed_off.load(std::sync::atomic::Ordering::SeqCst), "about-to-finish never came");
        assert_eq!(starts, 2, "one StreamStart for each file");
    }

    #[test]
    fn remove_before_current_shifts_position_back() {
        let mut st = fresh_inner(4);
        st.position_in_order = Some(2); // "t2" is current
        remove_from_queue_in(&mut st, 0); // remove "t0", which sits before it
        assert_eq!(st.queue.iter().map(|q| q.display.clone()).collect::<Vec<_>>(), vec!["t1", "t2", "t3"]);
        assert_eq!(st.position_in_order, Some(1)); // still pointing at "t2"
        assert_eq!(st.play_order[st.position_in_order.unwrap()], 1); // queue-index of "t2" is now 1
    }

    #[test]
    fn remove_after_current_leaves_position_untouched() {
        let mut st = fresh_inner(4);
        st.position_in_order = Some(1); // "t1" is current
        remove_from_queue_in(&mut st, 3); // remove "t3", which sits after it
        assert_eq!(st.position_in_order, Some(1));
        assert_eq!(st.play_order[st.position_in_order.unwrap()], 1); // still "t1"
    }

    /// Removing the entry that plays leaves the music running, and Next
    /// then plays what followed it — as if the entry had never been
    /// there. The cursor must not sit on "t2" as though it were playing,
    /// or Next would go to "t3" and "t2" would never be heard.
    #[test]
    fn removing_the_playing_entry_makes_what_followed_it_next() {
        let mut st = fresh_inner(4); // t0 t1 t2 t3
        st.position_in_order = Some(1); // "t1" is current
        remove_from_queue_in(&mut st, 1); // remove "t1" itself
        assert_eq!(st.queue.iter().map(|q| q.display.clone()).collect::<Vec<_>>(), vec!["t0", "t2", "t3"]);
        assert!(st.cursor_before, "nothing in the Queue is playing now");
        assert_eq!(advance_index(&mut st).map(|i| i.display), Some("t2".to_string()));
        assert_eq!(advance_index(&mut st).map(|i| i.display), Some("t3".to_string()), "and on from there");
    }

    /// The gapless path asks the same question and must get the same
    /// answer, or the end of "t1" runs straight into "t3".
    #[test]
    fn the_gapless_path_also_plays_what_followed_the_removed_entry() {
        let mut st = fresh_inner(4);
        st.position_in_order = Some(1);
        remove_from_queue_in(&mut st, 1);
        match peek_gapless_advance(&st) {
            Some(GaplessCommit::Queue(pos, item)) => {
                assert_eq!(item.display, "t2");
                assert_eq!(pos, 1);
            }
            _ => panic!("expected a gapless step to t2"),
        }
    }

    /// Removing the playing entry at the end of the order leaves nothing
    /// after it: Next ends, as it would have.
    #[test]
    fn removing_the_playing_last_entry_leaves_nothing_next() {
        let mut st = fresh_inner(3);
        st.position_in_order = Some(2);
        remove_from_queue_in(&mut st, 2);
        assert!(!st.cursor_before);
        assert_eq!(advance_index(&mut st).map(|i| i.display), None);
    }

    /// A broken file under Repeat Track is not tried again for ever, and
    /// neither is a repeated list in which every file is broken.
    #[test]
    fn an_error_is_not_retried_for_ever() {
        let mut st = fresh_inner(3);
        let broken = st.queue[0].clone();
        st.consecutive_errors = 1;
        assert!(gives_up_after_error(&st, Some(&broken), &broken), "Repeat Track reloads the very file that failed");
        assert!(!gives_up_after_error(&st, Some(&broken), &st.queue[1].clone()), "one error, another file: try it");
        st.consecutive_errors = 4;
        assert!(gives_up_after_error(&st, Some(&broken), &st.queue[1].clone()), "more errors than entries: every one is broken");
    }

    #[test]
    fn remove_last_remaining_item_clears_position() {
        let mut st = fresh_inner(1);
        st.position_in_order = Some(0);
        remove_from_queue_in(&mut st, 0);
        assert!(st.queue.is_empty());
        assert_eq!(st.position_in_order, None);
    }

    #[test]
    fn move_item_keeps_tracking_the_same_track_by_identity() {
        let mut st = fresh_inner(4); // t0 t1 t2 t3
        st.position_in_order = Some(1); // "t1" is current
        move_queue_item_in(&mut st, 3, 0); // drag "t3" to the front: t3 t0 t1 t2
        assert_eq!(st.queue.iter().map(|q| q.display.clone()).collect::<Vec<_>>(), vec!["t3", "t0", "t1", "t2"]);
        let tracked_idx = st.play_order[st.position_in_order.unwrap()];
        assert_eq!(st.queue[tracked_idx].display, "t1");
    }

    #[test]
    fn move_the_currently_tracked_item_itself() {
        let mut st = fresh_inner(4); // t0 t1 t2 t3
        st.position_in_order = Some(0); // "t0" is current
        move_queue_item_in(&mut st, 0, 3); // drag "t0" to the end: t1 t2 t3 t0
        assert_eq!(st.queue.iter().map(|q| q.display.clone()).collect::<Vec<_>>(), vec!["t1", "t2", "t3", "t0"]);
        let tracked_idx = st.play_order[st.position_in_order.unwrap()];
        assert_eq!(st.queue[tracked_idx].display, "t0");
    }

    // ----------------------------------------------------------------
    // The advance arithmetic, case by case, beside the property tests of
    // `queue_properties`.
    // ----------------------------------------------------------------

    /// The Rust counterpart of `QueueState.WellFormed`:
    /// `play_order` is a permutation of the queue's indices, and
    /// `position_in_order`, when set, indexes into it.
    pub(super) fn well_formed(st: &Inner) -> bool {
        if st.play_order.len() != st.queue.len() {
            return false;
        }
        if !st.play_order.iter().all(|&i| i < st.queue.len()) {
            return false;
        }
        let mut seen = st.play_order.clone();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() != st.play_order.len() {
            return false;
        }
        match st.position_in_order {
            Some(p) => p < st.play_order.len(),
            None => true,
        }
    }

    /// Previous, in the ordinary case and at both edges.
    #[test]
    fn stepping_back_walks_the_queue_and_stops_at_its_start() {
        let mut st = fresh_inner(3);
        st.position_in_order = Some(2);

        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t1".to_string()));
        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t0".to_string()));
        // At the first track, Previous restarts it rather than falling
        // off the front.
        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t0".to_string()));
        assert_eq!(st.position_in_order, Some(0));

        // Unless the whole queue is on repeat, where the way back from
        // the first track is round to the last.
        st.repeat = RepeatMode::Playlist;
        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t2".to_string()));
        assert_eq!(st.position_in_order, Some(2));
    }

    /// And within an album played from the tree, which is a separate
    /// list that never touches the Queue.
    #[test]
    fn stepping_back_walks_an_album_played_from_the_tree() {
        let mut st = fresh_inner(3);
        let album: Vec<QueueItem> = st.queue.clone();
        st.position_in_order = None;
        st.scoped = Some((album, 1));

        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t0".to_string()));
        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t0".to_string()), "the first track of the album restarts");

        st.repeat = RepeatMode::Album;
        assert_eq!(step_back(&mut st).map(|i| i.display), Some("t2".to_string()), "repeating the album wraps to its end");
        assert_eq!(st.scoped.as_ref().map(|(_, pos)| *pos), Some(2));
    }

    /// With nothing playing there is no previous track, and nothing to
    /// change.
    #[test]
    fn stepping_back_with_nothing_playing_does_nothing() {
        let mut st = fresh_inner(2);
        st.position_in_order = None;
        st.scoped = None;
        st.now_playing = Some(st.queue[0].clone());

        assert!(step_back(&mut st).is_none());
        assert!(st.now_playing.is_some(), "what is playing is left alone rather than cleared");
    }

    /// Advancing changes neither the queue's contents nor its play order.
    #[test]
    fn advance_preserves_contents_matches_model() {
        let mut st = fresh_inner(4);
        let size_before = st.queue.len();
        let order_before = st.play_order.clone();
        let _ = advance_index(&mut st);
        assert_eq!(st.queue.len(), size_before, "advance must not change queue contents");
        assert_eq!(st.play_order, order_before, "advance must not change play order");
    }

    /// Advancing keeps the queue well formed.
    #[test]
    fn advance_preserves_well_formedness_matches_model() {
        let mut st = fresh_inner(4);
        assert!(well_formed(&st), "precondition: the starting state is well-formed");
        for _ in 0..8 {
            let _ = advance_index(&mut st);
            assert!(well_formed(&st), "advance must preserve the queue invariant");
        }
    }

    /// With a next entry, advancing steps to it and never clears the
    /// position: a dropped position would stop playback partway through
    /// an album.
    #[test]
    fn advance_steps_when_next_exists_matches_model() {
        let mut st = fresh_inner(4);
        for start in 0..3usize {
            st.position_in_order = Some(start);
            let _ = advance_index(&mut st);
            assert_eq!(
                st.position_in_order,
                Some(start + 1),
                "with a next entry available, advance must step to it, never clear the position"
            );
        }
    }

    /// Advancing clears the position only at the end of the order.
    #[test]
    fn advance_clears_only_at_end_matches_model() {
        let mut st = fresh_inner(4);
        st.position_in_order = Some(3); // the final entry of the play order
        let _ = advance_index(&mut st);
        assert_eq!(st.position_in_order, None, "the position is cleared only once the order is exhausted");
    }

    /// Advancing any number of times keeps the queue well formed: running
    /// for arbitrarily long cannot corrupt the bookkeeping.
    #[test]
    fn repeated_advance_preserves_well_formedness_matches_model() {
        for n in 1..6usize {
            let mut st = fresh_inner(n);
            for _ in 0..(n * 3 + 5) {
                let _ = advance_index(&mut st);
                assert!(well_formed(&st), "invariant must hold after any number of advances");
            }
        }
    }

    fn item_in_album(name: &str, album: &str) -> QueueItem {
        let mut i = item(name);
        i.album_path = PathBuf::from(album);
        i
    }

    #[test]
    fn album_repeat_advances_within_the_album_normally() {
        let mut st = queue_of(vec![item_in_album("a1", "/music/AlbumA"), item_in_album("a2", "/music/AlbumA"), item_in_album("b1", "/music/AlbumB")]);
        st.repeat = RepeatMode::Album;
        let next = advance_index(&mut st);
        assert_eq!(next.map(|i| i.display), Some("a2".to_string()));
        assert_eq!(st.position_in_order, Some(1));
    }

    /// Advancing clears the position whenever it finds no next index, an
    /// empty queue included: `position_in_order = Some(_)` with an empty
    /// `play_order` is a state `well_formed` forbids.
    ///
    /// `repeated_advance_preserves_well_formedness_matches_model` iterates
    /// `for n in 1..6`, so `n = 0` — the only case reaching the
    /// empty-queue branch — is held here.
    #[test]
    fn advancing_an_empty_queue_matches_the_model_and_stays_well_formed() {
        let mut st = fresh_inner(0);
        st.position_in_order = Some(0);
        assert!(advance_index(&mut st).is_none());
        assert_eq!(st.position_in_order, None, "the queue clears the position when there is no next index");
        assert!(well_formed(&st), "an empty queue with a position set is not a well-formed state");
    }

    /// A poisoned mutex must not brick the player. `lock().unwrap()`
    /// would panic on every transport command for the rest of the
    /// session after one unrelated panic while the lock was held.
    #[test]
    fn a_poisoned_lock_is_recovered_rather_than_propagated() {
        let state = Arc::new(Mutex::new(fresh_inner(2)));
        let poisoner = Arc::clone(&state);
        let _ = crate::main_thread::quietly(|| {
            std::thread::spawn(move || {
                let _guard = poisoner.lock().unwrap();
                panic!("simulated panic while holding the player lock");
            })
            .join()
        });

        assert!(state.lock().is_err(), "test premise: the mutex really is poisoned");
        // The recovering helper still hands back usable state.
        let st = lock_state(&state);
        assert_eq!(st.queue.len(), 2, "playback control must survive a poisoned lock");
    }

    /// Pressing Play with nothing loaded starts something. Through
    /// `play_current` it would do nothing at all: its body is guarded by
    /// `if let Some(item) = self.current_item()` — the very condition the
    /// caller has just tested as `None`. Play starts the
    /// head of the *play* order, which under shuffle is not the head of
    /// the Queue.
    #[test]
    fn starting_an_empty_player_picks_the_first_entry_in_play_order() {
        let mut st = fresh_inner(3);
        st.position_in_order = None;
        assert_eq!(start_from_beginning(&mut st).map(|i| i.display), Some("t0".to_string()));
        assert_eq!(st.position_in_order, Some(0));
        assert_eq!(st.now_playing.as_ref().map(|i| i.display.as_str()), Some("t0"));

        let mut st = fresh_inner(3);
        st.play_order = vec![2, 0, 1];
        st.position_in_order = None;
        assert_eq!(start_from_beginning(&mut st).map(|i| i.display), Some("t2".to_string()));
    }

    /// An empty Queue is a normal state, not an error: nothing starts
    /// and nothing changes.
    #[test]
    fn starting_an_empty_queue_starts_nothing() {
        let mut st = fresh_inner(0);
        st.position_in_order = None;
        assert!(start_from_beginning(&mut st).is_none());
        assert_eq!(st.position_in_order, None);
    }

    /// Repeat Album with shuffle on: the album's tracks are scattered
    /// through the play order. A step that looked only at the very next
    /// entry and otherwise went back to the album's first would play
    /// "a1" over and over while "a2" sat two places on.
    #[test]
    fn repeat_album_under_shuffle_walks_the_whole_album() {
        let mut st = queue_of(vec![item_in_album("a1", "/music/AlbumA"), item_in_album("b1", "/music/AlbumB"), item_in_album("a2", "/music/AlbumA")]);
        st.repeat = RepeatMode::Album;
        let heard: Vec<String> = (0..4).filter_map(|_| advance_index(&mut st).map(|i| i.display)).collect();
        assert_eq!(heard, vec!["a2", "a1", "a2", "a1"], "the album, round and round, and nothing else");
    }

    /// The end of an album played from the tree lets go of it: Next and
    /// Previous have nowhere to go, as the window says they do.
    #[test]
    fn the_end_of_a_scoped_album_leaves_nothing_to_navigate() {
        let mut st = fresh_inner(0);
        st.position_in_order = None;
        st.scoped = Some((vec![item("a1"), item("a2")], 1));
        assert!(advance_or_repeat(&mut st).is_none());
        assert!(st.scoped.is_none(), "the album is let go");
        assert!(step_back(&mut st).is_none(), "and Previous finds nothing to go back into");
    }

    /// Play after Stop starts the track Stop stopped, in the Queue and in
    /// an album from the tree. It started the Queue's first entry.
    #[test]
    fn play_after_stop_starts_the_same_track() {
        let mut st = fresh_inner(3);
        st.position_in_order = Some(1);
        finished(&mut st, Rest::ByHand);
        assert!(st.position_in_order.is_none() && st.now_playing.is_none(), "stopped is stopped");
        assert_eq!(start_again(&mut st).map(|i| i.display), Some("t1".to_string()));
        assert_eq!(st.position_in_order, Some(1));

        let mut st = fresh_inner(0);
        st.position_in_order = None;
        st.scoped = Some((vec![item("a1"), item("a2"), item("a3")], 1));
        finished(&mut st, Rest::ByHand);
        assert_eq!(start_again(&mut st).map(|i| i.display), Some("a2".to_string()));
        assert_eq!(st.scoped.as_ref().map(|(items, at)| (items.len(), *at)), Some((3, 1)), "with its album around it");
    }

    /// An album from the tree runs out and Space is pressed: Play starts
    /// the album again, not an old Queue's first entry.
    #[test]
    fn play_after_an_album_from_the_tree_ends_starts_that_album_again() {
        let mut st = fresh_inner(2); // an old Queue: t0 t1
        st.position_in_order = None;
        st.scoped = Some((vec![item("a1"), item("a2")], 1));
        assert!(advance_or_repeat(&mut st).is_none(), "the album's end");
        finished(&mut st, Rest::AtTheEnd);
        assert!(step_back(&mut st).is_none(), "nothing to go back into");
        assert_eq!(start_again(&mut st).map(|i| i.display), Some("a1".to_string()), "not the Queue's t0");
        assert_eq!(st.position_in_order, None, "and the Queue left alone");
    }

    /// The Queue's end is the Queue's beginning; an entry Stop stopped is
    /// found again by what it is after the Queue was edited.
    #[test]
    fn a_queue_at_rest_is_found_again() {
        let mut st = fresh_inner(3);
        st.position_in_order = Some(2);
        assert!(advance_or_repeat(&mut st).is_none());
        finished(&mut st, Rest::AtTheEnd);
        assert_eq!(start_again(&mut st).map(|i| i.display), Some("t0".to_string()));

        let mut st = fresh_inner(3);
        st.position_in_order = Some(2);
        finished(&mut st, Rest::ByHand);
        remove_from_queue_in(&mut st, 0);
        assert_eq!(start_again(&mut st).map(|i| i.display), Some("t2".to_string()));
        assert_eq!(st.position_in_order, Some(1), "where t2 is now");
    }

    /// Shuffled, a row dragged in the panel moves in the order of play
    /// and the list is left as it is; not shuffled, the list moves. The
    /// cursor stays on what it was on.
    #[test]
    fn a_row_moves_in_the_order_it_is_shown_in() {
        let mut st = fresh_inner(4);
        st.shuffle = true;
        st.play_order = vec![2, 0, 3, 1];
        st.position_in_order = Some(1); // t0 plays
        move_in_play_order_in(&mut st, 3, 0); // t1 to the top of what is shown
        assert_eq!(st.play_order, vec![1, 2, 0, 3]);
        assert_eq!(st.queue.iter().map(|q| q.display.as_str()).collect::<Vec<_>>(), vec!["t0", "t1", "t2", "t3"], "the list itself stays");
        assert_eq!(st.play_order[st.position_in_order.unwrap()], 0, "t0 still plays");
        assert_eq!(advance_index(&mut st).map(|i| i.display), Some("t3".to_string()), "and what is shown after it comes next");

        let mut st = fresh_inner(3);
        st.position_in_order = Some(0);
        move_in_play_order_in(&mut st, 2, 0);
        assert_eq!(st.queue.iter().map(|q| q.display.as_str()).collect::<Vec<_>>(), vec!["t2", "t0", "t1"]);
        assert_eq!(st.play_order, vec![0, 1, 2]);
    }

    /// A kept order is used only when it is an order of these entries.
    #[test]
    fn only_an_order_of_exactly_these_entries_is_one() {
        assert!(is_an_order_of(&[2, 0, 1], 3));
        assert!(!is_an_order_of(&[2, 0, 0], 3), "twice");
        assert!(!is_an_order_of(&[2, 0], 3), "short");
        assert!(!is_an_order_of(&[2, 0, 3], 3), "outside");
        assert!(is_an_order_of(&[], 0));
    }

    /// What the pipeline is told stays a volume playbin takes, for any
    /// gain a tag can produce. The ceiling is 10, not 1: a quiet track's
    /// positive gain is the point of normalising.
    #[test]
    fn the_pipeline_volume_is_the_product_within_what_playbin_takes() {
        assert_eq!(pipeline_volume(0.5, 1.0), 0.5);
        assert!((pipeline_volume(0.5, 2.0) - 1.0).abs() < 1e-12, "positive gain is heard, not cut at 1.0");
        assert_eq!(pipeline_volume(1.0, 20.0), 10.0);
        assert_eq!(pipeline_volume(0.0, 4.0), 0.0);
        for gain in [0.0001, 1.0, 4.0] {
            for user in [0.0, 0.3, 1.0] {
                let v = pipeline_volume(user, gain);
                assert!(v.is_finite() && (0.0..=10.0).contains(&v));
            }
        }
    }

    /// **A cue track begins where its sheet says, asked of GStreamer.**
    /// `seek_with_trim` seeks with `KEY_UNIT`, and on reading that flag
    /// it looks as though a cue track would begin at the nearest FLAC
    /// frame boundary — a tenth of a second off either way. It does not:
    /// the first sample after the seek is the one asked for. Held here
    /// so the flag is not "fixed" on a reading.
    ///
    /// A FLAC file of four seconds, cue starts that fall between frame
    /// boundaries, the real seek, and the first buffer the seek produces
    /// — caught after the seek's own flush and read in the segment it
    /// arrived in, which is what a listener hears.
    #[test]
    fn a_cue_track_starts_where_its_sheet_says() {
        gst::init().unwrap();
        let dir = std::env::temp_dir().join(format!("cratesound_cue_seek_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("side.flac");
        let made = std::process::Command::new("gst-launch-1.0")
            .args(["-q", "audiotestsrc", "num-buffers=180", "!", "audio/x-raw,rate=44100,channels=2", "!", "audioconvert", "!", "flacenc", "!", "filesink", &format!("location={}", file.display())])
            .status()
            .expect("gst-launch-1.0");
        assert!(made.success(), "test premise: a FLAC file to seek in");

        let first_sample_after = |start: gst::ClockTime| -> gst::ClockTime {
            let playbin = gst::ElementFactory::make("playbin3").build().or_else(|_| gst::ElementFactory::make("playbin").build()).unwrap();
            let sink = gst::ElementFactory::make("fakesink").property("sync", false).build().unwrap();
            playbin.set_property("audio-sink", &sink);
            playbin.set_property("uri", glib::filename_to_uri(&file, None).unwrap().as_str());
            playbin.set_state(gst::State::Paused).unwrap();
            let _ = playbin.state(gst::ClockTime::from_seconds(5));
            // Armed by the seek's own flush, so what is caught is the
            // first buffer the seek produced — the one the preroll after
            // it hands on, before anything plays. Its time is taken in the
            // segment it arrived in, which is what a listener hears.
            let first = Arc::new(Mutex::new(None::<gst::ClockTime>));
            let seen = first.clone();
            let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let pad = sink.static_pad("sink").unwrap();
            pad.add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_FLUSH, move |pad, info| {
                if let Some(gst::PadProbeData::Event(event)) = &info.data {
                    if event.type_() == gst::EventType::FlushStop {
                        armed.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                } else if let Some(buffer) = info.buffer() {
                    if armed.load(std::sync::atomic::Ordering::SeqCst) {
                        let segment = pad.sticky_event::<gst::event::Segment>(0).and_then(|e| e.segment().clone().downcast::<gst::ClockTime>().ok());
                        let at = buffer.pts().and_then(|pts| segment.and_then(|s| s.to_stream_time(pts)));
                        seen.lock().unwrap().get_or_insert(at.unwrap_or(gst::ClockTime::ZERO));
                    }
                }
                gst::PadProbeReturn::Ok
            });
            seek_with_trim(&playbin, Some((start, None)), gst::ClockTime::ZERO).unwrap();
            let _ = playbin.state(gst::ClockTime::from_seconds(5));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while first.lock().unwrap().is_none() && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            playbin.set_state(gst::State::Null).unwrap();
            let at = first.lock().unwrap().expect("no audio came after the seek");
            at
        };

        let heard: Vec<(gst::ClockTime, gst::ClockTime)> = [2050, 2080, 3001].into_iter().map(|ms| gst::ClockTime::from_mseconds(ms)).map(|start| (start, first_sample_after(start))).collect();
        std::fs::remove_dir_all(&dir).ok();
        for (start, at) in heard {
            let off = if at > start { at - start } else { start - at };
            assert!(off <= gst::ClockTime::from_mseconds(1), "a cue track began {off} away from its start ({at} for {start})");
        }
    }

    // ----------------------------------------------------------------
    // Repeat Album must not spill into the next album.
    //
    // `advance_index` implements the album-boundary wrap, and a test of
    // it alone passes — but `about-to-finish` fires *before*
    // end-of-stream, so if `peek_gapless_advance` committed the next
    // album's first track, `advance_index` would never run, and that
    // passing test would cover a branch that does not execute.
    //
    // These two tests pin down the gapless path itself.
    // ----------------------------------------------------------------

    fn album_boundary_state(position_in_order: usize, repeat: RepeatMode) -> Inner {
        // Album A (a1, a2) followed by Album B (b1) in the same queue.
        let mut st = queue_of(vec![item_in_album("a1", "/music/AlbumA"), item_in_album("a2", "/music/AlbumA"), item_in_album("b1", "/music/AlbumB")]);
        st.position_in_order = Some(position_in_order);
        st.repeat = repeat;
        st
    }

    #[test]
    fn repeat_album_never_gaplessly_crosses_into_the_next_album() {
        // Sitting on "a2", the last track of Album A, with Repeat Album
        // on. The gapless path must decline, leaving the wrap back to
        // "a1" to the end-of-stream path, which can do the full reload
        // a wrap needs.
        let st = album_boundary_state(1, RepeatMode::Album);
        let committed = peek_gapless_advance(&st).map(|c| match c {
            GaplessCommit::Queue(_, item) | GaplessCommit::Scoped(_, item) => item.display,
        });
        assert_eq!(committed, None, "Repeat Album must not gaplessly pre-load a track from a different album");
    }

    #[test]
    fn repeat_album_still_advances_gaplessly_inside_the_album() {
        // The boundary check must not cost gaplessness *within* the
        // album: sitting on "a1", "a2" is the same album and is still a
        // valid gapless target.
        let st = album_boundary_state(0, RepeatMode::Album);
        let committed = peek_gapless_advance(&st).map(|c| match c {
            GaplessCommit::Queue(_, item) | GaplessCommit::Scoped(_, item) => item.display,
        });
        assert_eq!(committed, Some("a2".to_string()), "gapless advance within one album must be unaffected");
    }

    #[test]
    fn without_repeat_album_the_queue_still_runs_on_into_the_next_album() {
        // The boundary check is scoped to Repeat Album alone. With
        // repeat off, a queue holding two albums plays straight through
        // as before.
        let st = album_boundary_state(1, RepeatMode::Off);
        let committed = peek_gapless_advance(&st).map(|c| match c {
            GaplessCommit::Queue(_, item) | GaplessCommit::Scoped(_, item) => item.display,
        });
        assert_eq!(committed, Some("b1".to_string()), "with repeat off the queue is a flat list and runs on");
    }

    /// A double-clicked track plays its album and then stops: no
    /// automatic continuation into anything else. Confirmed intended
    /// behaviour — the only automatic cross-album continuation is
    /// shuffle.
    #[test]
    fn a_scoped_album_stops_at_its_end_rather_than_continuing() {
        let items = vec![item_in_album("a1", "/music/AlbumA"), item_in_album("a2", "/music/AlbumA")];
        let mut st = fresh_inner(0);
        st.position_in_order = None;
        st.scoped = Some((items, 1)); // on the album's last track
        assert!(advance_or_repeat(&mut st).is_none(), "playback must stop at the end of a scoped album");
        assert!(peek_gapless_advance(&st).is_none(), "and the gapless path must not continue past it either");
    }

    #[test]
    fn album_repeat_wraps_within_the_album_without_spilling_into_the_next() {
        // Two albums back to back in the queue: A (2 tracks), B (2 tracks).
        let mut st = queue_of(vec![item_in_album("a1", "/music/AlbumA"), item_in_album("a2", "/music/AlbumA"), item_in_album("b1", "/music/AlbumB"), item_in_album("b2", "/music/AlbumB")]);
        st.position_in_order = Some(1); // "a2" — the last track of Album A
        st.repeat = RepeatMode::Album;
        let next = advance_index(&mut st);
        // Must wrap back to "a1" — never spill into "b1" just because
        // it's next in the raw queue order.
        assert_eq!(next.map(|i| i.display), Some("a1".to_string()));
        assert_eq!(st.position_in_order, Some(0));
    }
}

/// Property-based tests for the Queue's index arithmetic.
///
/// These check *invariants over arbitrary inputs* rather than
/// hand-picked cases: proptest generates thousands of random operation
/// sequences and, on failure, shrinks them to the smallest one that
/// still breaks the property.
///
/// The invariant under test is the `well_formed` predicate: `play_order` is a
/// permutation of `0..queue.len()`, and `position_in_order`, when set,
/// indexes into it.
#[cfg(test)]
mod queue_properties {
    use super::tests::{fresh_inner, well_formed};
    use super::*;
    use proptest::prelude::*;

    /// A random but *valid* starting state: a queue of `n` items, a
    /// permutation as the play order, and a position somewhere in it.
    fn arb_state() -> impl Strategy<Value = Inner> {
        (1usize..8).prop_flat_map(|n| {
            let order = Just((0..n).collect::<Vec<usize>>()).prop_shuffle();
            (Just(n), order, proptest::option::of(0..n)).prop_map(|(n, order, pos)| {
                let mut st = fresh_inner(n);
                st.play_order = order;
                st.position_in_order = pos;
                st
            })
        })
    }

    proptest! {
        /// Removing any item from any valid state leaves a valid state.
        /// The relabelling loop (`*i -= 1` for indices above the removed
        /// one) and the four-way position fix-up are easy to get subtly
        /// wrong; this exercises every combination.
        #[test]
        fn removing_any_item_preserves_well_formedness(st in arb_state(), victim in 0usize..8) {
            let mut st = st;
            let before = st.queue.len();
            remove_from_queue_in(&mut st, victim);
            prop_assert!(well_formed(&st), "not well formed after removing index {}", victim);
            if victim < before {
                prop_assert_eq!(st.queue.len(), before - 1);
            } else {
                // Out of range is a no-op, not a panic and not a
                // silent removal of something else.
                prop_assert_eq!(st.queue.len(), before);
            }
        }

        /// Moving any item to any position leaves a valid state, and
        /// never loses or duplicates an item.
        #[test]
        fn moving_any_item_preserves_well_formedness(st in arb_state(), from in 0usize..8, to in 0usize..8) {
            let mut st = st;
            let before = st.queue.len();
            move_queue_item_in(&mut st, from, to);
            prop_assert!(well_formed(&st), "not well formed after moving {} -> {}", from, to);
            prop_assert_eq!(st.queue.len(), before, "a move must never change the queue length");
        }

        /// A move keeps playing what was playing. Reordering the Queue
        /// panel by drag-and-drop must not switch tracks — the position
        /// follows the item, it does not stay at a fixed slot.
        #[test]
        fn moving_an_item_never_changes_which_item_is_current(st in arb_state(), from in 0usize..8, to in 0usize..8) {
            let mut st = st;
            let current_before = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.display.clone());
            move_queue_item_in(&mut st, from, to);
            let current_after = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.display.clone());
            prop_assert_eq!(current_before, current_after, "moving {} -> {} changed the current item", from, to);
        }

        /// A row moved in the order the panel shows, shuffled or not,
        /// leaves a valid state, the same entries, and the same one
        /// current.
        #[test]
        fn moving_in_the_order_of_play_keeps_the_queue_and_what_plays(st in arb_state(), shuffled in any::<bool>(), from in 0usize..8, to in 0usize..8) {
            let mut st = st;
            st.shuffle = shuffled;
            let current_before = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.display.clone());
            let mut entries_before: Vec<String> = st.queue.iter().map(|q| q.display.clone()).collect();
            move_in_play_order_in(&mut st, from, to);
            prop_assert!(well_formed(&st));
            let current_after = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.display.clone());
            prop_assert_eq!(current_before, current_after);
            let mut entries_after: Vec<String> = st.queue.iter().map(|q| q.display.clone()).collect();
            entries_before.sort();
            entries_after.sort();
            prop_assert_eq!(entries_before, entries_after);
        }

        /// Any sequence of removals and moves leaves a valid state.
        /// Individual operations being correct does not by itself mean
        /// they compose, which is what this checks.
        #[test]
        fn arbitrary_sequences_of_edits_preserve_well_formedness(st in arb_state(), ops in prop::collection::vec((0usize..3, 0usize..8, 0usize..8), 0..12)) {
            let mut st = st;
            for (which, a, b) in ops {
                match which {
                    0 => remove_from_queue_in(&mut st, a),
                    _ => move_queue_item_in(&mut st, a, b),
                }
                prop_assert!(well_formed(&st), "not well formed mid-sequence");
            }
        }

        /// Advancing repeatedly from any valid state, under any repeat
        /// mode, never produces an out-of-bounds position: the property
        /// of `repeated_advance_preserves_well_formedness_matches_model`,
        /// over randomly generated states rather than a fixed
        /// `for n in 1..6` loop.
        #[test]
        fn repeated_advance_never_leaves_a_valid_state(st in arb_state(), repeat in prop::sample::select(vec![RepeatMode::Off, RepeatMode::Track, RepeatMode::Album, RepeatMode::Playlist]), steps in 0usize..20) {
            let mut st = st;
            st.repeat = repeat;
            for _ in 0..steps {
                let _ = advance_index(&mut st);
                prop_assert!(well_formed(&st), "advance produced an invalid state under {:?}", repeat);
            }
        }
    }
}

/// Property tests for the rest of the transport: the album-scoped list, stepping backwards, and the gapless hand-off —
/// the last of which commits state from GStreamer's own streaming
/// thread, before the ordinary end-of-stream path ever runs.
#[cfg(test)]
mod transport_properties {
    use super::tests::{fresh_inner, well_formed};
    use super::*;
    use proptest::prelude::*;

    /// A queue whose items are spread over a few albums, so that
    /// album-boundary behaviour is actually exercised rather than every
    /// track sharing one album path.
    fn arb_state() -> impl Strategy<Value = Inner> {
        (1usize..8, prop::collection::vec(0usize..3, 1..8)).prop_flat_map(|(n, albums)| {
            let order = Just((0..n).collect::<Vec<usize>>()).prop_shuffle();
            let repeat = prop::sample::select(vec![RepeatMode::Off, RepeatMode::Track, RepeatMode::Album, RepeatMode::Playlist]);
            (Just(n), Just(albums), order, proptest::option::of(0..n), repeat).prop_map(|(n, albums, order, pos, repeat)| {
                let mut st = fresh_inner(n);
                for (i, track) in st.queue.iter_mut().enumerate() {
                    track.album_path = std::path::PathBuf::from(format!("/music/album{}", albums[i % albums.len()]));
                }
                st.play_order = order;
                st.position_in_order = pos;
                st.repeat = repeat;
                st
            })
        })
    }

    /// The same, but playing an album from the tree rather than the
    /// Queue — the two are mutually exclusive by construction.
    fn arb_scoped_state() -> impl Strategy<Value = Inner> {
        (1usize..8, 0usize..8, prop::sample::select(vec![RepeatMode::Off, RepeatMode::Track, RepeatMode::Album, RepeatMode::Playlist])).prop_map(|(n, pos, repeat)| {
            let mut st = fresh_inner(n);
            let album = st.queue.clone();
            st.position_in_order = None;
            st.scoped = Some((album, pos.min(n - 1)));
            st.repeat = repeat;
            st
        })
    }

    /// Whether the album-scoped index still points at a real track.
    fn scope_is_sound(st: &Inner) -> bool {
        match &st.scoped {
            Some((items, pos)) => items.is_empty() || *pos < items.len(),
            None => true,
        }
    }

    proptest! {
        /// Stepping back repeatedly, under any repeat mode, from any
        /// valid queue state.
        #[test]
        fn stepping_back_never_leaves_a_valid_state(st in arb_state(), steps in 0usize..20) {
            let mut st = st;
            for _ in 0..steps {
                let _ = step_back(&mut st);
                prop_assert!(well_formed(&st), "stepping back produced an invalid state under {:?}", st.repeat);
            }
        }

        /// And the same walking an album played from the tree, forwards
        /// and backwards in any mixture.
        #[test]
        fn walking_a_scoped_album_stays_inside_it(st in arb_scoped_state(), steps in prop::collection::vec(any::<bool>(), 0..20)) {
            let mut st = st;
            let album_size = st.scoped.as_ref().map(|(items, _)| items.len()).unwrap_or(0);
            for forwards in steps {
                if forwards {
                    let _ = advance_scoped(&mut st);
                } else {
                    let _ = step_back(&mut st);
                }
                prop_assert!(scope_is_sound(&st), "the album index went outside the album");
                prop_assert!(st.scoped.as_ref().map(|(items, _)| items.len()).unwrap_or(0) <= album_size, "the album grew while being walked");
            }
        }

        /// Whatever the gapless hand-off commits must be the track that
        /// is really at the position it commits — it sets both from
        /// GStreamer's streaming thread, and a mismatch would leave the
        /// Queue pointing at one track while another played.
        #[test]
        fn a_gapless_hand_off_commits_a_position_and_the_track_that_is_at_it(st in arb_state()) {
            match peek_gapless_advance(&st) {
                Some(GaplessCommit::Queue(pos, item)) => {
                    let index = *st.play_order.get(pos).expect("committed a position outside the play order");
                    prop_assert_eq!(&st.queue[index].display, &item.display, "committed a track that is not the one at that position");
                    prop_assert!(item.trim.is_none(), "a track needing a seek cannot be handed off gaplessly");
                }
                Some(GaplessCommit::Scoped(pos, item)) => {
                    let (items, _) = st.scoped.as_ref().expect("committed a scoped position with no album playing");
                    prop_assert_eq!(&items.get(pos).expect("committed a position outside the album").display, &item.display);
                }
                None => {}
            }
        }

        /// Repeat Album must never hand off across an album boundary:
        /// the gapless path runs before end-of-stream, so a hand-off
        /// there overrides the wrap that keeps the mode inside its
        /// album.
        #[test]
        fn a_gapless_hand_off_under_album_repeat_stays_in_the_album(st in arb_state()) {
            let mut st = st;
            st.repeat = RepeatMode::Album;
            let current_album = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.album_path.clone());
            if let (Some(current_album), Some(GaplessCommit::Queue(_, item))) = (current_album, peek_gapless_advance(&st)) {
                prop_assert_eq!(item.album_path, current_album, "handed off into a different album");
            }
        }

        /// Repeat Album never leaves the album it is on, whatever the
        /// order — including a shuffled one, where the album's tracks are
        /// not side by side — and comes round to every one of them.
        #[test]
        fn repeat_album_stays_in_its_album_and_reaches_all_of_it(st in arb_state()) {
            let mut st = st;
            st.repeat = RepeatMode::Album;
            let Some(album) = st.position_in_order.and_then(|p| st.play_order.get(p)).and_then(|&i| st.queue.get(i)).map(|q| q.album_path.clone()) else { return Ok(()) };
            let tracks_in_album = st.queue.iter().filter(|q| q.album_path == album).count();
            let mut heard = std::collections::HashSet::new();
            for _ in 0..tracks_in_album {
                let next = advance_index(&mut st).expect("an album on repeat always has a next track");
                prop_assert_eq!(&next.album_path, &album, "left the album");
                heard.insert(next.display);
            }
            prop_assert_eq!(heard.len(), tracks_in_album, "some of the album was never reached");
        }

        /// Repeat Track never hands off at all: the same track has to be
        /// reloaded and seeked, which the streaming thread cannot
        /// safely do.
        #[test]
        fn repeat_track_never_hands_off(st in arb_state()) {
            let mut st = st;
            st.repeat = RepeatMode::Track;
            prop_assert!(peek_gapless_advance(&st).is_none());
        }

        /// Any mixture of everything the transport can be asked to do,
        /// from any valid state, leaves a state the rest of the code
        /// can rely on. Operations being correct one at a time does not
        /// mean they compose.
        #[test]
        fn arbitrary_transport_sequences_leave_a_usable_state(st in arb_state(), ops in prop::collection::vec((0usize..5, 0usize..8, 0usize..8), 0..16)) {
            let mut st = st;
            for (which, a, b) in ops {
                match which {
                    0 => {
                        let _ = advance_or_repeat(&mut st);
                    }
                    1 => {
                        let _ = step_back(&mut st);
                    }
                    2 => remove_from_queue_in(&mut st, a),
                    3 => move_queue_item_in(&mut st, a, b),
                    _ => {
                        let on = !st.shuffle;
                        set_shuffle_in(&mut st, on);
                    }
                }
                prop_assert!(well_formed(&st), "not usable after operation {}", which);
                prop_assert!(scope_is_sound(&st));
            }
        }
    }
}

/// **What is heard, against what the window says.** Every other test
/// here asks the bookkeeping; these ask a real player, its own bus watch
/// and the window's half-second poll, with a `fakesink` that keeps time
/// as a sound card does and reaches none. Each file has a sample rate of
/// its own, so the sink can tell which one it is hearing.
#[cfg(test)]
mod what_is_heard {
    use super::*;
    use std::time::{Duration, Instant};

    const RATES: [i32; 6] = [8000, 11025, 16000, 22050, 32000, 44100];

    /// Files `t0`, `t1`, … of `millis` each, deleted with the value.
    pub(super) struct Album {
        dir: PathBuf,
        pub items: Vec<QueueItem>,
    }

    impl Drop for Album {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    pub(super) fn album(tag: &str, millis: &[u64]) -> Album {
        let dir = std::env::temp_dir().join(format!("cratesound_heard_{tag}_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let items = millis
            .iter()
            .enumerate()
            .map(|(i, ms)| {
                let rate = RATES[i];
                let path = dir.join(format!("{:02}.wav", i + 1));
                let status = std::process::Command::new("gst-launch-1.0")
                    .args(["-q", "audiotestsrc", &format!("num-buffers={}", ms / 20), &format!("samplesperbuffer={}", rate / 50), "!", &format!("audio/x-raw,rate={rate},channels=1"), "!", "wavenc", "!", "filesink", &format!("location={}", path.display())])
                    .status()
                    .expect("gst-launch-1.0");
                assert!(status.success(), "test premise: a file to play");
                let name = format!("t{i}");
                QueueItem { path, album_path: dir.clone(), display: name.clone(), title: name, artist: "Artist".into(), album: "Album".into(), trim: None }
            })
            .collect();
        Album { dir, items }
    }

    #[derive(Debug)]
    pub(super) struct Heard {
        /// One name for each stream that reached the sink, in order.
        pub heard: Vec<String>,
        /// How long each of those sounded, in milliseconds.
        pub lengths: Vec<u64>,
        /// What the window's line said, each change once; "" is nothing.
        pub shown: Vec<String>,
    }

    /// Something done to the player this long after it started.
    pub(super) type Act<'a> = (u64, &'a dyn Fn(&Player));

    /// Plays for at most `limit`, or until the player has finished and
    /// says so, polling as the window's timer does.
    pub(super) fn listen(album: &Album, limit: Duration, start: impl FnOnce(&Player), acts: &[Act]) -> Heard {
        gst::init().unwrap();
        let names: Vec<(i32, String)> = album.items.iter().enumerate().map(|(i, item)| (RATES[i], item.display.clone())).collect();
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let player = Player::new().unwrap();
            let sink = gst::ElementFactory::make("fakesink").property("sync", true).build().unwrap();
            player.playbin.set_property("audio-sink", &sink);
            let heard = Arc::new(Mutex::new(Vec::<(String, u64)>::new()));
            let new_stream = Arc::new(std::sync::atomic::AtomicBool::new(false));
            {
                let heard = heard.clone();
                sink.static_pad("sink").unwrap().add_probe(gst::PadProbeType::BUFFER | gst::PadProbeType::EVENT_DOWNSTREAM | gst::PadProbeType::EVENT_FLUSH, move |pad, info| {
                    match &info.data {
                        Some(gst::PadProbeData::Event(event)) if event.type_() == gst::EventType::StreamStart => new_stream.store(true, std::sync::atomic::Ordering::SeqCst),
                        // A flush throws away what came before it: the
                        // preroll a seek replaces was never heard.
                        Some(gst::PadProbeData::Event(event)) if event.type_() == gst::EventType::FlushStop => {
                            if let Some(last) = heard.lock().unwrap().last_mut() {
                                last.1 = 0;
                            }
                        }
                        Some(gst::PadProbeData::Buffer(buffer)) => {
                            let mut heard = heard.lock().unwrap();
                            if new_stream.swap(false, std::sync::atomic::Ordering::SeqCst) {
                                let rate = pad.current_caps().and_then(|c| c.structure(0).and_then(|s| s.get::<i32>("rate").ok()));
                                let name = names.iter().find(|(r, _)| Some(*r) == rate).map(|(_, n)| n.clone()).unwrap_or_else(|| format!("{rate:?}"));
                                heard.push((name, 0));
                            }
                            // Counted within the segment, as an audio sink
                            // clips it; a `fakesink` passes a buffer that
                            // runs past a cue range's stop whole.
                            let segment = pad.sticky_event::<gst::event::Segment>(0).and_then(|e| e.segment().clone().downcast::<gst::ClockTime>().ok());
                            let (Some(pts), Some(duration), Some(segment)) = (buffer.pts(), buffer.duration(), segment) else { return gst::PadProbeReturn::Ok };
                            let from = pts.max(segment.start().unwrap_or(gst::ClockTime::ZERO));
                            let to = segment.stop().map_or(pts + duration, |stop| (pts + duration).min(stop));
                            if let Some(last) = heard.last_mut() {
                                last.1 += to.saturating_sub(from).mseconds();
                            }
                        }
                        _ => {}
                    }
                    gst::PadProbeReturn::Ok
                });
            }
            player.install_bus_watch();
            let began = Instant::now();
            start(&player);
            let mut acts: Vec<&Act> = acts.iter().collect();
            let mut shown: Vec<String> = Vec::new();
            let deadline = began + limit;
            let mut next_poll = Instant::now();
            let mut idle_polls = 0;
            while Instant::now() < deadline && idle_polls < 3 {
                while ctx.iteration(false) {}
                if let Some(at) = acts.iter().position(|(ms, _)| began.elapsed() >= Duration::from_millis(*ms)) {
                    (acts.remove(at).1)(&player);
                }
                if Instant::now() >= next_poll {
                    next_poll += Duration::from_millis(500);
                    player.check_stalled_completion();
                    let line = player.current_item().map(|i| i.display).unwrap_or_default();
                    if shown.last() != Some(&line) {
                        shown.push(line);
                    }
                    idle_polls = if player.current_item().is_none() && !player.is_playing() { idle_polls + 1 } else { 0 };
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            player.playbin.set_state(gst::State::Null).unwrap();
            let heard = heard.lock().unwrap().clone();
            Heard { heard: heard.iter().map(|(n, _)| n.clone()).collect(), lengths: heard.iter().map(|(_, ms)| *ms).collect(), shown }
        })
        .unwrap()
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn cue(album: &Album, cuts_ms: &[u64]) -> Vec<QueueItem> {
        let ms = gst::ClockTime::from_mseconds;
        (0..cuts_ms.len())
            .map(|i| {
                let mut item = album.items[0].clone();
                item.display = format!("c{i}");
                item.trim = Some((ms(cuts_ms[i]), cuts_ms.get(i + 1).map(|&e| ms(e))));
                item
            })
            .collect()
    }

    /// Within a tenth of a second of `want`, for each.
    fn about(lengths: &[u64], want: &[u64]) -> bool {
        lengths.len() == want.len() && lengths.iter().zip(want).all(|(l, w)| l.abs_diff(*w) <= 100)
    }

    /// An album from the tree is heard in order, and each title is shown
    /// while its track plays. With no bus message heard, no hand-off
    /// would be committed: every `about-to-finish` would count on from
    /// the first, and the window would keep the first title up while the
    /// second played over and over.
    #[test]
    fn an_album_from_the_tree_is_heard_in_order_and_shown_as_heard() {
        let album = album("tree", &[3000, 3000, 3000]);
        let run = listen(&album, Duration::from_secs(14), |p| p.play_scoped(album.items.clone(), 0).unwrap(), &[]);
        assert_eq!(run.heard, names(&["t0", "t1", "t2"]), "{run:?}");
        assert_eq!(run.shown, names(&["t0", "t1", "t2", ""]), "{run:?}");
    }

    #[test]
    fn the_queue_is_heard_in_order_and_shown_as_heard() {
        let album = album("queue", &[2500, 2500, 2500]);
        let run = listen(&album, Duration::from_secs(12), |p| p.set_queue(album.items.clone(), 0).unwrap(), &[]);
        assert_eq!(run.heard, names(&["t0", "t1", "t2"]), "{run:?}");
        assert_eq!(run.shown, names(&["t0", "t1", "t2", ""]), "{run:?}");
    }

    /// Shorter than the two seconds the pipeline reads ahead: each asks
    /// for its successor before its own start is heard. Each is heard
    /// once, and each title is shown as its track is heard, not one track
    /// early.
    #[test]
    fn tracks_shorter_than_the_read_ahead_are_heard_once_each() {
        let album = album("short", &[800, 800, 800, 2000]);
        let run = listen(&album, Duration::from_secs(10), |p| p.play_scoped(album.items.clone(), 0).unwrap(), &[]);
        assert_eq!(run.heard, names(&["t0", "t1", "t2", "t3"]), "{run:?}");
        assert_eq!(run.shown, names(&["t0", "t1", "t2", "t3", ""]), "{run:?}");
    }

    #[test]
    fn repeat_album_goes_round_its_album() {
        let album = album("round", &[1500, 1500, 1500]);
        let run = listen(
            &album,
            Duration::from_millis(7500),
            |p| {
                p.set_repeat(RepeatMode::Album);
                p.play_scoped(album.items.clone(), 0).unwrap()
            },
            &[],
        );
        assert_eq!(run.heard[..5], names(&["t0", "t1", "t2", "t0", "t1"]), "{run:?}");
        assert_eq!(run.shown[..5], names(&["t0", "t1", "t2", "t0", "t1"]), "{run:?}");
    }

    #[test]
    fn repeat_playlist_goes_round_the_queue() {
        let album = album("all", &[1500, 1500, 1500]);
        let run = listen(
            &album,
            Duration::from_millis(7500),
            |p| {
                p.set_repeat(RepeatMode::Playlist);
                p.set_queue(album.items.clone(), 1).unwrap()
            },
            &[],
        );
        assert_eq!(run.heard[..4], names(&["t1", "t2", "t0", "t1"]), "{run:?}");
        assert_eq!(run.shown[..4], names(&["t1", "t2", "t0", "t1"]), "{run:?}");
    }

    #[test]
    fn repeat_track_plays_its_track_again() {
        let album = album("again", &[1500, 1500]);
        let run = listen(
            &album,
            Duration::from_millis(5000),
            |p| {
                p.set_repeat(RepeatMode::Track);
                p.play_scoped(album.items.clone(), 1).unwrap()
            },
            &[],
        );
        assert!(run.heard.len() >= 3 && run.heard.iter().all(|n| n == "t1"), "{run:?}");
        assert_eq!(run.shown, names(&["t1"]), "{run:?}");
    }

    /// A file that cannot be opened fails as the track before it asks
    /// for it, two seconds before that one ends. The error must not stop
    /// everything there, cutting those seconds off, nor load the broken
    /// file a second time before the one after it plays.
    #[test]
    fn a_broken_file_is_passed_over_and_the_one_before_it_plays_to_its_end() {
        let album = album("broken", &[3000, 1000, 2000]);
        let mut items = album.items.clone();
        items[1].path = album.dir.join("broken.wav");
        items[1].display = "broken".into();
        std::fs::write(&items[1].path, b"not a sound").unwrap();
        let run = listen(&album, Duration::from_secs(10), |p| p.play_scoped(items.clone(), 0).unwrap(), &[]);
        assert_eq!(run.heard, names(&["t0", "t2"]), "{run:?}");
        assert!(about(&run.lengths, &[3000, 2000]), "{run:?}");
        assert_eq!(run.shown, names(&["t0", "t2", ""]), "{run:?}");
    }

    /// Cue tracks are ranges of one file: each is a load and a seek, and
    /// each ends on the end of stream its range's stop gives.
    #[test]
    fn cue_tracks_are_heard_each_for_its_own_length() {
        let side = album("side", &[6000]);
        let tracks = cue(&side, &[0, 2000, 4000]);
        let run = listen(&side, Duration::from_secs(10), |p| p.play_scoped(tracks.clone(), 0).unwrap(), &[]);
        assert!(about(&run.lengths, &[2000, 2000, 2000]), "{run:?}");
        assert_eq!(run.shown, names(&["c0", "c1", "c2", ""]), "{run:?}");
    }

    /// A session's track put back paused at launch from a drive not yet
    /// mounted: the error leaves it where it is, shown and silent, rather
    /// than going on to the next one aloud, and through the whole Queue.
    #[test]
    fn an_error_on_a_load_that_holds_still_starts_nothing() {
        let album = album("held", &[1500, 1500]);
        let mut items = album.items.clone();
        items[0].path = album.dir.join("not-mounted.wav");
        items[0].display = "missing".into();
        let run = listen(&album, Duration::from_millis(3000), |p| {
            let _ = p.restore_queue(items.clone(), Some(0), None, gst::ClockTime::ZERO);
        }, &[]);
        assert!(run.heard.is_empty(), "{run:?}");
        assert_eq!(run.shown, names(&["missing"]), "{run:?}");
    }

    /// Next pressed after the next track was prepared and before it is
    /// heard plays it, once, and the album goes on from it.
    #[test]
    fn next_in_a_track_s_last_seconds_plays_the_next_once() {
        let album = album("next", &[4000, 2500, 2500]);
        let next: &dyn Fn(&Player) = &|p| p.next().unwrap();
        let run = listen(&album, Duration::from_secs(10), |p| p.set_queue(album.items.clone(), 0).unwrap(), &[(3000, next)]);
        assert_eq!(run.heard, names(&["t0", "t1", "t2"]), "{run:?}");
        assert_eq!(run.shown, names(&["t0", "t1", "t2", ""]), "{run:?}");
    }
}
