//! The transport bar: now-playing label, seek bar, cover art, transport
//! buttons, volume — plus the shared logic for turning a selection in
//! the library tree into actual playback (used by double-click, the
//! context menu's Play/Shuffle Play/Add to Queue, and drag-and-drop).

use super::tree_model::{Node, NodeKind};
use super::AppState;
use crate::player::{Player, QueueItem, RepeatMode};
use gstreamer as gst;
use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

pub struct ControlsBar {
    pub widget: gtk::Overlay,
    /// The cover art, exposed so the window can make clicking it jump
    /// the library tree to whatever is playing.
    pub cover: gtk::Widget,
}

pub fn build_controls(state: Rc<RefCell<AppState>>, restore: Option<&crate::state_store::PersistedState>) -> ControlsBar {
    let lang = state.borrow().language;
    // The bar, to be read across a room: the cover at the left the
    // bar's full height; beside it what is playing, its title large and
    // the artist and album under it; the seek line under those; and the
    // buttons under that, in the middle of the player, play large and in
    // the album's colour (`album_colour.rs`), the rest plain. Volume at
    // the right, a fixed width.
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 14);

    // Cover art of the current track — a `cover.jpg`/`folder.png`/etc in
    // the album's own folder if there is one, the file's own embedded
    // picture otherwise. Never triggers an online lookup on its own;
    // that stays confined to the explicit Info panel action.
    let cover_picture = gtk::Picture::new();
    cover_picture.set_content_fit(gtk::ContentFit::Cover);
    cover_picture.add_css_class("now-playing-cover");
    let cover_placeholder = gtk::Image::from_icon_name("audio-x-generic-symbolic");
    cover_placeholder.set_pixel_size(48);
    cover_placeholder.set_opacity(0.35);
    let cover_frame = gtk::Overlay::new();
    // An Overlay sizes itself from its main child only, so the size is
    // asked for here: without it the frame stays the placeholder's size
    // and a real cover draws past its edge.
    cover_frame.set_size_request(COVER_SIDE, COVER_SIDE);
    cover_frame.set_valign(gtk::Align::Center);
    cover_frame.set_child(Some(&cover_placeholder));
    cover_frame.add_overlay(&cover_picture);
    cover_picture.set_visible(false);
    bar.append(&cover_frame);

    let column = gtk::Box::new(gtk::Orientation::Vertical, 2);
    column.set_hexpand(true);
    column.set_valign(gtk::Align::Center);

    let now_title = gtk::Label::new(None);
    now_title.set_xalign(0.0);
    now_title.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    now_title.add_css_class("now-title");
    let now_from = gtk::Label::new(None);
    now_from.set_xalign(0.0);
    now_from.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    now_from.add_css_class("dim-label");
    column.append(&now_title);
    column.append(&now_from);

    let seek_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    seek_row.set_margin_top(4);
    let elapsed_label = gtk::Label::new(Some("0:00"));
    elapsed_label.add_css_class("dim-label");
    elapsed_label.add_css_class("numeric");
    elapsed_label.set_xalign(1.0);
    let seek = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.001);
    seek.set_draw_value(false);
    seek.set_hexpand(true);
    seek.add_css_class("seek");
    seek.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.seek")));
    let total_label = gtk::Label::new(Some("0:00"));
    total_label.add_css_class("dim-label");
    total_label.add_css_class("numeric");
    total_label.set_xalign(0.0);
    // The two times take the same width whatever they read, so the line
    // between them does not move when "9:59" becomes "10:00" or a long
    // track's "1:02:33" comes up.
    let label_width_group = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    label_width_group.add_widget(&elapsed_label);
    label_width_group.add_widget(&total_label);
    seek_row.append(&elapsed_label);
    seek_row.append(&seek);
    seek_row.append(&total_label);
    column.append(&seek_row);

    let prev_btn = gtk::Button::from_icon_name("media-skip-backward-symbolic");
    prev_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.previous")));
    let play_btn = gtk::Button::from_icon_name("media-playback-start-symbolic");
    play_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.play")));
    let stop_btn = gtk::Button::from_icon_name("media-playback-stop-symbolic");
    stop_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.stop")));
    let next_btn = gtk::Button::from_icon_name("media-skip-forward-symbolic");
    next_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.next")));
    let shuffle_btn = gtk::ToggleButton::new();
    shuffle_btn.set_icon_name("media-playlist-shuffle-symbolic");
    shuffle_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.shuffle")));
    let initial_repeat = restore.map(|r| r.repeat).unwrap_or(RepeatMode::Off);
    let repeat_btn = gtk::Button::from_icon_name(super::repeat_icon_name(initial_repeat));
    repeat_btn.set_tooltip_text(Some(&repeat_tooltip(lang, initial_repeat)));
    // The buttons in their usual order, back, play, stop, forward,
    // shuffle, repeat, and in the middle of the player.
    let transport = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    for button in [prev_btn.upcast_ref::<gtk::Widget>(), play_btn.upcast_ref(), stop_btn.upcast_ref(), next_btn.upcast_ref(), shuffle_btn.upcast_ref(), repeat_btn.upcast_ref()] {
        button.add_css_class(if button == play_btn.upcast_ref::<gtk::Widget>() { "play-button" } else { "transport-button" });
        button.set_valign(gtk::Align::Center);
        transport.append(button);
    }

    let initial_volume = restore.map(|r| r.volume).unwrap_or(1.0);
    let volume = gtk::Scale::with_range(gtk::Orientation::Horizontal, 0.0, 1.0, 0.01);
    volume.set_value(initial_volume);
    volume.set_draw_value(false);
    volume.set_size_request(VOLUME_WIDTH, -1);
    volume.set_valign(gtk::Align::Center);
    let vol_icon = gtk::Image::from_icon_name(volume_icon_name(initial_volume));
    // The exact percentage lives in the tooltip rather than as a
    // permanent label: the slider's position already says roughly where
    // the volume sits, and a number that changes on every drag is noise
    // for a control most people set once and forget.
    let volume_group = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    volume_group.set_valign(gtk::Align::Center);
    volume_group.append(&vol_icon);
    volume_group.append(&volume);
    volume.set_tooltip_text(Some(&volume_tooltip(lang, initial_volume)));

    // The volume ends where the seek line ends: after it a gap the width
    // of a time label, held to the labels by their size group, at "0:09"
    // and at "1:02:33" alike.
    let right_gap = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    label_width_group.add_widget(&right_gap);
    volume_group.set_hexpand(true);
    volume_group.set_halign(gtk::Align::End);
    volume_group.append(&right_gap);
    // The buttons are centred on the whole player, the cover's width
    // included, so they are laid over the bar rather than packed into
    // the column beside the cover, whose middle is not the player's.
    // Their room is kept in the row all the same, by an empty box held to
    // their size, so the row is as tall as they are; and before it an
    // empty box as wide as the volume, so the bar can never be narrow
    // enough for buttons centred on it to reach the volume: with the room
    // on one side only, the narrowest window would put repeat under the
    // volume's icon.
    let room = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let as_big_as_the_buttons = gtk::SizeGroup::new(gtk::SizeGroupMode::Both);
    as_big_as_the_buttons.add_widget(&room);
    as_big_as_the_buttons.add_widget(&transport);
    let as_wide_as_the_volume = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    let volume_width = gtk::SizeGroup::new(gtk::SizeGroupMode::Horizontal);
    volume_width.add_widget(&as_wide_as_the_volume);
    volume_width.add_widget(&volume_group);
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_top(2);
    row.append(&as_wide_as_the_volume);
    row.append(&room);
    row.append(&volume_group);
    column.append(&row);
    bar.append(&column);

    let player = gtk::Overlay::new();
    player.set_margin_bottom(8);
    player.set_margin_start(8);
    player.set_margin_end(8);
    player.add_css_class("controls-card");
    player.set_child(Some(&bar));
    // At the foot of the bar, which is the foot of the row: the column
    // is the bar's tallest part and the row its last.
    transport.set_halign(gtk::Align::Center);
    transport.set_valign(gtk::Align::End);
    player.add_overlay(&transport);

    // --- wiring ---

    // Applies restored volume/repeat/shuffle to the player right away —
    // independent of the queue, which the caller restores separately —
    // so playback behaves correctly from the instant it starts.
    if let Some(r) = restore {
        let st = state.borrow();
        st.player.set_volume(r.volume);
        st.player.set_repeat(r.repeat);
        st.player.set_shuffle(r.shuffle);
        shuffle_btn.set_active(r.shuffle);
    }

    {
        let state = state.clone();
        play_btn.connect_clicked(move |_| {
            let st = state.borrow();
            toggle_play_pause(&st.player);
        });
    }
    {
        let state = state.clone();
        let seek_for_stop = seek.clone();
        let elapsed_for_stop = elapsed_label.clone();
        let total_for_stop = total_label.clone();
        stop_btn.connect_clicked(move |_| {
            let _ = state.borrow().player.stop();
            // Stopping clears what's loaded, so the pipeline reports no
            // position at all and the poll below has nothing to reset
            // these from — they'd otherwise sit frozen wherever the
            // track happened to stop.
            seek_for_stop.set_value(0.0);
            elapsed_for_stop.set_text("0:00");
            total_for_stop.set_text("0:00");
        });
    }
    {
        let state = state.clone();
        next_btn.connect_clicked(move |_| {
            let _ = state.borrow().player.next();
        });
    }
    {
        let state = state.clone();
        prev_btn.connect_clicked(move |_| {
            let _ = state.borrow().player.previous();
        });
    }
    {
        let state = state.clone();
        shuffle_btn.connect_toggled(move |btn| {
            // Guarded because the poll below also sets this button when
            // the player's shuffle changes from elsewhere (MPRIS), and
            // `set_active` emits `toggled` just as a click does. Without
            // the check that would call straight back into the player,
            // re-shuffling the play order for a change it had itself
            // just reported.
            let wanted = btn.is_active();
            let st = state.borrow();
            if st.player.shuffle() != wanted {
                st.player.set_shuffle(wanted);
            }
        });
    }
    {
        let state = state.clone();
        repeat_btn.connect_clicked(move |btn| {
            // The player's own mode is what this steps forward from,
            // not a copy kept beside it. A media indicator setting
            // LoopStatus over MPRIS changes the player directly, and a
            // separate copy here would have gone on counting from
            // wherever it last left off — so the next click would jump
            // to a mode unrelated to the one actually in force.
            let next = match state.borrow().player.repeat() {
                RepeatMode::Off => RepeatMode::Track,
                RepeatMode::Track => RepeatMode::Album,
                RepeatMode::Album => RepeatMode::Playlist,
                RepeatMode::Playlist => RepeatMode::Off,
            };
            btn.set_icon_name(super::repeat_icon_name(next));
            btn.set_tooltip_text(Some(&repeat_tooltip(lang, next)));
            state.borrow().player.set_repeat(next);
        });
    }
    {
        let state = state.clone();
        let vol_icon = vol_icon.clone();
        volume.connect_value_changed(move |scale| {
            let v = scale.value();
            state.borrow().player.set_volume(v);
            scale.set_tooltip_text(Some(&volume_tooltip(lang, v)));
            // The icon tracks the level the way every other desktop
            // volume control does, so the current setting is readable at
            // a glance without a permanent number taking up space.
            vol_icon.set_icon_name(Some(volume_icon_name(v)));
        });
    }

    // Seek handling, built on `change-value` — the signal GtkRange
    // emits for any user-driven change, whether that's a drag, a click
    // on the trough, the scroll wheel, or arrow keys. A separate click
    // gesture to detect drag start and end does not work: GtkScale
    // installs its own gesture internally and claims the event
    // sequence, so the release never arrives and no seek is issued.
    //
    // Two things still matter here:
    //
    // 1. The pipeline is only asked to seek once the user stops moving,
    //    not on every intermediate value. Dragging emits a continuous
    //    stream of changes, and turning each into its own flush-seek
    //    floods GStreamer badly enough to make playback stick, jump, or
    //    end the track outright. The elapsed label follows the drag
    //    live, so it still feels immediate; only the real seek waits.
    //
    // 2. The position poll below must not fight the drag. It writes the
    //    slider from the pipeline twice a second, which would otherwise
    //    snap the handle back mid-drag, and again in the window between
    //    the last movement and the pipeline settling at its new spot.
    let user_seeking = Rc::new(Cell::new(false));
    // Counts the movements. A wait that finds a newer movement than its
    // own leaves the seek to that one, which is what makes it wait for
    // the hand to stop. A flag would not do: the first movement's wait
    // would commit 180 ms later whatever came after, and hand the slider
    // back to the poll 300 ms after that while the drag went on.
    let seek_generation = Rc::new(Cell::new(0u64));
    {
        let user_seeking = user_seeking.clone();
        let seek_generation = seek_generation.clone();
        let state = state.clone();
        let elapsed_label = elapsed_label.clone();
        seek.connect_change_value(move |scale, _scroll, value| {
            let fraction = value.clamp(0.0, 1.0);
            user_seeking.set(true);
            scale.set_value(fraction);

            // Previews the time under the handle immediately.
            let duration = state.borrow().player.duration();
            if let Some(dur) = duration {
                let preview = crate::player::clock_from_nanos((dur.nseconds() as f64 * fraction) as u64);
                elapsed_label.set_text(&format_clock(Some(preview)));
            }

            // Commits once movement has stopped for 180 ms. Each new
            // change starts a new wait and outdates the ones before it,
            // so a continuous drag results in exactly one seek, issued
            // once the user settles.
            let this_movement = seek_generation.get() + 1;
            seek_generation.set(this_movement);
            let state = state.clone();
            let user_seeking = user_seeking.clone();
            let seek_generation = seek_generation.clone();
            glib::timeout_add_local_once(Duration::from_millis(180), move || {
                if seek_generation.get() != this_movement {
                    return;
                }
                let duration = state.borrow().player.duration();
                if let Some(dur) = duration {
                    let target = crate::player::clock_from_nanos((dur.nseconds() as f64 * fraction) as u64);
                    let _ = state.borrow().player.seek(target);
                }
                // Keeps the poll off the slider a moment longer so the
                // pipeline can settle at the new position first — unless
                // the hand has moved again, whose own wait will do it.
                glib::timeout_add_local_once(Duration::from_millis(300), move || {
                    if seek_generation.get() == this_movement {
                        user_seeking.set(false);
                    }
                });
            });
            glib::Propagation::Stop
        });
    }

    let album_colour = AlbumColour::new();
    // The album whose colour is up: a track of the same album keeps it
    // rather than going grey while its cover is read.
    let last_album: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::new(RefCell::new(None));

    // Polls position/duration and the current track's title twice a
    // second, to keep the seek bar, time labels, and now-playing label
    // live, and to reflect play/pause state changes coming from bus
    // messages.
    //
    // Every widget setter below only runs if the value actually
    // changed. Calling e.g. `set_tooltip_text` with the same text it
    // already has, unconditionally on every tick, is enough to keep
    // GTK's tooltip popup from ever getting an uninterrupted moment to
    // actually appear — comparing first avoids that, on top of simply
    // being needless work when nothing changed.
    let last_cover_path: Rc<RefCell<Option<std::path::PathBuf>>> = Rc::new(RefCell::new(None));
    let last_now_playing: Rc<RefCell<(String, String)>> = Rc::new(RefCell::new(Default::default()));
    let last_elapsed: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let last_total: Rc<RefCell<String>> = Rc::new(RefCell::new(String::new()));
    let last_playing: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
    let last_queue_active: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
    // Repeat and shuffle can be changed from outside this bar — a
    // desktop media indicator writing LoopStatus or Shuffle over MPRIS
    // — and without this the two controls would show whatever they
    // were last clicked into, which is then simply wrong about the
    // player.
    let last_repeat: Rc<Cell<Option<RepeatMode>>> = Rc::new(Cell::new(None));
    let last_shuffle: Rc<Cell<Option<bool>>> = Rc::new(Cell::new(None));
    {
        let state = state.clone();
        let seek = seek.clone();
        let now_title = now_title.clone();
        let now_from = now_from.clone();
        let play_btn = play_btn.clone();
        let next_btn = next_btn.clone();
        let prev_btn = prev_btn.clone();
        let elapsed_label = elapsed_label.clone();
        let total_label = total_label.clone();
        let user_seeking = user_seeking.clone();
        let cover_picture = cover_picture.clone();
        let cover_placeholder = cover_placeholder.clone();
        let last_cover_path = last_cover_path.clone();
        let album_colour = album_colour.clone();
        let last_album = last_album.clone();
        let repeat_btn = repeat_btn.clone();
        let shuffle_btn = shuffle_btn.clone();
        let last_repeat = last_repeat.clone();
        let last_shuffle = last_shuffle.clone();
        let volume = volume.clone();
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let st = state.borrow();
            // A backstop for when GStreamer's own end-of-stream message
            // for a track's natural end doesn't reach the bus watch —
            // see `Player::check_stalled_completion`. Runs first so the
            // rest of this tick's reads (current item, position, play
            // state) already reflect whatever it just did, rather than
            // showing one stale frame first.
            st.player.check_stalled_completion();
            let current = st.player.current_item();
            // Nothing playing shows nothing at all — an empty line reads
            // as "no track" more plainly than a placeholder dash does.
            let now_playing_text = current.as_ref().map(|i| (i.shown_title().to_string(), i.artist_and_album())).unwrap_or_default();
            if *last_now_playing.borrow() != now_playing_text {
                now_title.set_text(&now_playing_text.0);
                now_from.set_text(&now_playing_text.1);
                *last_now_playing.borrow_mut() = now_playing_text;
            }

            let pos = st.player.position();
            let dur = st.player.duration();
            if !user_seeking.get() {
                if let (Some(pos), Some(dur)) = (pos, dur) {
                    if dur.nseconds() > 0 {
                        seek.set_value(pos.nseconds() as f64 / dur.nseconds() as f64);
                    }
                }
            }
            let elapsed_text = format_clock(pos);
            if *last_elapsed.borrow() != elapsed_text {
                elapsed_label.set_text(&elapsed_text);
                *last_elapsed.borrow_mut() = elapsed_text;
            }
            let total_text = format_clock(dur);
            if *last_total.borrow() != total_text {
                total_label.set_text(&total_text);
                *last_total.borrow_mut() = total_text;
            }

            let is_playing = st.player.is_playing();
            if last_playing.get() != Some(is_playing) {
                last_playing.set(Some(is_playing));
                let icon = if is_playing { "media-playback-pause-symbolic" } else { "media-playback-start-symbolic" };
                play_btn.set_icon_name(icon);
                play_btn.set_tooltip_text(Some(crate::i18n::tr(lang, if is_playing { "tooltip.pause" } else { "tooltip.play" })));
            }

            let queue_active = st.player.has_navigable_context();
            if last_queue_active.get() != Some(queue_active) {
                last_queue_active.set(Some(queue_active));
                next_btn.set_sensitive(queue_active);
                prev_btn.set_sensitive(queue_active);
            }

            let repeat = st.player.repeat();
            if last_repeat.get() != Some(repeat) {
                last_repeat.set(Some(repeat));
                repeat_btn.set_icon_name(super::repeat_icon_name(repeat));
                repeat_btn.set_tooltip_text(Some(&repeat_tooltip(lang, repeat)));
            }
            let shuffle = st.player.shuffle();
            if last_shuffle.get() != Some(shuffle) {
                last_shuffle.set(Some(shuffle));
                // Emits `toggled`, which is why that handler checks
                // whether the player already agrees before acting.
                shuffle_btn.set_active(shuffle);
            }

            // The volume can be set from outside — MPRIS `Volume`, from a
            // desktop's media widget or `playerctl`. Left alone, the slider
            // would go on showing the old value, and the next nudge of it
            // would jump the sound back. Setting it runs its own handler, which tells the
            // player the value it already has and redraws icon and tooltip.
            let player_volume = st.player.volume();
            if (volume.value() - player_volume).abs() > 0.005 {
                volume.set_value(player_volume);
            }

            // Kicks off a background cover-art read whenever the
            // playing track's path changes — cheap to compare, avoids
            // re-reading the same file's tags twice a second.
            let current_path = current.as_ref().map(|i| i.path.clone());
            if *last_cover_path.borrow() != current_path {
                *last_cover_path.borrow_mut() = current_path.clone();
                cover_picture.set_visible(false);
                cover_placeholder.set_visible(true);
                // No colour until this track's cover says which, when the
                // album changed: the last album's colour on the next
                // album's title would be wrong.
                let current_album = current.as_ref().map(|i| i.album_path.clone());
                if *last_album.borrow() != current_album {
                    *last_album.borrow_mut() = current_album;
                    album_colour.show(None);
                }
                if let Some(path) = current_path.clone() {
                    let album_dir = current.as_ref().map(|i| i.album_path.clone()).unwrap_or_default();
                    let (tx, rx) = async_channel::bounded(1);
                    // Read, decoded and its colour taken off the window's
                    // thread: what comes back is ready to show.
                    std::thread::spawn(move || {
                        // Same priority as everywhere else: a folder
                        // cover wins over an embedded one when both
                        // exist.
                        let cover = match crate::library::cover_for(&album_dir, &path) {
                            Some(cover_path) => std::fs::read(cover_path).ok(),
                            None => crate::panic_guard::guard(path.display(), || crate::metadata::read_track_info(&path)).and_then(|r| r.ok()).and_then(|info| info.cover),
                        };
                        let decoded = cover.map(|bytes| super::decode_cover_pixbuf(&bytes, NOW_PLAYING_COVER_PIXELS).map(|pixbuf| DecodedCover::of(&pixbuf)));
                        let _ = tx.send_blocking(decoded);
                    });
                    let cover_picture = cover_picture.clone();
                    let cover_placeholder = cover_placeholder.clone();
                    let last_cover_path = last_cover_path.clone();
                    let album_colour = album_colour.clone();
                    let asked_for = current_path.clone();
                    glib::spawn_future_local(async move {
                        if let Ok(Some(decoded)) = rx.recv().await {
                            // A slow read for a track already skipped
                            // can arrive after the next one's, and would
                            // put the wrong cover up, to stay.
                            if *last_cover_path.borrow() != asked_for {
                                return;
                            }
                            match decoded {
                                Ok(cover) => {
                                    cover_picture.set_paintable(Some(&cover.texture()));
                                    cover_picture.set_visible(true);
                                    cover_placeholder.set_visible(false);
                                    album_colour.show(cover.colour);
                                }
                                Err(e) => eprintln!("cratesound: found a cover image but could not decode it: {e}"),
                            }
                        }
                    });
                }
            }

            glib::ControlFlow::Continue
        });
    }

    cover_frame.set_cursor_from_name(Some("pointer"));
    cover_frame.set_tooltip_text(Some(crate::i18n::tr(lang, "tooltip.reveal_playing")));
    ControlsBar { widget: player, cover: cover_frame.clone().upcast() }
}

