//! MPRIS2 (Media Player Remote Interfacing Specification) integration —
//! the standard D-Bus interface GNOME and KDE use for "now playing" on
//! the lock screen, in the system media indicator, and for routing
//! media keys (play/pause/next/previous on a keyboard or headset) to
//! whichever application is currently playing. Without this, the
//! application is invisible to all of that even while music is
//! actively playing.
//!
//! Implements the two required interfaces at the fixed object path
//! `/org/mpris/MediaPlayer2`:
//! - `org.mpris.MediaPlayer2` — the application root: identity,
//!   raise/quit.
//! - `org.mpris.MediaPlayer2.Player` — transport controls, metadata.
//!
//! ## Threading
//!
//! `gio::DBusConnection::register_object` requires its closures to be
//! `Send + Sync` — a stricter bound than the underlying C API actually
//! needs for this usage. In practice, GDBus dispatches every method-call
//! and property callback through the connection's thread-default main
//! context, which is the GTK main thread here, since `bus_own_name` is
//! called from it. Nothing in this module is ever touched from another
//! thread. [`crate::main_thread::MainThreadOnly`] satisfies that bound
//! without `unsafe`, by binding the value to the thread it was created
//! on and panicking on access from any other.
//!
//! State changes (track change, play/pause, seek, volume) are pushed
//! out as `PropertiesChanged` signals via a periodic poll, comparing a
//! snapshot tick to tick so a signal only goes out when something
//! actually changed.

use crate::player::RepeatMode;
use crate::ui::AppState;
use gio::glib;
use gio::glib::Variant;
use gio::prelude::*;
use gstreamer as gst;
use std::cell::RefCell;
use crate::main_thread::MainThreadOnly;
use std::rc::Rc;
use std::time::Duration;

const BUS_NAME: &str = "org.mpris.MediaPlayer2.cratesound";
const OBJECT_PATH: &str = "/org/mpris/MediaPlayer2";

/// The basename (no `.desktop` suffix) of the desktop entry this
/// application installs: the application id, because that is the name
/// the desktop looks the entry up by (`xtask/src/menu.rs` says why).
/// Checked against that file by a test.
const DESKTOP_ENTRY: &str = "org.cratesound.Player";

const INTROSPECTION_XML: &str = r#"
<node>
  <interface name="org.mpris.MediaPlayer2">
    <method name="Raise"/>
    <method name="Quit"/>
    <property name="CanQuit" type="b" access="read"/>
    <property name="CanRaise" type="b" access="read"/>
    <property name="HasTrackList" type="b" access="read"/>
    <property name="Identity" type="s" access="read"/>
    <property name="DesktopEntry" type="s" access="read"/>
    <property name="SupportedUriSchemes" type="as" access="read"/>
    <property name="SupportedMimeTypes" type="as" access="read"/>
  </interface>
  <interface name="org.mpris.MediaPlayer2.Player">
    <method name="Next"/>
    <method name="Previous"/>
    <method name="Pause"/>
    <method name="PlayPause"/>
    <method name="Stop"/>
    <method name="Play"/>
    <method name="Seek">
      <arg direction="in" type="x" name="Offset"/>
    </method>
    <method name="SetPosition">
      <arg direction="in" type="o" name="TrackId"/>
      <arg direction="in" type="x" name="Position"/>
    </method>
    <method name="OpenUri">
      <arg direction="in" type="s" name="Uri"/>
    </method>
    <signal name="Seeked">
      <arg type="x" name="Position"/>
    </signal>
    <property name="PlaybackStatus" type="s" access="read"/>
    <property name="LoopStatus" type="s" access="readwrite"/>
    <property name="Rate" type="d" access="readwrite"/>
    <property name="Shuffle" type="b" access="readwrite"/>
    <property name="Metadata" type="a{sv}" access="read"/>
    <property name="Volume" type="d" access="readwrite"/>
    <property name="Position" type="x" access="read"/>
    <property name="MinimumRate" type="d" access="read"/>
    <property name="MaximumRate" type="d" access="read"/>
    <property name="CanGoNext" type="b" access="read"/>
    <property name="CanGoPrevious" type="b" access="read"/>
    <property name="CanPlay" type="b" access="read"/>
    <property name="CanPause" type="b" access="read"/>
    <property name="CanSeek" type="b" access="read"/>
    <property name="CanControl" type="b" access="read"/>
  </interface>
</node>
"#;

