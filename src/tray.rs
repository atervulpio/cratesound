//! System tray integration, via the StatusNotifierItem D-Bus protocol
//! that GNOME (with the AppIndicator extension), KDE, COSMIC, XFCE and
//! others use for tray icons.
//!
//! Implemented directly over D-Bus rather than through a binding like
//! `libayatana-appindicator`, for the same reason MPRIS is (see
//! `mpris.rs`): it avoids adding a system library dependency to the
//! build for what amounts to registering one object and answering
//! property reads.
//!
//! Tray support is genuinely optional at runtime. If no
//! `StatusNotifierWatcher` is running — some desktops ship none by
//! default — registration simply fails, `is_available` stays false, and
//! the application falls back to quitting on window close rather than
//! hiding into a tray that would never appear. That fallback matters:
//! hiding the window with no tray icon to restore it from would leave
//! the application running with no way to reach it.

use gio::glib::Variant;
use gio::prelude::*;
use gtk4 as gtk;
use gtk4::gdk;
use gtk4::gdk_pixbuf;
use crate::main_thread::MainThreadOnly;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

const OBJECT_PATH: &str = "/StatusNotifierItem";
const MENU_PATH: &str = "/StatusNotifierMenu";
const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const WATCHER_INTERFACE: &str = "org.kde.StatusNotifierWatcher";

/// The name this player is known by in an icon theme — the window's own icon,
/// the menu entry's, and the tray's, all one name so all three resolve one
/// picture.
const ICON_NAME: &str = "cratesound";

/// **The sizes the picture is sent in.** A panel picks the one nearest the
/// height it has and scales what it gets, so what these four are for is to
/// make that scaling small: 24 and 32 are the ordinary panel, 48 and 64 are
/// the same two on a screen drawn at twice the size. Sending one size would
/// mean a picture stretched by somebody else on half the machines, and
/// sending every size in the file — 256 among them — is 262 kB down the bus
/// for a picture 24 places high.
const PIXMAP_SIZES: &[i32] = &[24, 32, 48, 64];

const INTROSPECTION_XML: &str = r#"
<node>
  <interface name="org.kde.StatusNotifierItem">
    <method name="Activate">
      <arg direction="in" type="i" name="x"/>
      <arg direction="in" type="i" name="y"/>
    </method>
    <method name="SecondaryActivate">
      <arg direction="in" type="i" name="x"/>
      <arg direction="in" type="i" name="y"/>
    </method>
    <method name="ContextMenu">
      <arg direction="in" type="i" name="x"/>
      <arg direction="in" type="i" name="y"/>
    </method>
    <method name="Scroll">
      <arg direction="in" type="i" name="delta"/>
      <arg direction="in" type="s" name="orientation"/>
    </method>
    <property name="Category" type="s" access="read"/>
    <property name="Id" type="s" access="read"/>
    <property name="Title" type="s" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="IconName" type="s" access="read"/>
    <property name="IconPixmap" type="a(iiay)" access="read"/>
    <property name="ToolTip" type="(sa(iiay)ss)" access="read"/>
    <property name="ItemIsMenu" type="b" access="read"/>
    <property name="Menu" type="o" access="read"/>
    <signal name="NewIcon"/>
    <signal name="NewToolTip"/>
    <signal name="NewStatus">
      <arg type="s" name="status"/>
    </signal>
  </interface>
</node>
"#;

/// **The menu a right-click on the tray icon opens.**
///
/// An item that answers `ContextMenu` with nothing and declares no menu at all
/// gives a right-click that does nothing on every desktop that asks for one.
///
/// This is `com.canonical.dbusmenu`, which is a second protocol beside
/// `StatusNotifierItem` — the item only says *where* its menu is, and the panel
/// asks the menu itself for its layout. Implemented here for the same reason
/// the item is: it is one object and four methods, against a system library.
///
/// **What is in it, and the test a line has to pass.** Show and Quit are things
/// a person cannot do any other way while the window is hidden; the transport
/// three are what every player puts there. Nothing else, because a tray menu
/// that mirrors the whole window is a window nobody asked for.
const MENU_XML: &str = r#"
<node>
  <interface name="com.canonical.dbusmenu">
    <method name="GetLayout">
      <arg direction="in" type="i" name="parentId"/>
      <arg direction="in" type="i" name="recursionDepth"/>
      <arg direction="in" type="as" name="propertyNames"/>
      <arg direction="out" type="u" name="revision"/>
      <arg direction="out" type="(ia{sv}av)" name="layout"/>
    </method>
    <method name="GetGroupProperties">
      <arg direction="in" type="ai" name="ids"/>
      <arg direction="in" type="as" name="propertyNames"/>
      <arg direction="out" type="a(ia{sv})" name="properties"/>
    </method>
    <method name="GetProperty">
      <arg direction="in" type="i" name="id"/>
      <arg direction="in" type="s" name="name"/>
      <arg direction="out" type="v" name="value"/>
    </method>
    <method name="Event">
      <arg direction="in" type="i" name="id"/>
      <arg direction="in" type="s" name="eventId"/>
      <arg direction="in" type="v" name="data"/>
      <arg direction="in" type="u" name="timestamp"/>
    </method>
    <method name="AboutToShow">
      <arg direction="in" type="i" name="id"/>
      <arg direction="out" type="b" name="needUpdate"/>
    </method>
    <property name="Version" type="u" access="read"/>
    <property name="Status" type="s" access="read"/>
    <property name="TextDirection" type="s" access="read"/>
    <property name="IconThemePath" type="as" access="read"/>
    <signal name="LayoutUpdated">
      <arg type="u" name="revision"/>
      <arg type="i" name="parent"/>
    </signal>
  </interface>