/// The side of the now-playing cover's square, in pixels.
const COVER_SIDE: i32 = 112;
/// The cover is decoded at twice its side, which keeps it sharp on a
/// screen at double scale.
const NOW_PLAYING_COVER_PIXELS: i32 = 2 * COVER_SIDE;
/// The volume slider's width, in pixels: set once and forgotten, it
/// needs no more.
const VOLUME_WIDTH: i32 = 110;

/// A cover decoded off the window's thread, as plain pixels (a `Pixbuf`
/// may not cross threads) with the album colour read from them, so the
/// window's thread only hands the pixels to a texture.
struct DecodedCover {
    pixels: glib::Bytes,
    width: i32,
    height: i32,
    rowstride: usize,
    has_alpha: bool,
    colour: Option<super::album_colour::Colour>,
}

impl DecodedCover {
    fn of(pixbuf: &gtk4::gdk_pixbuf::Pixbuf) -> Self {
        let pixels = pixbuf.read_pixel_bytes();
        let (width, height, rowstride) = (pixbuf.width(), pixbuf.height(), pixbuf.rowstride() as usize);
        let colour = super::album_colour::of_pixels(&pixels, width as usize, height as usize, rowstride, pixbuf.n_channels() as usize);
        DecodedCover { pixels, width, height, rowstride, has_alpha: pixbuf.has_alpha(), colour }
    }