/// Registers the MPRIS D-Bus service and starts pushing state-change
/// signals. Safe to call once at startup; if another instance already
/// owns the name, name acquisition is simply lost and MPRIS integration
/// is unavailable for this run — never fatal, the application works
/// fine without it.
pub fn install(state: Rc<RefCell<AppState>>) {
    let state = MainThreadOnly::new(state);
    gio::bus_own_name(
        gio::BusType::Session,
        BUS_NAME,
        gio::BusNameOwnerFlags::NONE,
        move |connection, _name| {
            if let Err(e) = register_objects(&connection, state.clone()) {
                eprintln!("cratesound: failed to register MPRIS objects: {e}");
                return;
            }
            start_property_sync(connection, state.clone());
        },
        |_, _| {},
        |_, _| {
            eprintln!("cratesound: could not acquire the MPRIS D-Bus name (another instance may already own it) — lock-screen/media-key integration is unavailable this session");
        },
    );
}

fn register_objects(connection: &gio::DBusConnection, state: MainThreadOnly<Rc<RefCell<AppState>>>) -> Result<(), glib::Error> {
    let node = gio::DBusNodeInfo::for_xml(INTROSPECTION_XML)?;
    for interface in node.interfaces() {
        let state_call = state.clone();
        let state_get = state.clone();
        let state_set = state.clone();
        connection.register_object(
            OBJECT_PATH,
            interface,
            move |_conn, _sender, _path, iface, method, params, invocation| {
                state_call.with(|state| handle_method_call(state, iface, method, &params, invocation));
            },
            move |_conn, _sender, _path, iface, prop| state_get.with(|state| get_property(state, iface, prop)),
            move |_conn, _sender, _path, iface, prop, value| state_set.with(|state| set_property(state, iface, prop, &value)),
        )?;
    }
    Ok(())
}

fn handle_method_call(state: &Rc<RefCell<AppState>>, interface: &str, method: &str, params: &Variant, invocation: gio::DBusMethodInvocation) {
    let st = state.borrow();
    let player = &st.player;
    match (interface, method) {
        ("org.mpris.MediaPlayer2", "Raise") => {
            // No window handle is threaded through to this module — an
            // MPRIS client calling Raise on a single-window player is a
            // rare path, and a no-op here is harmless; every other
            // MPRIS method still works normally.
        }
        ("org.mpris.MediaPlayer2", "Quit") => {
            // The same way out as the tray's Quit, session written first
            // (see `ui::quit`). Answered before, so the caller is not
            // left waiting on a reply from a process that is leaving.
            //
            // `st` (a shared borrow of `state`) is still alive here.
            // `save_session` takes another shared borrow, which
            // `RefCell` permits; it never borrows mutably, so this
            // cannot panic with `BorrowMutError`.
            invocation.return_value(None);
            crate::ui::quit(state);
            return;
        }
        ("org.mpris.MediaPlayer2.Player", "Next") => {
            let _ = player.next();
        }
        ("org.mpris.MediaPlayer2.Player", "Previous") => {
            let _ = player.previous();
        }
        ("org.mpris.MediaPlayer2.Player", "Pause") => {
            let _ = player.pause();
        }
        ("org.mpris.MediaPlayer2.Player", "Play") => {
            if player.current_item().is_some() {
                let _ = player.resume();
            } else {
                // The same as `controls::toggle_play_pause`: with
                // nothing loaded, `play_current` is a no-op, and an
                // MPRIS client's Play would do nothing at all.
                let _ = player.play_from_rest();
            }
        }
        ("org.mpris.MediaPlayer2.Player", "PlayPause") => {
            crate::ui::controls::toggle_play_pause(player);
        }
        ("org.mpris.MediaPlayer2.Player", "Stop") => {
            let _ = player.stop();
        }
        ("org.mpris.MediaPlayer2.Player", "Seek") => {
            if let Some((offset_us,)) = params.get::<(i64,)>() {
                if let Some(pos) = player.position() {
                    let _ = player.seek(seek_target(pos.nseconds(), offset_us));
                }
            }
        }
        ("org.mpris.MediaPlayer2.Player", "SetPosition") => {
            // The track id is an object path, `o`. The call is ignored
            // when it names another track or a position outside this
            // one, as the MPRIS specification says it must be.
            if let Some((track_id, position_us)) = params.get::<(glib::variant::ObjectPath, i64)>() {
                let current = player.current_item().map(|item| track_object_path(&item));
                let length_us = player.duration().map(|d| (d.nseconds() / 1000) as i64);
                if set_position_applies(current.as_deref(), length_us, track_id.as_str(), position_us) {
                    let _ = player.seek(position_target(position_us));
                }
            }
        }
        ("org.mpris.MediaPlayer2.Player", "OpenUri") => {
            // Not supported — the library is deliberately built only
            // from folders the user explicitly added — but silently a
            // no-op rather than an error, matching how most MPRIS
            // clients don't expect this call to fail hard.
        }
        _ => {}
    }
    invocation.return_value(None);
}