</node>
"#;

/// One line of the tray's menu: what it is called, and the word this player
/// answers to when it is chosen. A line with an empty word is a separator.
struct Line {
    id: i32,
    key: &'static str,
    command: &'static str,
}

const LINES: &[Line] = &[
    Line { id: 1, key: "tray.show", command: "show" },
    Line { id: 2, key: "", command: "" },
    // Says both, because it does both: labelled "Play", it would pause
    // the music it was chosen over. The menu's layout is sent once and not
    // followed, so a label that changed with the state would go stale.
    Line { id: 3, key: "tray.play_pause", command: "play_pause" },
    Line { id: 4, key: "tooltip.previous", command: "previous" },
    Line { id: 5, key: "tooltip.next", command: "next" },
    Line { id: 6, key: "", command: "" },
    Line { id: 7, key: "tray.quit", command: "quit" },
];

/// What one line says about itself. A line with no word is a separator, which is
/// the one kind that carries no label.
fn its_properties(
    line: &Line,
    lang: crate::i18n::Language,
) -> std::collections::HashMap<String, Variant> {
    let mut props: std::collections::HashMap<String, Variant> = std::collections::HashMap::new();
    if line.command.is_empty() {
        props.insert("type".into(), "separator".to_variant());
    } else {
        props.insert("label".into(), crate::i18n::tr(lang, line.key).to_variant());
        props.insert("enabled".into(), true.to_variant());
        props.insert("visible".into(), true.to_variant());
    }
    props
}

/// The menu from `parent` down: the root (0), with no properties of its own
/// and every line under it, or one line, which has nothing under it. `None`
/// for a number that is no line of this menu.
///
/// Answering with the whole menu whatever is asked would make a panel asking
/// for one item's layout take that item as having the whole menu under it.
///
/// **Built as one typed value and never out of `Variant`s.** A `Variant` put
/// inside a tuple comes out *boxed* — `(uv)` where the protocol wants
/// `(u(ia{sv}av))` — and gio then refuses to answer at all rather than send the
/// wrong shape, so the panel simply waits, with a warning in the log.
fn the_layout(parent: i32, lang: crate::i18n::Language) -> Option<Variant> {
    // The layout's revision. The menu never announces a new layout (no
    // `LayoutUpdated` is sent), so it stays the first.
    const REVISION: u32 = 1;
    if parent == 0 {
        let children: Vec<Variant> = LINES
            .iter()
            .map(|l| (l.id, its_properties(l, lang), Vec::<Variant>::new()).to_variant())
            .collect();
        let root: std::collections::HashMap<String, Variant> = std::collections::HashMap::new();
        return Some((REVISION, (0i32, root, children)).to_variant());
    }
    let line = LINES.iter().find(|l| l.id == parent)?;
    Some((REVISION, (line.id, its_properties(line, lang), Vec::<Variant>::new())).to_variant())
}

/// One property of one line, as `GetProperty` answers it: `(v)`. Here the
/// boxing the layout must avoid is the shape asked for. Nothing at all is
/// not a `v`, and gio refuses such a reply.
fn one_property(id: i32, name: &str, lang: crate::i18n::Language) -> Option<Variant> {
    let line = LINES.iter().find(|l| l.id == id)?;
    let value = its_properties(line, lang).remove(name)?;
    Some((value,).to_variant())
}