    /// The texture `gdk::Texture::for_pixbuf` would make of the same
    /// pixels: eight bits a channel, alpha not premultiplied.
    fn texture(&self) -> gdk::Texture {
        let format = if self.has_alpha { gdk::MemoryFormat::R8g8b8a8 } else { gdk::MemoryFormat::R8g8b8 };
        gdk::MemoryTexture::new(self.width, self.height, format, &self.pixels, self.rowstride).upcast()
    }
}

/// The album's colour where it is shown, or the window's plain light
/// grey where there is none. One small stylesheet of its own, above the
/// window's, so a new colour restyles five rules and not the window's
/// whole sheet; and only a new colour does: the same one again, a track
/// of the same album, restyles nothing.
struct AlbumColour {
    sheet: gtk::CssProvider,
    /// What the sheet says now; `None` before it says anything.
    shown: Cell<Option<Option<super::album_colour::Colour>>>,
}

impl AlbumColour {
    fn new() -> Rc<Self> {
        let sheet = gtk::CssProvider::new();
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &sheet, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 1);
        }
        let this = Rc::new(AlbumColour { sheet, shown: Cell::new(None) });
        this.show(None);
        this
    }

    fn show(&self, colour: Option<super::album_colour::Colour>) {
        if self.shown.get() == Some(colour) {
            return;
        }
        self.shown.set(Some(colour));
        let (c, tint) = match colour {
            Some(c) => (c.css(), 0.09),
            None => ("#dedede".to_string(), 0.035),
        };
        self.sheet.load_from_data(&format!(
            ".play-button {{ background-color: {c}; }} \
             .play-button:hover {{ background-color: shade({c}, 1.1); }} \
             scale.seek trough highlight {{ background-color: {c}; }} \
             .transport-button:checked, .now-playing-row {{ color: {c}; }} \
             .controls-card {{ background-color: alpha({c}, {tint}); }}"
        ));
    }
}