/// Where a relative `Seek` lands: the current position plus a
/// client-supplied offset in microseconds, which may be negative.
///
/// Saturating throughout, because the offset arrives from whatever
/// called this D-Bus method and a release build has no overflow checks
/// — an unbounded value scaled up to nanoseconds would otherwise wrap
/// into a target unrelated to what was asked for. The final step goes
/// through `clock_from_nanos`, since saturating lands exactly on the
/// one value `ClockTime` refuses to be built from.
fn seek_target(position_ns: u64, offset_us: i64) -> gst::ClockTime {
    let offset_ns = offset_us.saturating_mul(1000);
    let target = (position_ns.min(i64::MAX as u64) as i64).saturating_add(offset_ns).max(0);
    crate::player::clock_from_nanos(target as u64)
}

/// Where an absolute `SetPosition` lands. Same reasoning as
/// [`seek_target`]; a negative position means the start of the track.
fn position_target(position_us: i64) -> gst::ClockTime {
    crate::player::clock_from_nanos((position_us.max(0) as u128) * 1000)
}

fn get_property(state: &Rc<RefCell<AppState>>, interface: &str, property: &str) -> Variant {
    let st = state.borrow();
    let player = &st.player;
    match (interface, property) {
        ("org.mpris.MediaPlayer2", "CanQuit") => true.to_variant(),
        ("org.mpris.MediaPlayer2", "CanRaise") => false.to_variant(),
        ("org.mpris.MediaPlayer2", "HasTrackList") => false.to_variant(),
        ("org.mpris.MediaPlayer2", "Identity") => "CrateSound".to_variant(),
        // The basename of the .desktop file `cargo xtask menu`
        // writes — `~/.local/share/applications/org.cratesound.Player.desktop`.
        // This is how a media indicator finds the application's name and
        // icon, and how it launches or raises it. A test below reads
        // `xtask/src/menu.rs` and fails if the two drift.
        ("org.mpris.MediaPlayer2", "DesktopEntry") => DESKTOP_ENTRY.to_variant(),
        ("org.mpris.MediaPlayer2", "SupportedUriSchemes") => Vec::<String>::new().to_variant(),
        ("org.mpris.MediaPlayer2", "SupportedMimeTypes") => Vec::<String>::new().to_variant(),

        ("org.mpris.MediaPlayer2.Player", "PlaybackStatus") => playback_status(player).to_variant(),
        ("org.mpris.MediaPlayer2.Player", "LoopStatus") => loop_status(player.repeat()).to_variant(),
        ("org.mpris.MediaPlayer2.Player", "Rate") => 1.0f64.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "Shuffle") => player.shuffle().to_variant(),
        ("org.mpris.MediaPlayer2.Player", "Metadata") => metadata_variant(player),
        ("org.mpris.MediaPlayer2.Player", "Volume") => player.volume().to_variant(),
        ("org.mpris.MediaPlayer2.Player", "Position") => position_micros(player).to_variant(),
        ("org.mpris.MediaPlayer2.Player", "MinimumRate") => 1.0f64.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "MaximumRate") => 1.0f64.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanGoNext") => player.has_navigable_context().to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanGoPrevious") => player.has_navigable_context().to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanPlay") => true.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanPause") => true.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanSeek") => true.to_variant(),
        ("org.mpris.MediaPlayer2.Player", "CanControl") => true.to_variant(),
        // Never actually reached: GDBus only calls this for properties
        // declared in the introspection XML above, which this match
        // covers exhaustively — kept as a safe, well-typed fallback
        // rather than panicking if the two ever drift out of sync.
        _ => false.to_variant(),
    }
}