/// **The picture in the one layout `IconPixmap` accepts**, which is not the one
/// a picture is in: ARGB32, a byte a channel, **alpha first**, in network byte
/// order — big-endian, whatever this machine's own order is. A pixbuf is RGBA
/// (or RGB), and its rows are padded to a stride, so neither the order of the
/// channels nor the length of a row can be carried across as they are.
///
/// **It refuses rather than filling.** A buffer shorter than the picture it
/// claims to be means the two disagree, and a black pixel put in to make the
/// arithmetic come out is a crutch with a picture on top of it: nothing here
/// would ever say the panel had been handed something that is not the icon.
fn argb32_in_network_order(
    width: i32,
    height: i32,
    rowstride: i32,
    channels: i32,
    pixels: &[u8],
) -> Option<Vec<u8>> {
    if width <= 0 || height <= 0 || channels < 3 || rowstride < width * channels {
        return None;
    }
    let needed = ((height - 1) * rowstride + width * channels) as usize;
    if pixels.len() < needed {
        return None;
    }
    let mut out = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = (y * rowstride) as usize;
        for x in 0..width {
            let at = row + (x * channels) as usize;
            // Three channels is a picture that has no alpha, which is opaque.
            let alpha = if channels >= 4 { pixels[at + 3] } else { 0xff };
            out.extend_from_slice(&[alpha, pixels[at], pixels[at + 1], pixels[at + 2]]);
        }
    }
    Some(out)
}

/// **The picture itself, resolved the way every other icon in this window is
/// resolved** — by name, out of the icon theme — and then read off the disk at
/// the sizes above.
///
/// **Why the file and not the paintable:** what GTK hands back for a name is a
/// thing that knows how to draw itself, and getting pixels out of one means a
/// renderer and a surface for a picture this player already has as a file.
/// `file()` is the file GTK just found, and reading it is the direct way to its
/// pixels.
///
/// **It says nothing rather than saying the wrong thing.** `lookup_icon` never
/// fails — a name it does not know comes back as the theme's own
/// `image-missing` — so the theme is asked first whether it has this name at
/// all. Where it has not, the answer is an empty array, `IconName` stands
/// alone, and the panel does what it does with a name alone.
fn the_picture(theme: &gtk::IconTheme) -> Vec<(i32, i32, Vec<u8>)> {
    if !theme.has_icon(ICON_NAME) {
        return Vec::new();
    }
    let largest = PIXMAP_SIZES.iter().copied().max().unwrap_or(64);
    let found = theme.lookup_icon(
        ICON_NAME,
        &[],
        largest,
        1,
        gtk::TextDirection::None,
        gtk::IconLookupFlags::empty(),
    );
    let Some(path) = found.file().and_then(|f| f.path()) else {
        eprintln!("cratesound: the tray icon is not a file this process can read — the panel gets the name only");
        return Vec::new();
    };
    PIXMAP_SIZES
        .iter()
        .filter_map(|&size| {
            let drawn = gdk_pixbuf::Pixbuf::from_file_at_size(&path, size, size).ok()?;
            // Asked rather than assumed: a picture that is not square comes
            // back at its own proportions, and the protocol carries width and
            // height separately exactly so it can.
            let bytes = argb32_in_network_order(
                drawn.width(),
                drawn.height(),
                drawn.rowstride(),
                drawn.n_channels(),
                &drawn.read_pixel_bytes(),
            )?;
            Some((drawn.width(), drawn.height(), bytes))
        })
        .collect()
}

/// **What the panel is actually handed, and why this exists at all.**
///
/// A tray host looks `IconName` up in **its own** icon theme, not in the
/// player's. This player is one AppImage that installs nothing, and it carries
/// its icon inside itself — so the player's process resolves `cratesound` (the
/// bundle's share directory is first in its `XDG_DATA_DIRS`) and the panel's
/// process cannot. Where `cargo xtask menu` has put the file into the system
/// theme the name works; where the file is downloaded and run, the tray would
/// draw the desktop's own idea of a missing icon. So the picture itself is sent
/// over the bus as well, as `IconPixmap`.
///
/// **Both are kept, and that is the design rather than indecision.** The
/// protocol says a host should prefer the name where it can resolve it, which
/// keeps a desktop with its own icon theme looking like itself; the pixels are
/// what is left when it cannot.
fn the_picture_over_the_bus() -> Variant {
    let pixmaps = match gdk::Display::default() {
        Some(display) => the_picture(&gtk::IconTheme::for_display(&display)),
        None => Vec::new(),
    };
    if pixmaps.is_empty() {
        eprintln!("cratesound: no picture to send the tray — the panel has the name `{ICON_NAME}` and whatever its own theme makes of it");
    }
    pixmaps.to_variant()
}

/// **Asks the watcher to adopt this item**, which is done once at startup and
/// again every time a new watcher appears on the bus.
///
/// No watcher running means no tray on this desktop — not an error worth
/// interrupting anyone over, just a capability that stays switched off.
fn ask_the_watcher_to_adopt(
    connection: &gio::DBusConnection,
    bus_name: &str,
    available: MainThreadOnly<Rc<Cell<bool>>>,
    at_startup: bool,
) {
    let name = bus_name.to_string();
    connection.call(
        Some(WATCHER_NAME),
        WATCHER_PATH,
        WATCHER_INTERFACE,
        "RegisterStatusNotifierItem",
        Some(&(name,).to_variant()),
        None,
        gio::DBusCallFlags::NONE,
        3000,
        gio::Cancellable::NONE,
        move |result| match result {
            Ok(_) => available.with(|flag| flag.set(true)),
            Err(e) if at_startup => {
                eprintln!("cratesound: no system tray available on this desktop ({e}) — the close button will quit instead of hiding");
            }
            Err(e) => {
                // The host came back and would not take the icon, so there is
                // no icon to bring a hidden window back by: the close button
                // quits again rather than hiding.
                available.with(|flag| flag.set(false));
                eprintln!("cratesound: a tray host appeared but would not take the icon back ({e})");
            }
        },
    );
}