fn volume_tooltip(lang: crate::i18n::Language, linear: f64) -> String {
    format!("{} — {}", crate::i18n::tr(lang, "tooltip.volume"), format_percent(linear))
}

fn format_percent(linear: f64) -> String {
    format!("{}%", (linear.clamp(0.0, 1.0) * 100.0).round() as i32)
}

/// The standard three-step speaker icon every desktop volume control
/// uses, so the current level reads at a glance without a permanent
/// numeric label.
fn volume_icon_name(linear: f64) -> &'static str {
    if linear <= 0.001 {
        "audio-volume-muted-symbolic"
    } else if linear < 0.34 {
        "audio-volume-low-symbolic"
    } else if linear < 0.67 {
        "audio-volume-medium-symbolic"
    } else {
        "audio-volume-high-symbolic"
    }
}

fn repeat_tooltip(lang: crate::i18n::Language, mode: RepeatMode) -> String {
    let key = match mode {
        RepeatMode::Off => "tooltip.repeat_off",
        RepeatMode::Track => "tooltip.repeat_track",
        RepeatMode::Album => "tooltip.repeat_album",
        RepeatMode::Playlist => "tooltip.repeat_all",
    };
    crate::i18n::tr(lang, key).to_string()
}

fn format_clock(t: Option<gst::ClockTime>) -> String {
    super::format_running_time(t.map(|c| c.seconds()).unwrap_or(0))
}