fn set_property(state: &Rc<RefCell<AppState>>, interface: &str, property: &str, value: &Variant) -> bool {
    if interface != "org.mpris.MediaPlayer2.Player" {
        return false;
    }
    let st = state.borrow();
    let player = &st.player;
    match property {
        "Volume" => {
            if let Some(v) = value.get::<f64>() {
                player.set_volume(v);
                return true;
            }
        }
        "LoopStatus" => {
            if let Some(s) = value.get::<String>() {
                player.set_repeat(repeat_for_loop_status(&s, player.repeat()));
                return true;
            }
        }
        "Shuffle" => {
            // Written while already so — a client writing back what it
            // read — it would rebuild the play order in the middle of
            // playing: what had been heard would come round again, and
            // Previous would lose the way back. The window's own button
            // asks first too.
            if let Some(on) = value.get::<bool>() {
                if player.shuffle() != on {
                    player.set_shuffle(on);
                }
                return true;
            }
        }
        _ => {}
    }
    false
}

fn playback_status(player: &crate::player::Player) -> &'static str {
    if player.current_item().is_none() {
        "Stopped"
    } else if player.is_playing() {
        "Playing"
    } else {
        "Paused"
    }
}

/// The repeat mode a written `LoopStatus` asks for. MPRIS has no word
/// for Repeat Album and is told "Playlist" for it, so "Playlist" written
/// back under Repeat Album leaves it there: read and written back by a
/// client, it would otherwise turn Repeat Album into Repeat Playlist.
fn repeat_for_loop_status(status: &str, now: RepeatMode) -> RepeatMode {
    match status {
        "Track" => RepeatMode::Track,
        "Playlist" if now == RepeatMode::Album => RepeatMode::Album,
        "Playlist" => RepeatMode::Playlist,
        _ => RepeatMode::Off,
    }
}

fn loop_status(mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => "None",
        RepeatMode::Track => "Track",
        RepeatMode::Album | RepeatMode::Playlist => "Playlist",
    }
}

fn position_micros(player: &crate::player::Player) -> i64 {
    known_position_micros(player).unwrap_or(0)
}

fn known_position_micros(player: &crate::player::Player) -> Option<i64> {
    player.position().map(|p| (p.nseconds() / 1000) as i64)
}

/// The body of `PropertiesChanged`, `(sa{sv}as)`. Built as a tuple, the
/// dictionary would go in as a `Variant` and come out boxed — `(svas)`
/// — and no client takes a signal of the wrong shape: GDBus drops it
/// with a warning, Qt and zbus fail to read it, and the lock screen and
/// the panel would keep the track and the state they had read at
/// launch. The tray's layout meets the same in this glib
/// (`tray::the_layout`).
fn properties_changed_body(changed: Variant) -> Variant {
    Variant::tuple_from_iter(["org.mpris.MediaPlayer2.Player".to_variant(), changed, Vec::<String>::new().to_variant()])
}

/// A valid D-Bus object path naming one track — MPRIS requires
/// `mpris:trackid` to be an object path, not a plain string. It need
/// not mean anything to clients, only be stable, valid, and different
/// for different tracks: the start of a cue track is part of it,
/// because every track of one cue sheet shares one file.
fn track_object_path(item: &crate::player::QueueItem) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    item.path.hash(&mut hasher);
    item.trim.map(|(start, _)| start.nseconds()).hash(&mut hasher);
    format!("/org/cratesound/Track/{}", hasher.finish())
}

/// The MPRIS rule for `SetPosition`: a call naming a track other than
/// the current one is stale and is ignored, and so is a position before
/// the start or past the end of the track.
fn set_position_applies(current_track: Option<&str>, length_us: Option<i64>, asked_track: &str, position_us: i64) -> bool {
    current_track == Some(asked_track) && position_us >= 0 && length_us.is_none_or(|length| position_us <= length)
}

fn object_path_variant(path: &str) -> Variant {
    glib::Variant::parse(None, &format!("objectpath '{path}'")).unwrap_or_else(|_| glib::Variant::parse(None, "objectpath '/'").expect("'/' is always a valid object path"))
}

fn metadata_variant(player: &crate::player::Player) -> Variant {
    let dict = glib::VariantDict::new(None);
    match player.current_item() {
        Some(item) => {
            dict.insert_value("mpris:trackid", &object_path_variant(&track_object_path(&item)));
            dict.insert("xesam:title", &item.title);
            // A track with no album or artist of its own says none, rather than an empty one.
            if !item.album.is_empty() {
                dict.insert("xesam:album", &item.album);
            }
            if !item.artist.is_empty() {
                dict.insert("xesam:artist", vec![item.artist.clone()]);
            }
            if let Some(dur) = player.duration() {
                dict.insert("mpris:length", (dur.nseconds() / 1000) as i64);
            }
        }
        None => {
            dict.insert_value("mpris:trackid", &object_path_variant("/org/mpris/MediaPlayer2/TrackList/NoTrack"));
        }
    }
    dict.end()
}