/// **A tray host is not permanent, and this is what notices.**
///
/// A tray applet restarted while the player runs drops every icon, and each
/// program has to put its own back. Registered once, at startup, and never
/// looked at again, the player would keep playing with its bus name still
/// there and only the icon gone, until the player itself was restarted.
///
/// A host is restarted when the panel is, when the session manager reloads it,
/// and when it crashes. `NameOwnerChanged` filtered on the watcher's own name
/// is how a program knows to come back: a new owner for
/// `org.kde.StatusNotifierWatcher` means a new host, and the item asks to be
/// adopted again. Nothing about the item itself changes — the object and the
/// bus name are the ones it has had all along.
///
/// **The third argument of that signal decides it**: `(name, old owner, new
/// owner)`, and an *empty* new owner is the host going away rather than
/// arriving. Registering against that would be asking a name nobody holds.
fn come_back_when_a_host_does(
    connection: &gio::DBusConnection,
    bus_name: &str,
    available: MainThreadOnly<Rc<Cell<bool>>>,
) {
    let name = bus_name.to_string();
    connection.signal_subscribe(
        Some("org.freedesktop.DBus"),
        Some("org.freedesktop.DBus"),
        Some("NameOwnerChanged"),
        Some("/org/freedesktop/DBus"),
        Some(WATCHER_NAME),
        gio::DBusSignalFlags::NONE,
        move |conn, _sender, _path, _iface, _signal, params| {
            let new_owner = params.child_value(2).get::<String>().unwrap_or_default();
            if new_owner.is_empty() {
                // The host went away and took the icon with it. Left true,
                // "close to tray" would go on hiding the window with nothing
                // on the panel to bring it back.
                available.with(|flag| flag.set(false));
            } else {
                ask_the_watcher_to_adopt(conn, &name, available.clone(), false);
            }
        },
    );
}

/// A handle the UI keeps to query whether the tray is actually usable
/// before relying on it for close-to-tray behavior.
#[derive(Clone)]
pub struct Tray {
    available: Rc<Cell<bool>>,
}

impl Tray {
    /// Whether a tray icon was successfully registered with a running
    /// watcher. False means close-to-tray must not be used — there'd be
    /// no icon to restore the window from.
    pub fn is_available(&self) -> bool {
        self.available.get()
    }
}