/// The single Play/Pause action, shared by the transport button, the
/// Space shortcut and MPRIS `PlayPause`.
///
/// With nothing loaded this starts the Queue from its first entry, not
/// through `play_current`, whose body is guarded by the very condition
/// just tested — so the button would do nothing at all in that state.
pub fn toggle_play_pause(player: &Player) {
    if player.current_item().is_none() {
        // An empty Queue is a normal state, not a failure: there is
        // simply nothing to start, and the transport is left alone.
        let _ = player.play_from_rest();
    } else if player.is_playing() {
        let _ = player.pause();
    } else {
        let _ = player.resume();
    }
}

pub fn play_nodes(state: &Rc<RefCell<AppState>>, nodes: &[Node]) {
    let st = state.borrow();
    // A single track plays with Next/Previous browsing the rest of its
    // album (see `Player::play_scoped`) — the same as double-clicking
    // it, the Queue untouched either way. Multiple nodes, or an
    // Artist/Album that expands to several tracks, go through the Queue
    // instead — the same tradeoff "Shuffle Play" makes, just without
    // the shuffling.
    if let [Node { kind: NodeKind::Track(key), .. }] = nodes {
        let (items, idx) = album_scope_for_track(&st.library, key);
        if !items.is_empty() {
            let _ = st.player.play_scoped(items, idx);
        }
        return;
    }
    let items = items_for_nodes(&st.library, nodes);
    if !items.is_empty() {
        let _ = st.player.set_queue(items, 0);
    }
}

