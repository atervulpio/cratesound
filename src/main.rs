mod cover_cache;
mod cue;
mod duration_cache;
mod i18n;
mod library;
mod main_thread;
mod lyrics;
mod metadata;
mod naming;
mod mpris;
mod panic_guard;
mod player;
mod replaygain;
mod serde_path;
mod playlist;
mod state_store;
mod tag_fill;
mod text_encoding;
mod tray;
mod ui;
mod watcher;
mod whole_file;

use gtk4 as gtk;
use gtk4::glib;
use gtk4::prelude::*;

/// Prints startup progress when `CRATESOUND_TRACE` is set in the
/// environment. A native crash (a segfault inside GTK, a graphics
/// driver, or a GStreamer plugin) produces no Rust backtrace and no
/// error message of any kind — it just ends the process. Being able to
/// see which startup stage was last reached is often the only practical
/// way to narrow down where such a crash actually happens on a machine
/// that can't be inspected directly.
pub fn trace(stage: &str) {
    if std::env::var_os("CRATESOUND_TRACE").is_some() {
        eprintln!("cratesound trace: {stage}");
        use std::io::Write;
        let _ = std::io::stderr().flush();
    }
}

fn main() -> glib::ExitCode {
    trace("process started");
    // **The window is drawn by the processor**, unless somebody running
    // it asks otherwise with `GSK_RENDERER`. Measured on a hidden
    // screen: GTK's own choice, Vulkan,
    // held 207 MB and woke the window 108 times a second while paused;
    // the processor 81 MB and 6 times, and less of the processor while
    // playing too. Its weakness, the frame that redraws the whole window,
    // took at most 5.1 ms on a window four times the pixels of a 4K
    // screen, under the 6 ms a 165 Hz monitor gives a frame. Set before GTK
    // starts, while this is the only thread. Set but empty names nothing.
    if std::env::var_os("GSK_RENDERER").is_none_or(|named| named.is_empty()) {
        std::env::set_var("GSK_RENDERER", "cairo");
    }
    let app = gtk::Application::builder().application_id("org.cratesound.Player").build();
    trace("gtk application created");
    app.connect_activate(|app| {
        trace("activate signal received");
        // **A second launch brings the first window back.** GApplication
        // hands a second start to the running process as another
        // `activate`, and building again would make a second window, a
        // second player, a second tray icon and a second autosave writing
        // over the first one's session. The window may be hidden in the tray;
        // `present` shows it either way.
        if let Some(window) = app.windows().into_iter().find(|w| w.is::<gtk::ApplicationWindow>()) {
            window.present();
            return;
        }
        // **The window's own icon**: the crate of records in
        // `design/cratesound.png`, resolved by name out of the icon theme,
        // which `cargo xtask menu` puts it into.
        //
        // **Here and not beside the builder**: `set_default_icon_name` is a
        // GTK call and GTK is not up until the application activates, so
        // called earlier it panics the moment the bundle is run from an
        // empty folder — *GTK has not been initialized*.
        gtk::Window::set_default_icon_name("cratesound");
        ui::build_ui(app);
        trace("build_ui returned");
    });
    trace("entering main loop");
    app.run()
}