/// A snapshot of the fields pushed as `PropertiesChanged`, compared tick
/// to tick so a signal only goes out when something actually changed.
#[derive(PartialEq, Clone)]
struct Snapshot {
    playback_status: &'static str,
    /// The track's id rather than its file: every track of a cue sheet
    /// shares one file, and keyed on the file a lock screen would keep
    /// showing the first of them for the whole side.
    track_id: Option<String>,
    volume_permille: i64,
    shuffle: bool,
    loop_status: &'static str,
    /// `CanGoNext`/`CanGoPrevious`. Left out of the snapshot, a change in
    /// them alone would never be announced: a lock screen would keep its
    /// Next button lit after the album ended, or dim once a new one began.
    can_go: bool,
    /// `mpris:length`, which a file's pipeline may know only a moment
    /// after the track id changed.
    length_us: Option<i64>,
}

fn snapshot(player: &crate::player::Player) -> Snapshot {
    Snapshot {
        playback_status: playback_status(player),
        track_id: player.current_item().map(|i| track_object_path(&i)),
        volume_permille: (player.volume() * 1000.0).round() as i64,
        shuffle: player.shuffle(),
        loop_status: loop_status(player.repeat()),
        can_go: player.has_navigable_context(),
        length_us: player.duration().map(|d| (d.nseconds() / 1000) as i64),
    }
}

/// One look at the position: the track, where in it, and whether it was
/// playing.
type Look = (Option<String>, i64, bool);

/// Whether the position moved other than by playing — a seek, which
/// MPRIS asks to be told with `Seeked`. `last` is the previous look:
/// its track, its position, and whether it was playing; `elapsed_us` is
/// the time since it. A new track is not a seek (the `Metadata` change
/// says so), and a playing track is expected to have moved on by the
/// time that passed. A fixed allowance, 700 ms whatever the time between
/// looks, would announce a seek on every track change and whenever the
/// window's thread was late.
///
/// Played for all of the time between two looks, for none of it, or —
/// when playing began or stopped in between — for some of it. Taken as
/// all or none, every pause and every resume would be announced as a
/// seek.
fn seeked(last: Option<&Look>, track: &Option<String>, position_us: i64, playing: bool, elapsed_us: i64) -> bool {
    // How far, in µs, the position may stray from where playing would put
    // it before it is taken for a seek, the looks never being exactly on
    // time. 300 ms is tuned by hand, not measured.
    const SLACK_US: i64 = 300_000;
    match last {
        Some((last_track, last_position, was_playing)) if last_track == track => {
            let least = if *was_playing && playing { elapsed_us } else { 0 };
            let most = if *was_playing || playing { elapsed_us } else { 0 };
            position_us < last_position + least - SLACK_US || position_us > last_position + most + SLACK_US
        }
        _ => false,
    }
}