/// Every track under `nodes`, once each, in the order first met. A
/// selection that holds an artist and also its albums or tracks — Ctrl+A
/// over an expanded tree, or Shift across one — would name the same track
/// two or three times, and put it into the Queue that many times.
fn items_for_nodes(library: &crate::library::Library, nodes: &[Node]) -> Vec<QueueItem> {
    let mut seen = std::collections::HashSet::new();
    nodes.iter().flat_map(|n| collect_items_for_kind(library, &n.kind)).filter(|item| seen.insert((item.path.clone(), item.trim.map(|(start, _)| start)))).collect()
}

/// Gathers the whole album containing `key`, in tree order, plus that
/// track's index within it — the shared basis for both double-clicking
/// a track and the single-track "Play" context-menu action, both of
/// which play that track with Next/Previous free to browse the rest of
/// its album without ever touching the Queue.
///
/// Returns an empty scope if the key no longer resolves, which happens
/// when the library was rescanned between the row being drawn and the
/// row being activated.
pub(crate) fn album_scope_for_track(library: &crate::library::Library, key: &crate::library::TrackKey) -> (Vec<QueueItem>, usize) {
    let Some((_, album, _)) = library.track_at(key) else { return (Vec::new(), 0) };
    let index_in_album = album.tracks.iter().position(|t| t.has_key(key)).unwrap_or(0);
    let items = collect_items_for_kind(library, &NodeKind::Album(album.path.clone()));
    (items, index_in_album)
}