/// Registers a tray icon and the menu a right-click opens. `on_activate` runs
/// when the icon is clicked — the UI uses it to show and raise the window
/// again — and `on_command` runs with the word of whichever menu line was
/// chosen: `show`, `play_pause`, `previous`, `next`, `quit`.
pub fn install(
    on_activate: impl Fn() + 'static,
    on_command: impl Fn(&str) + 'static,
    lang: crate::i18n::Language,
) -> Tray {
    let available = Rc::new(Cell::new(false));
    let tray = Tray { available: available.clone() };

    // **Made the first time a panel asks, and kept.** Reading a PNG and scaling
    // it four ways is work this player has no reason to do at startup, when
    // there may be no watcher at all; and a panel that asks twice must not pay
    // twice. It never changes while the process runs — the icon is inside the
    // bundle — so there is nothing to invalidate.
    let picture: MainThreadOnly<Rc<RefCell<Option<Variant>>>> =
        MainThreadOnly::new(Rc::new(RefCell::new(None)));

    let on_activate = MainThreadOnly::new(Rc::new(on_activate));
    let on_command = MainThreadOnly::new(Rc::new(on_command));
    let available_for_cb = MainThreadOnly::new(available);

    // A unique bus name per process: the watcher identifies items by
    // the name that registered them, so a second instance must not
    // collide with the first.
    let bus_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
    let bus_name_for_closure = bus_name.clone();

    gio::bus_own_name(
        gio::BusType::Session,
        &bus_name,
        gio::BusNameOwnerFlags::NONE,
        move |connection, _name| {
            let node = match gio::DBusNodeInfo::for_xml(INTROSPECTION_XML) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("cratesound: could not parse tray interface definition: {e}");
                    return;
                }
            };
            let Some(interface) = node.interfaces().first().cloned() else { return };

            let on_activate_for_call = on_activate.clone();
            let registration = connection.register_object(
                OBJECT_PATH,
                &interface,
                move |_conn, _sender, _path, _iface, method, _params, invocation| {
                    // Both a plain click and a middle click bring the
                    // window back; there's only one sensible thing for a
                    // single-window player to do here. The menu a panel
                    // opens on a right click is the separate object at
                    // `MENU_PATH`, below; `ContextMenu` is for a panel
                    // that draws none of its own, and has nothing to do.
                    if matches!(method, "Activate" | "SecondaryActivate") {
                        on_activate_for_call.with(|f| f());
                    }
                    invocation.return_value(None);
                },
                {
                    let picture = picture.clone();
                    move |_conn, _sender, _path, _iface, prop| match prop {
                        "IconPixmap" => picture.with(|kept| {
                            kept.borrow_mut().get_or_insert_with(the_picture_over_the_bus).clone()
                        }),
                        _ => get_property(prop),
                    }
                },
                move |_conn, _sender, _path, _iface, _prop, _value| false,
            );
            if let Err(e) = registration {
                eprintln!("cratesound: could not register the tray icon object: {e}");
                return;
            }

            // **The menu is a second object on the same connection.** The item
            // says only where it is; the panel asks it for its own layout.
            let menu_node = match gio::DBusNodeInfo::for_xml(MENU_XML) {
                Ok(n) => n,
                Err(e) => {
                    eprintln!("cratesound: could not parse the tray menu definition: {e}");
                    return;
                }
            };
            if let Some(menu_interface) = menu_node.interfaces().first().cloned() {
                let on_command_for_call = on_command.clone();
                let registered = connection.register_object(
                    MENU_PATH,
                    &menu_interface,
                    move |_conn, _sender, _path, _iface, method, params, invocation| {
                        match method {
                            "GetLayout" => {
                                let parent = params.child_value(0).get::<i32>().unwrap_or(0);
                                match the_layout(parent, lang) {
                                    Some(layout) => invocation.return_value(Some(&layout)),
                                    None => invocation.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", &format!("no menu item {parent}")),
                                }
                            }
                            "GetProperty" => {
                                let id = params.child_value(0).get::<i32>().unwrap_or(-1);
                                let name = params.child_value(1).get::<String>().unwrap_or_default();
                                match one_property(id, &name, lang) {
                                    Some(value) => invocation.return_value(Some(&value)),
                                    None => invocation.return_dbus_error("org.freedesktop.DBus.Error.InvalidArgs", &format!("menu item {id} has no property {name}")),
                                }
                            }
                            "AboutToShow" => invocation.return_value(Some(&(false,).to_variant())),
                            "Event" => {
                                // (id, eventId, data, timestamp) — only a
                                // click on a line is acted on, and the line is
                                // found by its own number.
                                let chosen = params.child_value(0).get::<i32>().unwrap_or(0);
                                let what = params.child_value(1).get::<String>().unwrap_or_default();
                                if what == "clicked" {
                                    if let Some(line) = LINES.iter().find(|l| l.id == chosen) {
                                        if !line.command.is_empty() {
                                            let word = line.command;
                                            on_command_for_call.with(|f| f(word));
                                        }
                                    }
                                }
                                invocation.return_value(None);
                            }
                            "GetGroupProperties" => {
                                let all: Vec<(i32, std::collections::HashMap<String, Variant>)> =
                                    LINES.iter().map(|l| (l.id, its_properties(l, lang))).collect();
                                invocation.return_value(Some(&(all,).to_variant()));
                            }
                            _ => invocation.return_value(None),
                        }
                    },
                    move |_conn, _sender, _path, _iface, prop| match prop {
                        "Version" => 3u32.to_variant(),
                        "Status" => "normal".to_variant(),
                        "TextDirection" => "ltr".to_variant(),
                        // Unreachable for the four declared above; a
                        // well-typed answer rather than a panic if the XML and
                        // this ever drift.
                        _ => Vec::<String>::new().to_variant(),
                    },
                    move |_conn, _sender, _path, _iface, _prop, _value| false,
                );
                if let Err(e) = registered {
                    eprintln!("cratesound: could not register the tray menu: {e}");
                }
            }

            // **Both halves.** Ask the watcher that is there now, and keep
            // listening for the one that replaces it.
            let available_for_cb = available_for_cb.clone();
            let bus_name_for_call = bus_name_for_closure.clone();
            come_back_when_a_host_does(&connection, &bus_name_for_call, available_for_cb.clone());
            ask_the_watcher_to_adopt(&connection, &bus_name_for_call, available_for_cb, true);
        },
        |_, _| {},
        |_, _| {},
    );

    tray
}