/// Polls for changes and emits `org.freedesktop.DBus.Properties.
/// PropertiesChanged` on the Player interface — the mechanism MPRIS
/// clients (lock screens, media indicators) actually use to update
/// themselves live, rather than polling the application directly.
fn start_property_sync(connection: gio::DBusConnection, state: MainThreadOnly<Rc<RefCell<AppState>>>) {
    let last: Rc<RefCell<Option<Snapshot>>> = Rc::new(RefCell::new(None));
    let last_position: Rc<RefCell<Option<(Look, std::time::Instant)>>> = Rc::new(RefCell::new(None));
    glib::timeout_add_local(Duration::from_millis(600), move || {
        let st = state.with(|state| state.clone());
        let st = st.borrow();
        let player = &st.player;
        let current = snapshot(player);
        let mut last_ref = last.borrow_mut();
        let track = current.track_id.clone();
        let playing = current.playback_status == "Playing";
        let changed = last_ref.as_ref() != Some(&current);
        if changed {
            *last_ref = Some(current);
            drop(last_ref);
            let changed_props = glib::VariantDict::new(None);
            changed_props.insert("PlaybackStatus", playback_status(player));
            changed_props.insert("Metadata", metadata_variant(player));
            changed_props.insert("Volume", player.volume());
            changed_props.insert("Shuffle", player.shuffle());
            changed_props.insert("LoopStatus", loop_status(player.repeat()));
            changed_props.insert("CanGoNext", player.has_navigable_context());
            changed_props.insert("CanGoPrevious", player.has_navigable_context());
            let body = properties_changed_body(changed_props.end());
            let _ = connection.emit_signal(None::<&str>, OBJECT_PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged", Some(&body));
        }
        // A seek needs its own `Seeked` signal, so clients snap their
        // position indicator at once instead of drifting until it
        // settles on its own.
        // A position the pipeline cannot give is no look at all: read as
        // 0, it would announce a seek to the start and then one back.
        let Some(now_us) = known_position_micros(player) else { return glib::ControlFlow::Continue };
        let now = std::time::Instant::now();
        let previous = last_position.borrow_mut().replace(((track.clone(), now_us, playing), now));
        if let Some((look, at)) = &previous {
            if seeked(Some(look), &track, now_us, playing, now.duration_since(*at).as_micros() as i64) {
                let _ = connection.emit_signal(None::<&str>, OBJECT_PATH, "org.mpris.MediaPlayer2.Player", "Seeked", Some(&(now_us,).to_variant()));
            }
        }
        glib::ControlFlow::Continue
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `SetPosition` carries an `i64` of microseconds straight from
    /// whatever program on the session bus called it. Scaled to
    /// nanoseconds that overflows, saturates to `u64::MAX`, and
    /// `ClockTime::from_nseconds` panics on exactly that value — so any
    /// program on the bus could take this one down with one method
    /// call.
    #[test]
    fn an_absurd_set_position_clamps_instead_of_taking_the_process_down() {
        assert_eq!(position_target(0), gst::ClockTime::ZERO);
        assert_eq!(position_target(1_500_000).mseconds(), 1500);
        assert_eq!(position_target(-5), gst::ClockTime::ZERO, "before the start of the track means the start of the track");
        assert_eq!(position_target(i64::MAX), gst::ClockTime::MAX);
    }

    /// The same for a relative `Seek`, whose offset may also be
    /// negative and larger than the position it is subtracted from.
    #[test]
    fn a_relative_seek_stays_inside_what_a_clock_time_can_hold() {
        assert_eq!(seek_target(10_000_000_000, 5_000_000).seconds(), 15, "ten seconds in, five seconds forward");
        assert_eq!(seek_target(10_000_000_000, -5_000_000).seconds(), 5);
        assert_eq!(seek_target(1_000_000_000, -999_999_999), gst::ClockTime::ZERO, "seeking back past the start lands at the start");
        // The arithmetic runs in `i64`, so the furthest a seek can be
        // asked to go is `i64::MAX` nanoseconds — around 292 years,
        // well inside what a `ClockTime` holds. The point is that it
        // arrives there rather than wrapping or panicking.
        assert_eq!(seek_target(u64::MAX - 1, i64::MAX).nseconds(), i64::MAX as u64);
        assert_eq!(seek_target(0, i64::MIN), gst::ClockTime::ZERO);
    }

    /// `DesktopEntry` is only useful if it names a file that is really
    /// there: it is how a lock screen or media indicator finds this
    /// application's name and icon. `cargo xtask menu` is what writes
    /// the entry for the installed player, so its `DESKTOP_ID` is the
    /// authority.
    #[test]
    fn the_advertised_desktop_entry_is_the_one_the_menu_gets() {
        let menu = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("xtask/src/menu.rs")).expect("xtask/src/menu.rs sits beside src/");
        let expected = format!("pub const DESKTOP_ID: &str = \"{DESKTOP_ENTRY}\";");
        assert!(menu.contains(&expected), "cargo xtask menu writes a different desktop file than MPRIS advertises ({expected})");
    }

    /// A desktop's seek bar sends `SetPosition` with the track id as an
    /// object path, `(ox)`.
    #[test]
    fn set_position_is_read_with_its_track_id_as_an_object_path() {
        let call = glib::Variant::parse(Some(glib::VariantTy::new("(ox)").unwrap()), "(objectpath '/org/cratesound/Track/7', int64 1500000)").unwrap();
        let (track, position) = call.get::<(glib::variant::ObjectPath, i64)>().expect("an (ox) call reads as (ObjectPath, i64)");
        assert_eq!(track.as_str(), "/org/cratesound/Track/7");
        assert_eq!(position, 1_500_000);
    }

    /// The specification's two refusals: a stale track id, and a
    /// position outside the track.
    #[test]
    fn set_position_ignores_another_track_and_a_position_outside_this_one() {
        let here = Some("/org/cratesound/Track/7");
        assert!(set_position_applies(here, Some(200_000_000), "/org/cratesound/Track/7", 1_500_000));
        assert!(!set_position_applies(here, Some(200_000_000), "/org/cratesound/Track/8", 1_500_000), "another track");
        assert!(!set_position_applies(here, Some(200_000_000), "/org/cratesound/Track/7", -1), "before the start");
        assert!(!set_position_applies(here, Some(200_000_000), "/org/cratesound/Track/7", 200_000_001), "past the end");
        assert!(!set_position_applies(None, None, "/org/cratesound/Track/7", 0), "nothing playing");
    }

    /// A seek is a position that moved other than by playing — not a
    /// new track, not a late look at a playing one.
    #[test]
    fn only_a_jump_the_playing_does_not_explain_is_a_seek() {
        let t = Some("/org/cratesound/Track/1".to_string());
        let playing = (t.clone(), 10_000_000, true);
        assert!(!seeked(Some(&playing), &t, 10_600_000, true, 600_000), "played on as expected");
        assert!(!seeked(Some(&playing), &t, 12_000_000, true, 2_000_000), "a late look at a playing track");
        assert!(seeked(Some(&playing), &t, 60_000_000, true, 600_000), "jumped forward");
        assert!(seeked(Some(&playing), &t, 1_000_000, true, 600_000), "jumped back");
        let paused = (t.clone(), 10_000_000, false);
        assert!(!seeked(Some(&paused), &t, 10_000_000, false, 600_000));
        assert!(seeked(Some(&paused), &t, 30_000_000, false, 600_000), "moved while paused");
        assert!(!seeked(Some(&playing), &Some("/org/cratesound/Track/2".to_string()), 0, true, 600_000), "a new track is not a seek");
        assert!(!seeked(None, &t, 5_000_000, true, 0), "the first look has nothing to compare with");
        assert!(!seeked(Some(&playing), &t, 10_200_000, false, 600_000), "paused a fifth of a second after the last look");
        assert!(!seeked(Some(&paused), &t, 10_400_000, true, 600_000), "resumed between two looks");
        assert!(seeked(Some(&playing), &t, 40_000_000, false, 600_000), "paused, and moved as well");
    }

    /// `PropertiesChanged` in the shape the D-Bus specification gives it.
    #[test]
    fn properties_changed_is_a_string_a_dictionary_and_a_list() {
        let changed = glib::VariantDict::new(None);
        changed.insert("PlaybackStatus", "Playing");
        assert_eq!(("org.mpris.MediaPlayer2.Player", changed.end(), Vec::<String>::new()).to_variant().type_().as_str(), "(svas)", "test premise: a tuple boxes the dictionary, as a tuple of three builds it");
        assert_eq!(properties_changed_body(changed.end()).type_().as_str(), "(sa{sv}as)");
    }

    /// Repeat Album, read as "Playlist" and written back, stays Repeat
    /// Album; anything else is what it says.
    #[test]
    fn loop_status_written_back_keeps_repeat_album() {
        assert_eq!(repeat_for_loop_status("Playlist", RepeatMode::Album), RepeatMode::Album);
        assert_eq!(repeat_for_loop_status("Playlist", RepeatMode::Off), RepeatMode::Playlist);
        assert_eq!(repeat_for_loop_status("Track", RepeatMode::Album), RepeatMode::Track);
        assert_eq!(repeat_for_loop_status("None", RepeatMode::Album), RepeatMode::Off);
    }

    /// Two tracks of one cue sheet share a file and must not share an
    /// id, or a lock screen never hears that the track changed.
    #[test]
    fn two_tracks_of_one_cue_sheet_have_different_ids() {
        let item = |start: u64| crate::player::QueueItem {
            path: "/music/side-a.flac".into(),
            album_path: "/music".into(),
            display: String::new(),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            trim: Some((gst::ClockTime::from_seconds(start), None)),
        };
        assert_ne!(track_object_path(&item(0)), track_object_path(&item(245)));
        assert_eq!(track_object_path(&item(245)), track_object_path(&item(245)), "and the id is stable");
    }
}