/// The album around the file at `path` — the stretch at `trim`, for a
/// cue track — and its place in it, as `album_scope_for_track` gives
/// for a key: the session's track from the tree is saved as a file. A
/// file the library no longer has is an album of one.
pub(crate) fn album_scope_for_file(library: &crate::library::Library, by_file: &crate::library::FileIndex<'_>, path: &std::path::Path, trim: Option<crate::player::TrimRange>, display: &str) -> (Vec<QueueItem>, usize) {
    let entry = queue_item_for_file(by_file, path, trim, Some(display));
    match album_scope_for_track(library, &key_of(&entry)) {
        (items, _) if items.is_empty() => (vec![entry], 0),
        found => found,
    }
}

/// The library's key for what a Queue entry plays. Exact for an entry
/// made from the library, whose start came from the same milliseconds.
pub(crate) fn key_of(item: &QueueItem) -> crate::library::TrackKey {
    match item.trim {
        None => crate::library::TrackKey::File(item.path.clone()),
        Some((start, _)) => crate::library::TrackKey::Cue(item.path.clone(), start.mseconds()),
    }
}

/// The "Shuffle Play" context-menu action: replaces the Queue with every
/// track under `nodes`, randomly ordered, and starts playing — the
/// scoped (single artist/album/selection) counterpart to the header
/// bar's "Shuffle Play the whole library" button.
pub fn shuffle_play_nodes(state: &Rc<RefCell<AppState>>, nodes: &[Node]) {
    let st = state.borrow();
    let items = items_for_nodes(&st.library, nodes);
    if !items.is_empty() {
        let _ = st.player.play_shuffled(items);
    }
}

pub fn enqueue_nodes(state: &Rc<RefCell<AppState>>, nodes: &[Node]) {
    let st = state.borrow();
    for item in items_for_nodes(&st.library, nodes) {
        st.player.enqueue(item);
    }
}

/// Same as `enqueue_nodes`, taking a bare `NodeKind` — used by the
/// drag-and-drop target, which only has the decoded kind, not a full
/// `Node`.
pub fn enqueue_node_kind(state: &Rc<RefCell<AppState>>, kind: &NodeKind) {
    let st = state.borrow();
    for item in collect_items_for_kind(&st.library, kind) {
        st.player.enqueue(item);
    }
}

/// Expands a tree node into the queue items it stands for.
///
/// A node whose identity no longer resolves — the library was
/// rescanned and that artist/album/track is gone — yields nothing.
/// A positional identity would instead yield whatever now sits at those
/// indices.
fn collect_items_for_kind(library: &crate::library::Library, kind: &NodeKind) -> Vec<QueueItem> {
    let mut out = Vec::new();
    match kind {
        NodeKind::Artist(path) => {
            if let Some(artist) = library.artist_at(path) {
                for album in &artist.albums {
                    for track in &album.tracks {
                        out.push(queue_item_from_track(artist, album, track));
                    }
                }
            }
        }
        NodeKind::Album(path) => {
            if let Some((artist, album)) = library.album_at(path) {
                for track in &album.tracks {
                    out.push(queue_item_from_track(artist, album, track));
                }
            }
        }
        NodeKind::Track(key) => {
            if let Some((artist, album, track)) = library.track_at(key) {
                out.push(queue_item_from_track(artist, album, track));
            }
        }
    }
    out
}

/// The Queue entry for the file at `path` — and, for a cue track, the
/// stretch of it starting at `trim` — as the library knows it: its
/// album, its names, its sheet's title. `by_file` is
/// `Library::by_file`, built once for a whole batch.
///
/// An entry made from a path alone takes the artist and album from the
/// two folders above the file and the title from its name. For a cue
/// track that title is the side's file name, which the lock screen would
/// show for every track of a restored Queue; and for a disc of a
/// multi-disc set the "album" would be `CD1`, so Repeat Album would
/// repeat one disc. A file the library does not have — a playlist reaching outside
/// it — still gets that reading, with `display` kept where one was saved.
pub(crate) fn queue_item_for_file(by_file: &crate::library::FileIndex<'_>, path: &std::path::Path, trim: Option<crate::player::TrimRange>, display: Option<&str>) -> QueueItem {
    let wanted = trim.map(|(start, _)| start.nseconds() as i128);
    let known = by_file.get(path).and_then(|tracks| {
        tracks.iter().find(|(_, _, track)| match (&track.source, wanted) {
            (crate::library::TrackSource::File, None) => true,
            // Within two milliseconds: the saved start went through
            // seconds as a float on its way to the session file.
            (crate::library::TrackSource::Cue { start, .. }, Some(wanted)) => (start.as_nanos() as i128 - wanted).abs() <= 2_000_000,
            _ => false,
        })
    });
    if let Some((artist, album, track)) = known {
        return queue_item_from_track(artist, album, track);
    }
    let (artist, album, title) = crate::library::parts_from_path(path);
    QueueItem {
        path: path.to_path_buf(),
        album_path: path.parent().map(|p| p.to_path_buf()).unwrap_or_default(),
        display: display.map(str::to_string).unwrap_or_else(|| crate::library::display_label(&artist, &album, &title)),
        title,
        artist,
        album,
        trim,
    }
}