fn get_property(property: &str) -> Variant {
    match property {
        "Category" => "ApplicationStatus".to_variant(),
        "Id" => "cratesound".to_variant(),
        "Title" => "CrateSound".to_variant(),
        "Status" => "Active".to_variant(),
        // A themed icon name, which every desktop that implements this protocol
        // resolves through its own icon theme — so where the file has been put
        // into that theme, the tray icon is the same picture as the menu
        // entry's and follows the rest of the system's appearance.
        //
        // **Its own icon**: the crate of records in
        // `design/cratesound.png`. `cargo xtask menu` puts the
        // file into the icon theme under this very name.
        //
        // **And where nothing was installed, the name is a promise this player
        // cannot keep**, because the theme that is asked is the panel's and not
        // the player's. That is what `IconPixmap` is for, above; the two together are
        // the whole answer, and neither is enough alone.
        "IconName" => ICON_NAME.to_variant(),
        // (icon name, icon pixmaps, title, description) — the tooltip's own
        // pixmap array is left empty on purpose: its name is
        // `multimedia-player-symbolic`, which is a standard name every icon
        // theme carries, so there is nothing here that a panel can fail to
        // resolve.
        "ToolTip" => ("multimedia-player-symbolic", Vec::<(i32, i32, Vec<u8>)>::new(), "CrateSound", "").to_variant(),
        "ItemIsMenu" => false.to_variant(),
        // **Where the menu is.** Without this the panel has nothing to ask and
        // a right-click does nothing.
        "Menu" => gio::glib::variant::ObjectPath::try_from(MENU_PATH.to_string())
            .map(|p| p.to_variant())
            .unwrap_or_else(|_| MENU_PATH.to_variant()),
        // Unreachable for properties declared in the XML above; a
        // well-typed fallback rather than a panic if the two ever drift.
        _ => "".to_variant(),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    /// The menu answers what it is asked, in the shapes it declares: the
    /// whole menu, one line of it, one property of one line — and nothing
    /// for what it does not have.
    #[test]
    fn the_menu_answers_for_the_item_it_is_asked_about() {
        let lang = crate::i18n::Language::English;
        assert_eq!(the_layout(0, lang).unwrap().type_().to_string(), "(u(ia{sv}av))");
        let one = the_layout(7, lang).expect("Quit is a line");
        assert_eq!(one.type_().to_string(), "(u(ia{sv}av))");
        assert_eq!(one.child_value(1).child_value(0).get::<i32>(), Some(7));
        assert_eq!(one.child_value(1).child_value(2).n_children(), 0, "a line has nothing under it");
        assert!(the_layout(99, lang).is_none());

        let label = one_property(7, "label", lang).expect("Quit has a label");
        assert_eq!(label.type_().to_string(), "(v)");
        assert_eq!(label.child_value(0).as_variant().and_then(|v| v.get::<String>()).as_deref(), Some(crate::i18n::tr(lang, "tray.quit")));
        assert!(one_property(2, "label", lang).is_none(), "a separator has no label");
        assert!(one_property(99, "label", lang).is_none());
    }

    /// Alpha first, then red, green and blue — and the padding at the end of a
    /// row is dropped rather than sent. Both halves of the shape the protocol
    /// asks for, on a picture small enough to write out by hand.
    #[test]
    fn the_bytes_are_argb_and_the_row_padding_is_dropped() {
        // 2x2, four channels, a stride two bytes longer than the row needs.
        let rowstride = 2 * 4 + 2;
        let mut pixels = vec![0u8; (rowstride * 2) as usize];
        pixels[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0x40]); // r g b a
        pixels[4..8].copy_from_slice(&[0x11, 0x21, 0x31, 0x41]);
        pixels[8..10].copy_from_slice(&[0xee, 0xee]); // padding, must not travel
        let second = rowstride as usize;
        pixels[second..second + 4].copy_from_slice(&[0x12, 0x22, 0x32, 0x42]);
        pixels[second + 4..second + 8].copy_from_slice(&[0x13, 0x23, 0x33, 0x43]);

        let bytes = argb32_in_network_order(2, 2, rowstride, 4, &pixels).expect("a whole picture");
        assert_eq!(
            bytes,
            vec![
                0x40, 0x10, 0x20, 0x30, 0x41, 0x11, 0x21, 0x31, // first row
                0x42, 0x12, 0x22, 0x32, 0x43, 0x13, 0x23, 0x33, // second row
            ],
            "the panel gets alpha first and four bytes a place, with no stride in it"
        );
    }

    /// A picture with no alpha channel is opaque, and says so, rather than
    /// arriving invisible.
    #[test]
    fn a_picture_without_an_alpha_channel_is_sent_opaque() {
        let pixels = vec![0x10, 0x20, 0x30];
        let bytes = argb32_in_network_order(1, 1, 3, 3, &pixels).expect("a whole picture");
        assert_eq!(bytes, vec![0xff, 0x10, 0x20, 0x30]);
    }

    /// The refusal, which is the half that keeps a wrong picture off the bus: a
    /// buffer that is shorter than the picture it claims to be is not padded
    /// out with black, it is not sent at all.
    #[test]
    fn a_buffer_that_is_too_short_is_refused_rather_than_filled() {
        let pixels = vec![0u8; 15];
        assert!(argb32_in_network_order(2, 2, 8, 4, &pixels).is_none(), "one byte short of two rows");
        assert!(argb32_in_network_order(0, 2, 8, 4, &pixels).is_none(), "no width at all");
        assert!(argb32_in_network_order(2, 2, 4, 4, &pixels).is_none(), "a stride that cannot hold its own row");
    }

    /// **The shape on the bus is the shape the interface declares.** `a(iiay)`
    /// is what the XML above promises the panel, and gio answers nothing at all
    /// — silently — when the value it is handed is typed differently, and the
    /// tray menu would then be invisible.
    #[test]
    fn the_answer_has_the_type_the_interface_declares() {
        let empty: Vec<(i32, i32, Vec<u8>)> = Vec::new();
        assert_eq!(empty.to_variant().type_().to_string(), "a(iiay)");
        let one: Vec<(i32, i32, Vec<u8>)> = vec![(1, 1, vec![0xff, 0, 0, 0])];
        assert_eq!(one.to_variant().type_().to_string(), "a(iiay)");
    }

    /// A bus of the test's own, because the machine's real tray host already owns
    /// `org.kde.StatusNotifierWatcher` on the session bus and a test may not
    /// take a name from it. `dbus-daemon` prints the address of the bus it
    /// made on its first line of output.
    fn a_bus_of_our_own() -> Option<(Daemon, String)> {
        use std::io::BufRead;
        // **Its error output goes nowhere on purpose.** Inherited, the daemon
        // holds `cargo test`'s own pipe open for as long as it lives, and
        // whoever is reading that pipe waits for a program that has already
        // finished: a test that fails in a hundredth of a second would appear
        // to hang for minutes.
        let mut daemon = std::process::Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--print-address"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let out = daemon.stdout.take()?;
        let mut address = String::new();
        std::io::BufReader::new(out).read_line(&mut address).ok()?;
        let address = address.trim().to_string();
        if address.is_empty() {
            let _ = daemon.kill();
            return None;
        }
        Some((Daemon(daemon), address))
    }

    /// The test's own bus, and **it goes away even when the test panics**: an
    /// assertion that fails must not leave a daemon behind on the machine.
    struct Daemon(std::process::Child);
    impl Drop for Daemon {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    /// Turns the main context until `ready` says so, or gives up. Everything
    /// on a bus is an answer that arrives later; nothing here can be asserted
    /// without letting those answers in.
    fn until(context: &gio::glib::MainContext, seconds: u64, ready: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
        while std::time::Instant::now() < deadline {
            if ready() {
                return true;
            }
            context.iteration(false);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        ready()
    }

    /// **A restarted tray host gets the icon back.** A player that registered
    /// once and never looked again would stay off the panel after the tray
    /// applet restarts, while other programs put their icons back by themselves.
    ///
    /// A whole tray host is stood up here on a bus of the test's own — it owns the
    /// watcher's name and counts who asks to be adopted — then it goes away and
    /// comes back, exactly as a restarted panel does. The item must ask again.
    #[test]
    fn the_icon_comes_back_when_a_tray_host_does() {
        crate::main_thread::on_the_gtk_thread(|| {
            let Some((daemon, address)) = a_bus_of_our_own() else {
                eprintln!("skipping: no dbus-daemon on this machine");
                return;
            };
            // A context of this test's own: `cargo test` runs tests beside one
            // another, and two of them turning the same main context would take
            // each other's answers. Everything that touches the bus happens inside
            // it, because a connection remembers the context it was opened in.
            let context = gio::glib::MainContext::new();
            let what_happened = context.clone().with_thread_default(|| {

            let open = |what: &str| {
                gio::DBusConnection::for_address_sync(
                    &address,
                    gio::DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | gio::DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                    gio::Cancellable::NONE,
                )
                .unwrap_or_else(|e| panic!("could not open the {what} end of our own bus: {e}"))
            };
            let ours = open("player's");
            let hosts = open("host's");

            let asked = Rc::new(Cell::new(0u32));
            let counter = MainThreadOnly::new(asked.clone());
            let watcher_xml = r#"
    <node>
      <interface name="org.kde.StatusNotifierWatcher">
        <method name="RegisterStatusNotifierItem">
          <arg direction="in" type="s" name="service"/>
        </method>
      </interface>
    </node>
    "#;
            let node = gio::DBusNodeInfo::for_xml(watcher_xml).expect("the stand-in host's interface");
            let interface = node.interfaces().first().cloned().expect("one interface");
            hosts
                .register_object(
                    WATCHER_PATH,
                    &interface,
                    move |_c, _s, _p, _i, method, _params, invocation| {
                        if method == "RegisterStatusNotifierItem" {
                            counter.with(|n| n.set(n.get() + 1));
                        }
                        invocation.return_value(None);
                    },
                    |_c, _s, _p, _i, _prop| "".to_variant(),
                    |_c, _s, _p, _i, _prop, _v| false,
                )
                .expect("the stand-in host could not put its object on our bus");

            // --- a host is there, and the item asks it -------------------------
            let mut owner = gio::bus_own_name_on_connection(
                &hosts, WATCHER_NAME, gio::BusNameOwnerFlags::NONE, |_, _| {}, |_, _| {},
            );
            assert!(until(&context, 5, || asked.get() == 0), "nobody has asked yet");

            let available = Rc::new(Cell::new(false));
            let name = "org.kde.StatusNotifierItem-0-1";
            come_back_when_a_host_does(&ours, name, MainThreadOnly::new(available.clone()));
            ask_the_watcher_to_adopt(&ours, name, MainThreadOnly::new(available.clone()), true);
            assert!(until(&context, 5, || asked.get() == 1), "the item did not ask the host that was there");
            // **Two moments, not one.** The host counting the call and the answer
            // reaching the test back are separated by a round trip, and asserting the
            // second at the moment of the first is a test that fails on a busy
            // machine and passes on an idle one.
            assert!(until(&context, 5, || available.get()), "a host took the item, so the tray is available");

            // --- the host goes away, and its going away is not an invitation ---
            gio::bus_unown_name(owner);
            until(&context, 2, || false);       // turn the context, expecting nothing
            assert_eq!(asked.get(), 1, "a host leaving was taken for a host arriving");
            assert!(!available.get(), "the host left, and the tray was still counted as there");

            // --- and a new host arrives, which the item must notice -----------
            owner = gio::bus_own_name_on_connection(
                &hosts, WATCHER_NAME, gio::BusNameOwnerFlags::NONE, |_, _| {}, |_, _| {},
            );
            let came_back = until(&context, 5, || asked.get() == 2) && until(&context, 5, || available.get());
            gio::bus_unown_name(owner);
            came_back
            }).expect("the test's own main context could not be made this thread's");

            drop(daemon);
            assert!(what_happened, "the item did not ask again when a new tray host appeared — the icon would stay gone");
    });
    }

    /// **The whole point, end to end and on nobody's installed files.** An icon
    /// theme is made in a temporary place, the picture is put in it, and what
    /// comes back is what a panel would draw: four sizes, each the right number
    /// of bytes, each still the colour that was drawn.
    ///
    /// It needs GTK up, which needs a display; where there is none it says so
    /// and stops, the same way the tree's own test does.
    #[test]
    fn the_picture_comes_back_from_a_theme_the_panel_never_sees() {
        crate::main_thread::on_the_gtk_thread(|| {
            if !gtk::is_initialized() {
                eprintln!("skipping: no display available");
                return;
            }
            let yard = std::env::temp_dir().join(format!("cratesound_tray_icon_{}", std::process::id()));
            let apps = yard.join("hicolor/256x256/apps");
            std::fs::create_dir_all(&apps).unwrap();
            std::fs::write(
                yard.join("hicolor/index.theme"),
                "[Icon Theme]\nName=hicolor\nDirectories=256x256/apps\n\n[256x256/apps]\nSize=256\nContext=Applications\nType=Fixed\n",
            )
            .unwrap();
            let drawn = gdk_pixbuf::Pixbuf::new(gdk_pixbuf::Colorspace::Rgb, true, 8, 256, 256).unwrap();
            drawn.fill(0x2040_60ff); // r=0x20 g=0x40 b=0x60, opaque
            drawn.savev(apps.join("cratesound.png"), "png", &[]).unwrap();

            // **The search path is replaced, not added to.** Added to, it would let a
            // real `cratesound.png` in the machine's own icon theme, wherever the menu
            // entry has been put in, be found first: the assertion would come back with
            // the crate of records instead of the flat colour written above, which
            // proves the lookup works and nothing at all of this test.
            let theme = gtk::IconTheme::new();
            theme.set_theme_name(Some("hicolor"));
            theme.set_search_path(&[yard.as_path()]);

            let pixmaps = the_picture(&theme);
            assert_eq!(pixmaps.len(), PIXMAP_SIZES.len(), "one pixmap for every size we promise");
            for ((width, height, bytes), &size) in pixmaps.iter().zip(PIXMAP_SIZES) {
                assert_eq!((*width, *height), (size, size), "square in, square out");
                assert_eq!(bytes.len(), (size * size * 4) as usize, "four bytes a place and no stride");
                assert_eq!(&bytes[0..4], &[0xff, 0x20, 0x40, 0x60], "the colour that was drawn, alpha first");
            }

            // And the other side of it: a theme that has never heard this name says
            // nothing rather than handing over the `image-missing` icon.
            let bare = gtk::IconTheme::new();
            bare.set_theme_name(Some("hicolor"));
            bare.set_search_path(&[]);
            assert!(the_picture(&bare).is_empty(), "an icon nobody has is not a picture to send");

            std::fs::remove_dir_all(&yard).ok();
    });
    }
}