/// Builds a playback `QueueItem` from a library `Track`, translating its
/// `TrackSource` into a GStreamer trim range — the one place that
/// bridges `library.rs`'s GStreamer-free model into `player.rs`'s
/// GStreamer-based one.
pub(crate) fn queue_item_from_track(artist: &crate::library::Artist, album: &crate::library::Album, track: &crate::library::Track) -> QueueItem {
    let trim = match track.source {
        crate::library::TrackSource::File => None,
        crate::library::TrackSource::Cue { start, end } => Some((crate::player::clock_from_nanos(start.as_nanos()), end.map(|e| crate::player::clock_from_nanos(e.as_nanos())))),
    };
    QueueItem { path: track.path.clone(), album_path: album.path.clone(), display: crate::library::display_label(artist.name.as_deref().unwrap_or(""), album.name.as_deref().unwrap_or(""), &track.title), title: track.title.clone(), artist: artist.name.clone().unwrap_or_default(), album: album.name.clone().unwrap_or_default(), trim }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A restored cue track is the library's: its sheet's title and its
    /// release, not the side's file name and the disc folder. A file the
    /// library does not have keeps what the path and the saved line say.
    #[test]
    fn a_queue_entry_for_a_file_is_the_library_s_when_it_has_one() {
        let dir = std::env::temp_dir().join(format!("cratesound_entry_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album/CD1")).unwrap();
        std::fs::write(dir.join("Artist/Album/CD1/side.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/sheet.cue"), b"FILE \"CD1/side.flac\" WAVE\n TRACK 01 AUDIO\n  TITLE \"One\"\n  INDEX 01 00:00:00\n TRACK 02 AUDIO\n  TITLE \"Two\"\n  INDEX 01 03:49:22\n").unwrap();
        let mut library = crate::library::Library::new();
        library.add_root(dir.clone());
        let by_file = library.by_file();
        let side = dir.join("Artist/Album/CD1/side.flac");
        // As the session file brings it back: seconds as a float.
        let saved_start = crate::player::clock_from_nanos((229.293_333_f64 * 1e9) as u64);
        let entry = queue_item_for_file(&by_file, &side, Some((saved_start, None)), Some("saved line"));
        let stranger = queue_item_for_file(&by_file, std::path::Path::new("/elsewhere/Band/Record/03 - Song.flac"), None, None);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((entry.title.as_str(), entry.album.as_str(), entry.album_path.clone()), ("Two", "Album", dir.join("Artist/Album")));
        assert_eq!((stranger.artist.as_str(), stranger.album.as_str(), stranger.title.as_str()), ("Band", "Record", "03 - Song"));
    }

    /// The session's track from the tree comes back with its album round
    /// it and its place in it; a file the library lost is an album of one.
    #[test]
    fn a_saved_track_from_the_tree_comes_back_with_its_album() {
        let dir = std::env::temp_dir().join(format!("cratesound_scope_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        for name in ["01.flac", "02.flac", "03.flac"] {
            std::fs::write(dir.join("Artist/Album").join(name), b"").unwrap();
        }
        let mut library = crate::library::Library::new();
        library.add_root(dir.clone());
        let by_file = library.by_file();
        let (album, at) = album_scope_for_file(&library, &by_file, &dir.join("Artist/Album/02.flac"), None, "saved");
        let (lost, lost_at) = album_scope_for_file(&library, &by_file, &dir.join("Artist/Gone/09.flac"), None, "gone");
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!((album.len(), at, album[at].title.as_str()), (3, 1, "02"));
        assert_eq!((lost.len(), lost_at, lost[0].display.as_str()), (1, 0, "gone"));
    }

    /// An artist, one of its albums and one of its tracks, selected
    /// together, are each track once.
    #[test]
    fn a_selection_that_overlaps_itself_gives_each_track_once() {
        let dir = std::env::temp_dir().join(format!("cratesound_overlap_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
        std::fs::write(dir.join("Artist/Album/01.flac"), b"").unwrap();
        std::fs::write(dir.join("Artist/Album/02.flac"), b"").unwrap();
        let mut library = crate::library::Library::new();
        library.add_root(dir.clone());
        library.rescan();
        let node = |kind| Node { kind, label: String::new() };
        let nodes = [
            node(NodeKind::Artist(dir.join("Artist"))),
            node(NodeKind::Album(dir.join("Artist/Album"))),
            node(NodeKind::Track(crate::library::TrackKey::File(dir.join("Artist/Album/02.flac")))),
        ];
        let items: Vec<std::path::PathBuf> = items_for_nodes(&library, &nodes).into_iter().map(|i| i.path).collect();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(items, vec![dir.join("Artist/Album/01.flac"), dir.join("Artist/Album/02.flac")]);
    }
}
