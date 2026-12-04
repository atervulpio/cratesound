mod album_colour;
pub(crate) mod controls;
mod info_dialog;
mod queue_panel;
mod tree_model;

use crate::i18n;
use crate::library::Library;
use crate::player::{Player, QueueItem, RepeatMode};
use crate::playlist;
use crate::watcher::FsWatcher;
use gstreamer as gst;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub struct AppState {
    pub library: Library,
    pub player: Rc<Player>,
    pub watcher: Option<FsWatcher>,
    pub duration_cache: crate::duration_cache::DurationCache,
    pub cover_cache: crate::cover_cache::CoverCache,
    /// Album covers already decoded into GPU textures, by album folder.
    /// `None` means "this album has no cover", which is worth
    /// remembering too.
    ///
    /// `cover_cache` holds the raw bytes a background thread read;
    /// turning those into a texture is a full image decode, and it has
    /// to happen on this thread. The tree asks for a row's contents
    /// every time that row scrolls into view, so without this a sleeve
    /// scan — routinely a 3000-pixel JPEG — would be decoded again on
    /// every pass of the list, for a picture drawn 64 pixels wide.
    ///
    /// Pruned alongside `cover_cache` in `forget_tracks`, so an album
    /// that leaves the library does not leave its artwork resident.
    pub cover_textures: std::collections::HashMap<PathBuf, Option<gdk::Texture>>,
    /// Set once the user checks "Don't ask again" on the "Remove from
    /// Library" confirmation — persisted across sessions (see
    /// `state_store::PersistedState`).
    pub skip_delete_confirmation: bool,
    /// The current library-tree search text, already lowercased, or
    /// empty for no filter. UI-only, not persisted — matches an artist
    /// by name, or by having any album/track that matches; once an
    /// artist is shown as a match, its full discography still shows
    /// underneath it unfiltered, since search is meant to find the
    /// right artist quickly, not prune every level of the tree beneath
    /// it.
    pub search_query: String,
    /// The UI display language — takes effect on next launch (see
    /// `i18n.rs`), persisted across sessions.
    pub language: crate::i18n::Language,
    /// Whether the Queue panel is currently shown. Kept here rather
    /// than read back off the toggle button so `save_session`, a free
    /// function with no widget access, can persist it.
    pub queue_visible: bool,
    /// Whether closing the window hides to the system tray instead of
    /// quitting.
    pub close_to_tray: bool,
    pub replaygain: bool,
    pub sort_albums_by_year: bool,
    pub tidy_display_names: bool,
}

impl AppState {
    /// Drops a folder from the library **and** what the caches were
    /// holding for everything under it.
    ///
    /// `Library::remove_root` only knows about the library, while the
    /// duration and cover caches live out here beside it. A folder
    /// removed through the library alone would leave its tracks'
    /// durations and its albums' decoded artwork resident for the rest of
    /// the session — and if the folder was added back, that stale artwork
    /// is what the tree would show.
    pub fn forget_root(&mut self, root: &std::path::Path) {
        let gone: std::collections::HashSet<crate::library::TrackKey> = self.library.artists.iter().flat_map(|artist| artist.albums.iter()).flat_map(|album| album.tracks.iter()).filter(|track| track.path.starts_with(root)).map(|track| track.key()).collect();
        self.library.remove_root(root);
        self.duration_cache.forget(&gone);
        self.keep_only_covers_still_in_the_library();
    }

    /// Removes `keys` from the library view **and** drops what the
    /// caches were holding for them.
    ///
    /// One entry point on purpose. `Library::exclude_keys` only hides
    /// tracks from the view — by design, it never touches disk — but the
    /// duration and cover caches knew nothing about a removal, so a
    /// deleted track kept its cached duration and its album its cached
    /// cover for the rest of the session.
    pub fn forget_tracks(&mut self, keys: Vec<crate::library::TrackKey>) {
        if keys.is_empty() {
            return;
        }
        let gone: std::collections::HashSet<crate::library::TrackKey> = keys.into_iter().collect();
        self.duration_cache.forget(&gone);
        self.library.exclude_keys(gone.iter().cloned());
        self.keep_only_covers_still_in_the_library();
    }

    /// Covers are keyed by album, and an album is only really gone once
    /// its last track is. So rather than guess which albums a removal
    /// emptied, the library — after the rescan the removal did — is asked
    /// which albums it still has, and exactly those keep their artwork.
    fn keep_only_covers_still_in_the_library(&mut self) {
        let still_here: std::collections::HashSet<PathBuf> = self.library.artists.iter().flat_map(|artist| artist.albums.iter().map(|album| album.path.clone())).collect();
        self.cover_cache.retain_albums(&still_here);
        self.cover_textures.retain(|album_path, _| still_here.contains(album_path));
    }
}

/// Slot holding the callback that toggles the library pane between its
/// empty-state placeholder and the tree, installed by the stack once it
/// exists. `None` until then.
type EmptyStateSwitch = Rc<RefCell<Option<Box<dyn Fn(bool)>>>>;

pub fn build_ui(app: &gtk::Application) {
    crate::trace("build_ui: start");
    // Only ever a dark theme — no light-mode toggle at all. And no
    // animation: a fade or a slide is frames drawn for nothing the
    // listener needs, and the least the player can cost is what it is
    // held to. Both settings are this program's own, not the desktop's.
    //
    // Dark is asked for the way the GTK in use reads it: GTK 4.20 and
    // after have `gtk-interface-color-scheme`, and say on every start
    // that the older `gtk-application-prefer-dark-theme` is replaced; a
    // GTK before 4.20 has only the older one.
    if let Some(settings) = gtk::Settings::default() {
        let dark = settings.find_property("gtk-interface-color-scheme").and_then(|spec| glib::EnumClass::with_type(spec.value_type())).and_then(|scheme| scheme.to_value_by_nick("dark"));
        match dark {
            Some(dark) => settings.set_property_from_value("gtk-interface-color-scheme", &dark),
            None => settings.set_gtk_application_prefer_dark_theme(true),
        }
        settings.set_gtk_enable_animations(false);
    }
    crate::trace("build_ui: theme set, loading CSS");

    if let Some(display) = gdk::Display::default() {
        let provider = gtk::CssProvider::new();
        provider.load_from_data(
            // Flat, and one palette: white at low opacity over the dark
            // background, and how much white is the emphasis (0.045 for a
            // hovered row, 0.09 for a selected one). No shadow, no gradient,
            // no transition: each is drawing work for no information.
            //
            // The one colour is the album's, in a sheet of its own
            // (`controls.rs`, `show_album_colour`), on the five things
            // that belong to what is playing. A fixed accent here,
            // belonging to nothing, would read as a mistake.
            ".drop-target-active { background-color: rgba(255, 255, 255, 0.08); outline: 1px solid rgba(255, 255, 255, 0.45); } \
             .tag-banner { background-color: rgba(255, 255, 255, 0.06); border-radius: 0; padding: 12px; border-bottom: 1px solid rgba(255, 255, 255, 0.18); } \
             .tree-thumbnail { border-radius: 4px; } \
             .now-playing-cover { border-radius: 6px; } \
             .panel-card { background-color: rgba(255, 255, 255, 0.03); border-radius: 10px; padding: 6px; } \
             .controls-card { border-radius: 10px; padding: 12px; } \
             listview { background: transparent; } \
             listview row { border-radius: 6px; } \
             listview row:hover { background-color: rgba(255, 255, 255, 0.045); } \
             listview row:selected { background-color: rgba(255, 255, 255, 0.09); } \
             .now-title { font-size: 1.3em; font-weight: bold; } \
             .queue-album { margin-top: 6px; } \
             .transport-button { background: none; border: none; box-shadow: none; border-radius: 999px; min-width: 34px; min-height: 34px; padding: 0; } \
             .transport-button:hover { background-color: rgba(255, 255, 255, 0.08); } \
             .transport-button:checked { background-color: rgba(255, 255, 255, 0.10); } \
             .transport-button:disabled { opacity: 0.35; } \
             .play-button { background-image: none; border: none; box-shadow: none; border-radius: 999px; min-width: 46px; min-height: 46px; padding: 0; color: #161616; } \
             button.suggested-action { background-image: none; background-color: rgba(255, 255, 255, 0.10); border: none; } \
             button.suggested-action:hover { background-color: rgba(255, 255, 255, 0.16); } \
             scale { outline: none; } \
             scale:focus, scale:focus-visible, scale trough:focus { outline: none; box-shadow: none; } \
             scale trough { background-color: rgba(255, 255, 255, 0.12); background-image: none; border: none; border-radius: 999px; min-height: 4px; padding: 0; outline: none; box-shadow: none; } \
             scale trough highlight { background-color: rgba(255, 255, 255, 0.62); background-image: none; border: none; border-radius: 999px; min-height: 0; margin: 0; } \
             scale slider { background-image: none; background-color: #e8e8e8; border: none; border-radius: 50%; min-width: 12px; min-height: 12px; margin: -6px; padding: 0; outline: none; box-shadow: none; } \
             headerbar { min-height: 46px; } \
             .header-subtitle { font-size: 0.85em; } \
             entry:focus-within { box-shadow: 0 0 0 2px rgba(255, 255, 255, 0.28); } \
             scrollbar slider { background-color: rgba(255, 255, 255, 0.18); } \
             scrollbar slider:hover { background-color: rgba(255, 255, 255, 0.32); } \
             .now-playing-row { font-weight: bold; } \
             .artist-name { font-size: 1.08em; font-weight: bold; } \
             .row-detail { font-size: 0.85em; } \
             headerbar button, headerbar menubutton > button { background: none; box-shadow: none; border: none; } \
             headerbar button:hover, headerbar menubutton > button:hover { background-color: rgba(255, 255, 255, 0.08); } \
             headerbar button:checked, headerbar menubutton > button:checked { background-color: rgba(255, 255, 255, 0.12); } \
             .empty-state-button { background-image: none; background-color: rgba(255, 255, 255, 0.10); border: none; border-radius: 8px; padding: 8px 20px; font-weight: bold; } \
             .empty-state-button:hover { background-color: rgba(255, 255, 255, 0.16); } \
             .empty-state-title { font-size: 1.25em; font-weight: bold; opacity: 0.75; } \
             .empty-state-body { opacity: 0.5; }",
        );
        gtk::style_context_add_provider_for_display(&display, &provider, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
    }
    crate::trace("build_ui: CSS applied, initializing audio backend");

    // A missing or broken GStreamer installation is a user-facing
    // failure with an obvious way to present it, not an internal
    // invariant violation — so it gets a dialog and a clean exit rather
    // than a panic that leaves nothing on screen and a backtrace only
    // visible to someone who started the application from a terminal.
    let player = match Player::new() {
        Ok(player) => Rc::new(player),
        Err(e) => {
            let dialog = gtk::AlertDialog::builder()
                .modal(true)
                .message(crate::i18n::tr(crate::state_store::load().map(|s| s.language).unwrap_or_default(), "error.audio_backend"))
                .detail(format!("{e}"))
                .build();
            dialog.show(None::<&gtk::Window>);
            // The dialog is shown without a parent window because none
            // has been built yet. `AlertDialog::show` does not block,
            // so quitting immediately would close it again; instead the
            // application quits once the dialog is dismissed.
            let app = app.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(150), move || {
                if gtk::Window::list_toplevels().is_empty() {
                    app.quit();
                    return glib::ControlFlow::Break;
                }
                glib::ControlFlow::Continue
            });
            return;
        }
    };
    player.install_bus_watch();
    crate::trace("build_ui: audio backend ready, loading saved session");

    let restored = crate::state_store::load();
    let state = Rc::new(RefCell::new(AppState {
        library: Library::new(),
        player: player.clone(),
        watcher: None,
        duration_cache: crate::duration_cache::DurationCache::new(),
        cover_cache: crate::cover_cache::CoverCache::new(),
        cover_textures: std::collections::HashMap::new(),
        skip_delete_confirmation: restored.as_ref().map(|r| r.skip_delete_confirmation).unwrap_or(false),
        search_query: String::new(),
        language: restored.as_ref().map(|r| r.language).unwrap_or_default(),
        queue_visible: restored.as_ref().map(|r| r.queue_visible).unwrap_or(false),
        close_to_tray: restored.as_ref().map(|r| r.close_to_tray).unwrap_or(false),
        replaygain: restored.as_ref().map(|r| r.replaygain).unwrap_or(true),
        sort_albums_by_year: restored.as_ref().map(|r| r.sort_albums_by_year).unwrap_or(false),
        tidy_display_names: restored.as_ref().map(|r| r.tidy_display_names).unwrap_or(false),
    }));
    // The player starts with ReplayGain on; the saved choice is the one
    // the menu shows, so it is the one the player is given. Without this
    // a saved "off" would be shown unticked and played normalised.
    {
        let st = state.borrow();
        st.player.set_replaygain(st.replaygain);
    }

    if let Some(r) = &restored {
        // Exclusions must be in place before the initial scan below,
        // since `rescan` filters using whatever's already in
        // `library.excluded` at the time it runs — setting this after
        // the scan would show previously removed tracks for one frame,
        // or forever if nothing else ever triggers a second rescan.
        {
            let mut st = state.borrow_mut();
            st.library.excluded = r.excluded.iter().cloned().collect();
            st.library.sort_albums_by_year = r.sort_albums_by_year;
        }
        crate::trace("build_ui: scanning restored library folders");
        restore_roots(&state, r.roots.clone());
        crate::trace("build_ui: library scan finished");
    }

    // MPRIS: lock-screen, media-key, and system media-indicator
    // integration. Never fatal if it can't acquire the D-Bus name (see
    // `mpris.rs`).
    crate::trace("build_ui: installing MPRIS service");
    crate::mpris::install(state.clone());
    crate::trace("build_ui: MPRIS installed, building window");

    // Read once: the display language only ever changes on next launch,
    // so there's no need to re-read it after startup.
    let lang = state.borrow().language;

    let window = gtk::ApplicationWindow::builder().application(app).title("CrateSound").default_width(980).default_height(640).build();

    let header = gtk::HeaderBar::new();
    let subtitle = gtk::Label::new(Some(i18n::tr(lang, "subtitle.empty")));
    subtitle.add_css_class("dim-label");
    subtitle.add_css_class("header-subtitle");
    let title_box = gtk::Box::new(gtk::Orientation::Vertical, 1);
    // Centred as a block within the header bar rather than filling it,
    // so the two lines sit evenly between the bar's top and bottom
    // edges instead of the title pressing against the window's top
    // border and the subtitle hanging below the icon row.
    title_box.set_valign(gtk::Align::Center);
    let title_label = gtk::Label::new(Some("CrateSound"));
    title_label.add_css_class("title");
    title_box.append(&title_label);
    title_box.append(&subtitle);
    header.set_title_widget(Some(&title_box));

    let add_folder_btn = gtk::Button::from_icon_name("folder-new-symbolic");
    add_folder_btn.set_tooltip_text(Some(i18n::tr(lang, "tooltip.add_folder")));
    header.pack_start(&add_folder_btn);

    let search_toggle_btn = gtk::ToggleButton::new();
    search_toggle_btn.set_icon_name("system-search-symbolic");
    search_toggle_btn.set_tooltip_text(Some(i18n::tr(lang, "tooltip.search")));
    header.pack_start(&search_toggle_btn);

    let queue_toggle_btn = gtk::ToggleButton::new();
    queue_toggle_btn.set_icon_name("view-list-symbolic");
    queue_toggle_btn.set_tooltip_text(Some(i18n::tr(lang, "tooltip.queue_toggle")));
    queue_toggle_btn.set_active(state.borrow().queue_visible);
    header.pack_end(&queue_toggle_btn);

    // The menu. The header keeps only the icons everybody reads at a
    // glance (add a folder, search, the queue, this menu); the actions
    // whose icon named nothing to the eye are here, in words. Shuffle
    // Play of the whole library above all: it replaces the Queue, and as
    // a header icon it would be the same picture as the shuffle mode
    // below, which only changes the order.
    let settings_menu_model = gio::Menu::new();
    let queue_section = gio::Menu::new();
    queue_section.append(Some(i18n::tr(lang, "menu.open_playlist")), Some("app-settings.open-playlist"));
    queue_section.append(Some(i18n::tr(lang, "menu.save_queue")), Some("app-settings.save-queue"));
    queue_section.append(Some(i18n::tr(lang, "menu.shuffle_library")), Some("app-settings.shuffle-library"));
    settings_menu_model.append_section(None, &queue_section);
    let library_section = gio::Menu::new();
    library_section.append(Some(i18n::tr(lang, "menu.check_tags")), Some("app-settings.check-tags"));
    library_section.append(Some(i18n::tr(lang, "menu.folders")), Some("app-settings.folders"));
    settings_menu_model.append_section(None, &library_section);
    let behavior_section = gio::Menu::new();
    behavior_section.append(Some(i18n::tr(lang, "menu.replaygain")), Some("app-settings.replaygain"));
    behavior_section.append(Some(i18n::tr(lang, "menu.sort_by_year")), Some("app-settings.sort-by-year"));
    behavior_section.append(Some(i18n::tr(lang, "menu.clean_names")), Some("app-settings.tidy-names"));
    behavior_section.append(Some(i18n::tr(lang, "menu.close_to_tray")), Some("app-settings.close-to-tray"));
    settings_menu_model.append_section(None, &behavior_section);
    let info_section = gio::Menu::new();
    info_section.append(Some(i18n::tr(lang, "menu.shortcuts")), Some("app-settings.shortcuts"));
    info_section.append(Some(i18n::tr(lang, "menu.about")), Some("app-settings.about"));
    settings_menu_model.append_section(None, &info_section);

    let language_menu = gio::Menu::new();
    for l in i18n::Language::all() {
        let item = gio::MenuItem::new(Some(l.native_name()), None);
        item.set_action_and_target_value(Some("app-settings.set-language"), Some(&l.id().to_variant()));
        language_menu.append_item(&item);
    }
    let language_section = gio::Menu::new();
    let language_submenu_item = gio::MenuItem::new_submenu(Some(i18n::tr(lang, "menu.language")), &language_menu);
    language_section.append_item(&language_submenu_item);
    settings_menu_model.append_section(None, &language_section);

    let settings_btn = gtk::MenuButton::new();
    settings_btn.set_icon_name("open-menu-symbolic");
    settings_btn.set_tooltip_text(Some(i18n::tr(lang, "tooltip.settings")));
    settings_btn.set_menu_model(Some(&settings_menu_model));
    let settings_actions = gio::SimpleActionGroup::new();
    settings_btn.insert_action_group("app-settings", Some(&settings_actions));
    header.pack_end(&settings_btn);

    window.set_titlebar(Some(&header));

    let root_box = gtk::Box::new(gtk::Orientation::Vertical, 0);

    let (tree_view, selection_model, refresh_tree_inner, rebind_visible) = tree_model::build_tree_view(state.clone());
    // Filled in once the library stack below exists — `refresh_tree` is
    // defined before it (the tree view and its refresh closure are built
    // first, and the stack wraps that view), so the switching is routed
    // through a slot the stack installs into rather than reordering the
    // whole setup around one visual concern.
    let empty_state_switch: EmptyStateSwitch = Rc::new(RefCell::new(None));

    let refresh_tree: Rc<dyn Fn()> = {
        let state = state.clone();
        let subtitle = subtitle.clone();
        let empty_state_switch = empty_state_switch.clone();
        Rc::new(move || {
            refresh_tree_inner();
            let st = state.borrow();
            let artists = st.library.artists.len();
            let tracks = st.library.total_tracks();
            subtitle.set_text(&i18n::library_subtitle(lang, artists, tracks));
            // The empty state is for a genuinely empty library, not for
            // a search that happens to match nothing — hiding the
            // search bar's own results behind a "no music yet, add a
            // folder" screen would be actively misleading.
            let is_empty = st.library.roots.is_empty() || (tracks == 0 && st.search_query.is_empty());
            if let Some(switch) = empty_state_switch.borrow().as_ref() {
                switch(is_empty);
            }
        })
    };
    // A dismissible banner offering to complete missing tags/covers after
    // a scan finds any — hidden until `offer_tag_fill_scan` shows it.
    let tag_banner = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    tag_banner.add_css_class("tag-banner");
    tag_banner.set_visible(false);
    // A fixed height regardless of which of the 6 languages is active —
    // without this, the banner's size visibly changed depending on how
    // long that language's translation happened to wrap to. Capped at 2
    // lines per label with ellipsizing as a safety net, so a language
    // whose text doesn't fit even this generous a box trails off with
    // "…" instead of overflowing it.
    tag_banner.set_size_request(-1, 72);
    let tag_banner_text_col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    tag_banner_text_col.set_hexpand(true);
    tag_banner_text_col.set_valign(gtk::Align::Center);
    let tag_banner_label = gtk::Label::new(None);
    tag_banner_label.set_hexpand(true);
    tag_banner_label.set_xalign(0.0);
    tag_banner_label.set_wrap(true);
    tag_banner_label.set_lines(2);
    tag_banner_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    // Always visible alongside the question itself, not tucked behind an
    // extra click — writing into the user's actual audio files should
    // never be a surprise, even though clicking "Complete Tags Automatically" is
    // already an explicit action, and the confirmation dialog below is
    // a second, dedicated gate before anything is actually written.
    let tag_banner_warning = gtk::Label::new(Some(i18n::tr(lang, "tagscan.write_warning")));
    tag_banner_warning.set_hexpand(true);
    tag_banner_warning.set_xalign(0.0);
    tag_banner_warning.set_wrap(true);
    tag_banner_warning.set_lines(2);
    tag_banner_warning.set_ellipsize(gtk4::pango::EllipsizeMode::End);
    tag_banner_warning.add_css_class("dim-label");
    tag_banner_warning.add_css_class("caption");
    tag_banner_warning.set_visible(false);
    tag_banner_text_col.append(&tag_banner_label);
    tag_banner_text_col.append(&tag_banner_warning);
    let tag_banner_fill_btn = gtk::Button::with_label(i18n::tr(lang, "tagscan.fill_button"));
    let tag_banner_dismiss_btn = gtk::Button::from_icon_name("window-close-symbolic");
    tag_banner_dismiss_btn.add_css_class("flat");
    tag_banner_dismiss_btn.set_tooltip_text(Some(i18n::tr(lang, "tagscan.dismiss_tooltip")));
    tag_banner.append(&tag_banner_text_col);
    tag_banner.append(&tag_banner_fill_btn);
    tag_banner.append(&tag_banner_dismiss_btn);
    root_box.append(&tag_banner);
    let pending_tag_candidates: Rc<RefCell<Vec<TagFillCandidate>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let tag_banner = tag_banner.clone();
        tag_banner_dismiss_btn.connect_clicked(move |_| tag_banner.set_visible(false));
    }
    {
        let tag_banner_label = tag_banner_label.clone();
        let pending = pending_tag_candidates.clone();
        let window = window.clone();
        // Reads whatever the most recent scan populated `pending` with —
        // connected once here, not inside `offer_tag_fill_scan`, so
        // scanning a second folder in the same session doesn't stack up
        // duplicate handlers that would re-apply a stale candidate list.
        tag_banner_fill_btn.connect_clicked(move |btn| {
            // Peeks without draining yet — if the confirmation dialog
            // below gets cancelled, the pending list must still be there
            // for a later click.
            let candidates: Vec<TagFillCandidate> = pending.borrow().clone();
            if candidates.is_empty() || TAG_FILL_RUNNING.with(|running| running.get()) {
                return;
            }
            let n = candidates.len();
            let tag_banner_label = tag_banner_label.clone();
            let btn = btn.clone();
            let pending = pending.clone();
            confirm_write_dialog(Some(&window), lang, &i18n::write_confirm_question(lang, n), move || {
                pending.borrow_mut().clear();
                btn.set_sensitive(false);
                apply_tag_fill(lang, candidates.clone(), tag_banner_label.clone(), btn.clone());
            });
        });
    }

    // The settings-menu action re-runs the same missing-tags/covers scan
    // the banner triggers automatically after adding a folder, so it can
    // be run again any time without removing and re-adding every folder.
    {
        let state = state.clone();
        let pending_tag_candidates = pending_tag_candidates.clone();
        let tag_banner = tag_banner.clone();
        let tag_banner_label = tag_banner_label.clone();
        let tag_banner_fill_btn = tag_banner_fill_btn.clone();
        let tag_banner_warning = tag_banner_warning.clone();
        let check_tags_action = gio::SimpleAction::new("check-tags", None);
        check_tags_action.connect_activate(move |_, _| {
            offer_tag_fill_scan(&state, &pending_tag_candidates, &tag_banner, &tag_banner_label, &tag_banner_warning, &tag_banner_fill_btn, true);
        });
        settings_actions.add_action(&check_tags_action);
    }

    {
        let state = state.clone();
        let window = window.clone();
        let refresh_tree = refresh_tree.clone();
        let folders_action = gio::SimpleAction::new("folders", None);
        folders_action.connect_activate(move |_, _| {
            show_library_folders(&window, state.clone(), refresh_tree.clone());
        });
        settings_actions.add_action(&folders_action);
    }

    // "About" and "Keyboard Shortcuts" — always in English regardless of
    // the display language, matching the project's own documentation.
    {
        let window = window.clone();
        let about_action = gio::SimpleAction::new("about", None);
        about_action.connect_activate(move |_, _| {
            let about = gtk::AboutDialog::builder()
                .transient_for(&window)
                .modal(true)
                .program_name("CrateSound")
                .version(env!("CARGO_PKG_VERSION"))
                .comments("A native Linux music player built around one idea: the filesystem is the database. Your library is exactly your Artist/Album/Track folder structure.")
                .license_type(gtk::License::MitX11)
                .build();
            about.present();
        });
        settings_actions.add_action(&about_action);
    }
    {
        let window = window.clone();
        let shortcuts_action = gio::SimpleAction::new("shortcuts", None);
        shortcuts_action.connect_activate(move |_, _| {
            show_shortcuts_window(&window);
        });
        settings_actions.add_action(&shortcuts_action);
    }

    // The language picker: persisted immediately, but only takes effect
    // on next launch. Confirms with a short note shown in the newly
    // picked language, doubling as a legibility preview.
    {
        let state = state.clone();
        let window = window.clone();
        let set_language_action = gio::SimpleAction::new_stateful("set-language", Some(glib::VariantTy::STRING), &lang.id().to_variant());
        set_language_action.connect_activate(move |action, param| {
            let Some(id) = param.and_then(|v| v.get::<String>()) else { return };
            let Some(new_lang) = i18n::Language::from_id(&id) else { return };
            state.borrow_mut().language = new_lang;
            action.set_state(&id.to_variant());
            let note = gtk::AlertDialog::builder().message(i18n::tr(new_lang, "menu.language_note")).build();
            note.show(Some(&window));
        });
        settings_actions.add_action(&set_language_action);
    }

    // Checks for missing tags/covers on every launch too, not just right
    // after adding a folder — silent if everything's already tagged, so
    // this never nags, it just quietly catches anything that was missed.
    if restored.is_some() {
        offer_tag_fill_scan(&state, &pending_tag_candidates, &tag_banner, &tag_banner_label, &tag_banner_warning, &tag_banner_fill_btn, false);
    }

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_vexpand(true);
    scroller.set_hexpand(true);
    scroller.set_child(Some(&tree_view));

    // Search: a GtkSearchBar sitting right above the tree, toggled by
    // the header button or Ctrl+F. Filters by artist name, or by any
    // album/track under an artist matching — see
    // `tree_model`'s own matching functions.
    let search_entry = gtk::SearchEntry::new();
    search_entry.set_placeholder_text(Some(i18n::tr(lang, "search.placeholder")));
    let search_bar = gtk::SearchBar::builder().child(&search_entry).build();
    search_bar.connect_entry(&search_entry);
    // The library area switches between the tree itself and a purpose-
    // built empty state — an empty tree view with nothing but a bare
    // "Library is empty" subtitle in the header gives no indication of
    // what to actually do next.
    let empty_state = gtk::Box::new(gtk::Orientation::Vertical, 12);
    empty_state.set_valign(gtk::Align::Center);
    empty_state.set_halign(gtk::Align::Center);
    empty_state.set_margin_start(32);
    empty_state.set_margin_end(32);
    let empty_icon = gtk::Image::from_icon_name("folder-music-symbolic");
    empty_icon.set_pixel_size(72);
    empty_icon.set_opacity(0.35);
    let empty_title = gtk::Label::new(Some(i18n::tr(lang, "empty.title")));
    empty_title.add_css_class("empty-state-title");
    let empty_body = gtk::Label::new(Some(i18n::tr(lang, "empty.body")));
    empty_body.add_css_class("empty-state-body");
    empty_body.set_wrap(true);
    empty_body.set_justify(gtk::Justification::Center);
    empty_body.set_max_width_chars(46);
    let empty_btn = gtk::Button::with_label(i18n::tr(lang, "empty.button"));
    empty_btn.add_css_class("empty-state-button");
    empty_btn.set_halign(gtk::Align::Center);
    empty_btn.set_margin_top(4);
    empty_state.append(&empty_icon);
    empty_state.append(&empty_title);
    empty_state.append(&empty_body);
    empty_state.append(&empty_btn);

    let library_stack = gtk::Stack::new();
    // Sized by the page shown, not by both. The empty state's text wraps,
    // and a wrapping text asks for more width the less height it has:
    // measured hidden behind the tree, it asks for 1 396 px at a height
    // of 120, and with the transport bar as tall as it is, GTK would find
    // the window wanting more width at its least than at its best, and
    // say so on every redraw.
    library_stack.set_hhomogeneous(false);
    library_stack.set_vhomogeneous(false);
    library_stack.set_vexpand(true);
    library_stack.add_named(&scroller, Some("tree"));
    library_stack.add_named(&empty_state, Some("empty"));

    let tree_column = gtk::Box::new(gtk::Orientation::Vertical, 0);
    tree_column.add_css_class("panel-card");
    tree_column.set_margin_top(8);
    tree_column.set_margin_bottom(8);
    tree_column.set_margin_start(8);
    // With the queue open, this is the 4px half of the gap between the
    // two panels (the queue supplies the other half). With it closed,
    // the library is the rightmost panel and needs the full 8px, so its
    // right edge lines up with the transport bar's below.
    tree_column.set_margin_end(if state.borrow().queue_visible { 4 } else { 8 });
    tree_column.append(&search_bar);
    tree_column.append(&library_stack);

    // Installs the switch `refresh_tree` calls, then asks it once: the
    // folders of a saved session were scanned before either existed, so
    // this is what puts the subtitle's counts and the right page up at
    // the start. One rule for "empty", in `refresh_tree`, and not a
    // second copy of it here.
    {
        let library_stack = library_stack.clone();
        *empty_state_switch.borrow_mut() = Some(Box::new(move |is_empty: bool| {
            library_stack.set_visible_child_name(if is_empty { "empty" } else { "tree" });
        }));
    }
    refresh_tree();
    {
        // Routes straight through the header's own "Add folder" button
        // rather than duplicating its file-dialog handler, so the two
        // entry points can't drift apart.
        let add_folder_btn = add_folder_btn.clone();
        empty_btn.connect_clicked(move |_| add_folder_btn.emit_clicked());
    }

    search_toggle_btn.bind_property("active", &search_bar, "search-mode-enabled").bidirectional().sync_create().build();
    {
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        search_entry.connect_search_changed(move |entry| {
            state.borrow_mut().search_query = entry.text().to_lowercase();
            refresh_tree();
        });
    }
    {
        // Clearing the search (closing the bar) also clears the filter
        // itself — otherwise reopening the bar later would look like
        // the tree lost artists until noticing old text is still there.
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        let search_entry = search_entry.clone();
        search_bar.connect_search_mode_enabled_notify(move |bar| {
            if !bar.is_search_mode() {
                search_entry.set_text("");
                state.borrow_mut().search_query.clear();
                refresh_tree();
            }
        });
    }

    let queue_panel = queue_panel::build(state.clone());

    let paned = gtk::Paned::new(gtk::Orientation::Horizontal);
    paned.set_vexpand(true);
    paned.set_start_child(Some(&tree_column));
    // Attached only if the queue was visible when the session was saved
    // — the toggle handler below keeps this in sync from then on.
    if state.borrow().queue_visible {
        paned.set_end_child(Some(&queue_panel.widget));
    }
    paned.set_resize_start_child(true);
    paned.set_resize_end_child(false);
    paned.set_shrink_end_child(false);
    paned.set_position(700);
    root_box.append(&paned);

    {
        let paned = paned.clone();
        let queue_widget = queue_panel.widget.clone();
        let tree_column = tree_column.clone();
        let state = state.clone();
        queue_toggle_btn.connect_toggled(move |btn| {
            // Fully detaching the end child, rather than just hiding it,
            // removes the split entirely so the tree gets the full width
            // back instead of leaving an empty pane.
            let visible = btn.is_active();
            paned.set_end_child(if visible { Some(&queue_widget) } else { None::<&gtk::Box> });
            // See the margin note where `tree_column` is built: the
            // library's right margin depends on whether it's the
            // rightmost panel.
            tree_column.set_margin_end(if visible { 4 } else { 8 });
            state.borrow_mut().queue_visible = visible;
        });
    }

    // External drag and drop, attached to the whole window so it works
    // no matter which part of the layout the drop lands on: dropping
    // folders from a file manager adds them as library roots, the same
    // as "Add folder"; dropping audio files enqueues them; dropping an
    // `.m3u`/`.m3u8` loads it as a playlist; a mixed drop is handled
    // item by item.
    {
        let drop_target = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        let tag_banner = tag_banner.clone();
        let tag_banner_label = tag_banner_label.clone();
        let tag_banner_fill_btn = tag_banner_fill_btn.clone();
        let tag_banner_warning = tag_banner_warning.clone();
        let pending_tag_candidates = pending_tag_candidates.clone();
        let window_for_drop = window.clone();
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Ok(file_list) = value.get::<gdk::FileList>() else { return false };
            let paths: Vec<PathBuf> = file_list.files().iter().filter_map(|f| f.path()).collect();
            // Folders first: a folder dropped together with files from it
            // is in the library by the time the files are looked up.
            let mut any_root_added = false;
            for path in paths.iter().filter(|p| p.is_dir()) {
                add_root_and_rescan(&state, path.clone());
                any_root_added = true;
            }
            let mut new_items: Vec<QueueItem> = Vec::new();
            let mut plain_files: Vec<playlist::Entry> = Vec::new();
            for path in paths.into_iter().filter(|p| !p.is_dir()) {
                if matches!(path.extension().and_then(|e| e.to_str()), Some(ext) if ext.eq_ignore_ascii_case("m3u") || ext.eq_ignore_ascii_case("m3u8")) {
                    match playlist::load(&path) {
                        Ok(listed) => plain_files.extend(listed),
                        Err(e) => say(&window_for_drop, &i18n::tr(lang, "playlist.open_failed").replace("{error}", &e.to_string())),
                    }
                } else if matches!(path.extension().and_then(|e| e.to_str()), Some(ext) if ext.eq_ignore_ascii_case("cue")) {
                    // Dropping a .cue directly, without its folder being
                    // in the library at all, still expands it into
                    // individual tracks — the whole point of a cue sheet
                    // is defining track boundaries, so the tracks should
                    // show up whether or not the surrounding folder was
                    // ever scanned.
                    if let Some(sheet) = crate::cue::parse(&path) {
                        let st = state.borrow();
                        new_items.extend(queue_items_from_cue_sheet(&st.library.by_file(), &sheet));
                    }
                } else if crate::library::is_audio_file(&path) {
                    plain_files.push(playlist::Entry::file(path));
                }
            }
            {
                let st = state.borrow();
                let by_file = st.library.by_file();
                new_items.extend(plain_files.iter().map(|e| controls::queue_item_for_file(&by_file, &e.path, entry_trim(e), None)));
            }
            if any_root_added {
                refresh_tree();
                offer_tag_fill_scan(&state, &pending_tag_candidates, &tag_banner, &tag_banner_label, &tag_banner_warning, &tag_banner_fill_btn, false);
            }
            if !new_items.is_empty() {
                let st = state.borrow();
                for item in new_items {
                    st.player.enqueue(item);
                }
            }
            true
        });
        let root_box_for_hover = root_box.clone();
        drop_target.connect_enter(move |_, _, _| {
            root_box_for_hover.add_css_class("drop-target-active");
            gdk::DragAction::COPY
        });
        let root_box_for_leave = root_box.clone();
        drop_target.connect_leave(move |_| {
            root_box_for_leave.remove_css_class("drop-target-active");
        });
        window.add_controller(drop_target);
    }

    let controls_bar = controls::build_controls(state.clone(), restored.as_ref());
    root_box.append(&controls_bar.widget);

    window.set_child(Some(&root_box));

    // Puts the session back, paused at the saved position, once the
    // player and controls both exist: the track from the tree with its
    // album around it, or the Queue's entry that played, or the Queue
    // alone when nothing in it was playing. A file that is not there
    // stays where it is, still shown: Play tries it, and goes on past it
    // if it fails then.
    if let Some(r) = &restored {
        let st = state.borrow();
        let by_file = st.library.by_file();
        let items: Vec<QueueItem> = r.queue.iter().map(|q| controls::queue_item_for_file(&by_file, &q.path, saved_trim(q), Some(&q.display))).collect();
        let position = secs_to_clock(r.position_secs.max(0.0));
        let current = r.current_index.filter(|&i| i < items.len()).filter(|_| r.playing_from_the_tree.is_none());
        let _ = st.player.restore_queue(items, current, r.play_order.clone(), position);
        if let Some(q) = &r.playing_from_the_tree {
            let (album, at) = controls::album_scope_for_file(&st.library, &by_file, &q.path, saved_trim(q), &q.display);
            let _ = st.player.restore_scoped(album, at, position);
        }
    }

    // Activation (double-click or Enter) on a row plays it with
    // Next/Previous free to browse the rest of its album — the tree
    // itself is the playlist, the Queue is left untouched.
    {
        let state = state.clone();
        let selection_model = selection_model.clone();
        tree_view.connect_activate(move |_list_view, position| {
            play_from_tree_position(&state, &selection_model, position);
        });
    }

    // "Add folder": a recursive scan, becoming a watched root, followed
    // by a background check for missing tags — never an automatic
    // write, just detecting whether the banner above is worth showing.
    {
        let state = state.clone();
        let window = window.clone();
        let refresh_tree = refresh_tree.clone();
        let tag_banner = tag_banner.clone();
        let tag_banner_label = tag_banner_label.clone();
        let tag_banner_fill_btn = tag_banner_fill_btn.clone();
        let tag_banner_warning = tag_banner_warning.clone();
        let pending_tag_candidates = pending_tag_candidates.clone();
        add_folder_btn.connect_clicked(move |_| {
            let dialog = gtk::FileDialog::builder().title(i18n::tr(lang, "dialog.choose_folder")).build();
            let state = state.clone();
            let refresh_tree = refresh_tree.clone();
            let tag_banner = tag_banner.clone();
            let tag_banner_label = tag_banner_label.clone();
            let tag_banner_fill_btn = tag_banner_fill_btn.clone();
            let tag_banner_warning = tag_banner_warning.clone();
            let pending_tag_candidates = pending_tag_candidates.clone();
            dialog.select_folder(Some(&window), gio::Cancellable::NONE, move |res| {
                if let Ok(folder) = res {
                    if let Some(path) = folder.path() {
                        add_root_and_rescan(&state, path);
                        refresh_tree();
                        offer_tag_fill_scan(&state, &pending_tag_candidates, &tag_banner, &tag_banner_label, &tag_banner_warning, &tag_banner_fill_btn, false);
                    }
                }
            });
        });
    }

    // Open .m3u/.m3u8 playlist → loads it as the current queue.
    {
        let state = state.clone();
        let window = window.clone();
        let open_playlist_action = gio::SimpleAction::new("open-playlist", None);
        open_playlist_action.connect_activate(move |_, _| {
            let filter = gtk::FileFilter::new();
            filter.add_suffix("m3u");
            filter.add_suffix("m3u8");
            filter.set_name(Some(i18n::tr(lang, "filter.m3u")));
            let filters = gio::ListStore::new::<gtk::FileFilter>();
            filters.append(&filter);
            let dialog = gtk::FileDialog::builder().title(i18n::tr(lang, "dialog.open_playlist")).filters(&filters).build();
            let state = state.clone();
            let window_for_answer = window.clone();
            dialog.open(Some(&window), gio::Cancellable::NONE, move |res| {
                let Some(path) = res.ok().and_then(|file| file.path()) else { return };
                match playlist::load(&path) {
                    Ok(entries) => {
                        let st = state.borrow();
                        let items: Vec<QueueItem> = {
                            let by_file = st.library.by_file();
                            entries.iter().map(|e| controls::queue_item_for_file(&by_file, &e.path, entry_trim(e), None)).collect()
                        };
                        if !items.is_empty() {
                            let _ = st.player.set_queue(items, 0);
                        }
                    }
                    Err(e) => say(&window_for_answer, &i18n::tr(lang, "playlist.open_failed").replace("{error}", &e.to_string())),
                }
            });
        });
        settings_actions.add_action(&open_playlist_action);
    }

    // Saves the current queue as a playlist.
    {
        let state = state.clone();
        let window = window.clone();
        let save_queue_action = gio::SimpleAction::new("save-queue", None);
        save_queue_action.connect_activate(move |_, _| {
            let dialog = gtk::FileDialog::builder().title(i18n::tr(lang, "dialog.save_queue")).initial_name("queue.m3u8").build();
            let state = state.clone();
            let window_for_answer = window.clone();
            dialog.save(Some(&window), gio::Cancellable::NONE, move |res| {
                let Some(path) = res.ok().and_then(|file| file.path()) else { return };
                // In the order shown, which is the order of play.
                let tracks: Vec<playlist::Entry> = state.borrow().player.queue_in_play_order().into_iter().map(|(_, q)| playlist::Entry { start: q.trim.map(|(s, _)| clock_to_secs(s)), stop: q.trim.and_then(|(_, e)| e).map(clock_to_secs), path: q.path }).collect();
                // A save that fails is said, not silent: otherwise the
                // dialog would close and the playlist simply not be there.
                if let Err(e) = playlist::save(&path, &tracks) {
                    say(&window_for_answer, &i18n::tr(lang, "playlist.save_failed").replace("{error}", &e.to_string()));
                }
            });
        });
        settings_actions.add_action(&save_queue_action);
    }

    // "Shuffle Play" the whole library: replaces the Queue with every
    // track from every artist and album, freshly randomized, and starts
    // playing — the one deliberate exception to "the Queue never fills
    // itself", since it's an explicit button press, not automatic.
    {
        let state = state.clone();
        let shuffle_library_action = gio::SimpleAction::new("shuffle-library", None);
        shuffle_library_action.connect_activate(move |_, _| {
            let st = state.borrow();
            let items = flatten_all_tracks(&st.library);
            let _ = st.player.play_shuffled(items);
        });
        settings_actions.add_action(&shuffle_library_action);
    }

    // Polls the filesystem watcher periodically; a rescan once the disk
    // has settled keeps the tree an honest live view of disk state —
    // adds, deletes, and renames all show up without any manual
    // "reload". Settled, not on every event: an album being copied in
    // is hundreds of events, and each one would rescan the whole library
    // on this thread while the copy went on (see `FsWatcher::poll_settled`).
    {
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        glib::timeout_add_local(Duration::from_millis(700), move || {
            let (changed, came_or_went) = state.borrow().watcher.as_ref().map(|w| (w.poll_settled(), w.roots_came_or_went())).unwrap_or((false, false));
            if changed || came_or_went {
                let mut st = state.borrow_mut();
                if came_or_went {
                    let watched = st.library.roots.clone();
                    st.watcher = FsWatcher::new(&watched).ok();
                }
                st.library.rescan();
                // "This album has no cover" is an answer about the disk,
                // and the disk just changed. Dropping only the negative
                // answers lets a `cover.jpg` added to a folder appear
                // the same way an added track does, without re-reading
                // and re-decoding artwork the library already has.
                st.cover_cache.forget_missing();
                st.cover_textures.retain(|_, texture| texture.is_some());
                drop(st);
                refresh_tree();
            }
            glib::ControlFlow::Continue
        });
    }

    // Redraws the visible rows when something they show has changed
    // without the library changing: a background duration or cover
    // lookup landing (see `duration_cache.rs`, `cover_cache.rs`), or the
    // playing track moving on — including when playback advances on its
    // own, which no user action would trigger a refresh for. One timer
    // for the three, rather than three timers doing the same thing.
    {
        let state = state.clone();
        let rebind_visible = rebind_visible.clone();
        let mut last_seen: Option<(u64, u64, Option<QueueItem>)> = None;
        glib::timeout_add_local(Duration::from_millis(500), move || {
            let now = {
                let st = state.borrow();
                (st.duration_cache.resolved(), st.cover_cache.resolved(), st.player.current_item())
            };
            let changed = last_seen.as_ref().is_none_or(|(durations, covers, playing)| (*durations, *covers) != (now.0, now.1) || playing.as_ref().map(|i| (&i.path, i.trim)) != now.2.as_ref().map(|i| (&i.path, i.trim)));
            if changed {
                last_seen = Some(now);
                rebind_visible();
            }
            glib::ControlFlow::Continue
        });
    }

    // Global keyboard shortcuts:
    //  - Space: play/pause
    //  - Ctrl+F: toggle the search bar
    //  - Ctrl+A: select everything in the library tree
    //  - Delete: remove the selected tracks/albums/artists from the
    //    library view (never touches disk — see
    //    tree_model::remove_from_library)
    {
        let state = state.clone();
        let selection_model = selection_model.clone();
        let refresh_tree = refresh_tree.clone();
        let tree_view = tree_view.clone();
        let search_bar = search_bar.clone();
        // **Space is play/pause wherever the focus is, except in text.**
        // Asked in the bubble phase, the focused widget would have it
        // first: a button just clicked (Next, Shuffle, "Shuffle library")
        // takes focus and Space would press it again. The capture phase asks the
        // window before the widget; a text field keeps its spaces.
        let space_controller = gtk::EventControllerKey::new();
        space_controller.set_propagation_phase(gtk::PropagationPhase::Capture);
        {
            let state = state.clone();
            let window = window.downgrade();
            space_controller.connect_key_pressed(move |_, key, _, _| {
                if key != gdk::Key::space {
                    return glib::Propagation::Proceed;
                }
                let typing = window.upgrade().and_then(|w| gtk::prelude::GtkWindowExt::focus(&w)).is_some_and(|f| f.is::<gtk::Editable>());
                if typing {
                    return glib::Propagation::Proceed;
                }
                controls::toggle_play_pause(&state.borrow().player);
                glib::Propagation::Stop
            });
        }
        window.add_controller(space_controller);
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::f && modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                search_bar.set_search_mode(!search_bar.is_search_mode());
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::a && modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                selection_model.select_all();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Delete || key == gdk::Key::KP_Delete {
                let nodes = tree_model::selected_nodes(&selection_model);
                if !nodes.is_empty() {
                    tree_model::remove_from_library(&tree_view, state.clone(), nodes, refresh_tree.clone());
                    return glib::Propagation::Stop;
                }
            }
            glib::Propagation::Proceed
        });
        window.add_controller(key_controller);
    }

    // Clicking the cover art reveals the playing track in the library:
    // expands its artist and album, selects the row and scrolls to it.
    // Useful once the tree has been scrolled away from what is playing,
    // which happens quickly in a library of any size.
    {
        let state = state.clone();
        let selection_model = selection_model.clone();
        let tree_view = tree_view.clone();
        let gesture = gtk::GestureClick::new();
        gesture.connect_released(move |_, _, _, _| {
            // By key, not by file: every track of a cue sheet shares one
            // file, and by file the first of them would be the one shown.
            let Some(playing) = state.borrow().player.current_item().map(|i| controls::key_of(&i)) else { return };

            // Expanding a row inserts children, which shifts every row
            // below it, so the scan restarts after each expansion
            // rather than walking a snapshot that is already stale.
            // Bounded to keep a malformed model from looping forever.
            for _ in 0..64 {
                let mut expanded_something = false;
                let n = selection_model.n_items();
                for pos in 0..n {
                    let Some(row) = selection_model.item(pos).and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) else { continue };
                    let Some(node) = tree_model::node_from_row(&row) else { continue };
                    match &node.kind {
                        tree_model::NodeKind::Track(key) => {
                            if *key == playing {
                                selection_model.select_item(pos, true);
                                // `ListView::scroll_to` needs a newer
                                // GTK than this build targets, so the
                                // scroll is done by moving keyboard
                                // focus to the row, which the scrolled
                                // window follows.
                                tree_view.grab_focus();
                                let _ = tree_view.activate_action("list.scroll-to-item", Some(&pos.to_variant()));
                                return;
                            }
                        }
                        // Artist and album rows are opened on the way
                        // down; whether they contain the track is
                        // settled by the track rows they reveal.
                        _ => {
                            if !row.is_expanded() {
                                let contains = {
                                    let st = state.borrow();
                                    match &node.kind {
                                        tree_model::NodeKind::Artist(path) => {
                                            st.library.artist_at(path).map(|a| a.albums.iter().any(|al| al.tracks.iter().any(|t| t.has_key(&playing)))).unwrap_or(false)
                                        }
                                        tree_model::NodeKind::Album(path) => {
                                            st.library.album_at(path).map(|(_, al)| al.tracks.iter().any(|t| t.has_key(&playing))).unwrap_or(false)
                                        }
                                        tree_model::NodeKind::Track(..) => false,
                                    }
                                };
                                if contains {
                                    row.set_expanded(true);
                                    expanded_something = true;
                                    break;
                                }
                            }
                        }
                    }
                }
                if !expanded_something {
                    return;
                }
            }
        });
        controls_bar.cover.add_controller(gesture);
    }

    // The three library/playback toggles. Each is stateful so the menu
    // shows a checkmark, persists immediately, and takes effect without
    // a restart.
    {
        let state = state.clone();
        let act = gio::SimpleAction::new_stateful("replaygain", None, &state.borrow().replaygain.to_variant());
        act.connect_activate(move |action, _| {
            let enabled = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            state.borrow_mut().replaygain = enabled;
            let st = state.borrow();
            st.player.set_replaygain(enabled);
            action.set_state(&enabled.to_variant());
        });
        settings_actions.add_action(&act);
    }
    {
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        let act = gio::SimpleAction::new_stateful("sort-by-year", None, &state.borrow().sort_albums_by_year.to_variant());
        act.connect_activate(move |action, _| {
            let enabled = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            {
                let mut st = state.borrow_mut();
                st.sort_albums_by_year = enabled;
                st.library.sort_albums_by_year = enabled;
                st.library.rescan();
            }
            refresh_tree();
            action.set_state(&enabled.to_variant());
        });
        settings_actions.add_action(&act);
    }
    {
        let state = state.clone();
        let refresh_tree = refresh_tree.clone();
        let act = gio::SimpleAction::new_stateful("tidy-names", None, &state.borrow().tidy_display_names.to_variant());
        act.connect_activate(move |action, _| {
            let enabled = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            state.borrow_mut().tidy_display_names = enabled;
            // A row's label is baked into the object the tree holds, so
            // re-binding the visible rows would redraw the same stale
            // text. The refresh compares labels and rewrites only the
            // lists whose text actually changed, which here means the
            // album rows and nothing else.
            refresh_tree();
            action.set_state(&enabled.to_variant());
        });
        settings_actions.add_action(&act);
    }

    // The tray icon, and the close-to-tray behaviour built on it. The
    // icon is registered regardless of the setting, so toggling it on
    // takes effect immediately rather than at next launch — but hiding
    // to the tray only ever happens when a tray genuinely exists (see
    // `tray.rs`), since hiding with no icon to restore from would leave
    // the application running and unreachable.
    let tray = {
        let window = window.clone();
        let for_menu = window.clone();
        let state_for_menu = state.clone();
        // **The tray's menu**: five lines, and each is one act this player already has —
        // nothing new is invented behind the icon.
        crate::tray::install(
            move || {
                window.present();
            },
            move |word| match word {
                "show" => for_menu.present(),
                "play_pause" => {
                    let st = state_for_menu.borrow();
                    crate::ui::controls::toggle_play_pause(&st.player);
                }
                "next" => {
                    let _ = state_for_menu.borrow().player.next();
                }
                "previous" => {
                    let _ = state_for_menu.borrow().player.previous();
                }
                "quit" => quit(&state_for_menu),
                _ => {}
            },
            state.borrow().language,
        )
    };
    {
        let state = state.clone();
        let tray = tray.clone();
        window.connect_close_request(move |win| {
            save_session(&state);
            if state.borrow().close_to_tray && tray.is_available() {
                win.set_visible(false);
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
    }
    {
        let state = state.clone();
        let tray = tray.clone();
        let window = window.clone();
        let close_to_tray_action = gio::SimpleAction::new_stateful("close-to-tray", None, &state.borrow().close_to_tray.to_variant());
        close_to_tray_action.connect_activate(move |action, _| {
            let enabled = !action.state().and_then(|s| s.get::<bool>()).unwrap_or(false);
            // Turning this on without a working tray would make the
            // close button hide a window that can never be brought
            // back, so it's refused with an explanation rather than
            // silently accepted.
            if enabled && !tray.is_available() {
                let note = gtk::AlertDialog::builder().message(i18n::tr(lang, "tray.unavailable")).build();
                note.show(Some(&window));
                return;
            }
            state.borrow_mut().close_to_tray = enabled;
            action.set_state(&enabled.to_variant());
        });
        settings_actions.add_action(&close_to_tray_action);
    }

    // Also saves periodically. `close_request` alone would lose the
    // session on a crash or a forced kill; a low-frequency safety-net
    // save costs nothing noticeable — it's just a JSON write — and
    // bounds how stale the resume point can get.
    {
        let state = state.clone();
        glib::timeout_add_local(Duration::from_secs(20), move || {
            save_session(&state);
            glib::ControlFlow::Continue
        });
    }

    crate::trace("build_ui: presenting window");
    window.present();
    crate::trace("build_ui: window presented");
}

/// The standard GTK "Keyboard Shortcuts" window, listing every shortcut
/// the application actually has. English regardless of the display
/// language, same as the About dialog.
fn show_shortcuts_window(parent: &gtk::ApplicationWindow) {
    let window = gtk::ShortcutsWindow::builder().transient_for(parent).modal(true).build();
    let section = gtk::ShortcutsSection::builder().section_name("main").build();

    let playback_group = gtk::ShortcutsGroup::builder().title("Playback").build();
    playback_group.append(&gtk::ShortcutsShortcut::builder().accelerator("space").title("Play / Pause").build());
    section.append(&playback_group);

    let library_group = gtk::ShortcutsGroup::builder().title("Library tree").build();
    for (accel, title) in [("<Control>f", "Search"), ("<Control>a", "Select all"), ("Delete", "Remove selected from Library (never touches disk)")] {
        library_group.append(&gtk::ShortcutsShortcut::builder().accelerator(accel).title(title).build());
    }
    section.append(&library_group);

    let queue_group = gtk::ShortcutsGroup::builder().title("Queue panel").build();
    for (accel, title) in [("<Control>a", "Select all"), ("Delete", "Remove selected from the queue")] {
        queue_group.append(&gtk::ShortcutsShortcut::builder().accelerator(accel).title(title).build());
    }
    section.append(&queue_group);

    window.set_child(Some(&section));
    window.present();
}

/// Seconds from the saved session as a `ClockTime`.
///
/// Everything about the input is untrusted: it is a plain JSON number
/// in a file anyone can edit, and a save cut short could leave anything
/// there. A negative value, or a NaN, becomes zero; a value too large
/// to be a time saturates on the cast to `u64` and would land on
/// exactly the number `ClockTime::from_nseconds` panics on, which
/// `clock_from_nanos` is there to prevent — this runs during startup, so
/// the panic would take the whole application down on every launch until
/// the file was found and deleted.
fn secs_to_clock(secs: f64) -> gst::ClockTime {
    crate::player::clock_from_nanos((secs.max(0.0) * 1_000_000_000.0) as u64)
}

fn clock_to_secs(t: gst::ClockTime) -> f64 {
    t.nseconds() as f64 / 1_000_000_000.0
}

/// Decodes cover art no larger than the space it will be drawn in.
///
/// Decoding at full size is what a plain `Texture::from_bytes` does,
/// and a sleeve scan is commonly 2000 pixels square — measured at about
/// 12 MB of resident memory each, for pictures this application draws
/// between 64 and 220 pixels wide. The tree keeps one per album, so
/// full-size decoding there would run to over a gigabyte across a few
/// hundred albums; the transport bar and the Info panel keep only one at
/// a time, but would pay the decode on every track change all the same.
///
/// The size is asked for before the image is decoded, so the full-size
/// picture is never built at all.
///
/// Shrinking only. `Pixbuf::from_stream_at_scale` scales to the box in
/// both directions, which would stretch a 40-pixel `folder.jpg` up to
/// the limit and leave it softer than the original for no gain.
pub(crate) fn decode_cover(bytes: &[u8], max_pixels: i32) -> Result<gdk::Texture, glib::Error> {
    decode_cover_pixbuf(bytes, max_pixels).map(|pixbuf| gdk::Texture::for_pixbuf(&pixbuf))
}

/// A cover decoded no larger than `max_pixels` on its longer side, as
/// pixels that can still be read: the transport bar reads the album's
/// colour from them.
pub(crate) fn decode_cover_pixbuf(bytes: &[u8], max_pixels: i32) -> Result<gtk4::gdk_pixbuf::Pixbuf, glib::Error> {
    use gtk4::gdk_pixbuf::prelude::PixbufLoaderExt;

    let loader = gtk4::gdk_pixbuf::PixbufLoader::new();
    loader.connect_size_prepared(move |loader, width, height| {
        let largest = width.max(height);
        if largest <= max_pixels {
            return;
        }
        let scale = max_pixels as f64 / largest as f64;
        loader.set_size(((width as f64 * scale).round() as i32).max(1), ((height as f64 * scale).round() as i32).max(1));
    });
    loader.write(bytes)?;
    loader.close()?;
    loader.pixbuf().ok_or_else(|| glib::Error::new(gtk4::gdk_pixbuf::PixbufError::CorruptImage, "the image loader produced nothing"))
}

/// Puts a CSS class on a widget or takes it off: for the rows a list
/// recycles, where every bind sets each class one way or the other.
pub(crate) fn set_class(widget: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        widget.add_css_class(class);
    } else {
        widget.remove_css_class(class);
    }
}

/// A running time, as `m:ss` — or `h:mm:ss` once it passes an hour.
///
/// One function for the transport bar, the tree's duration column and
/// the Info panel, with an hour field: as minutes and seconds alone, an
/// eighty-minute mix would read as `80:00`, and a two-hour DJ set as
/// `123:45`. Long tracks are not exotic here — a cue-sheet side, a live
/// set, an audiobook chapter — and the transport bar's own layout code
/// sizes its labels against the example "1:02:33".
pub(crate) fn format_running_time(total_secs: u64) -> String {
    let (hours, minutes, seconds) = (total_secs / 3600, (total_secs % 3600) / 60, total_secs % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Writes the current session — queue, playing position, volume,
/// shuffle/repeat and the UI preferences — to disk.
///
/// The window's close button calls this, and `quit` does for every other
/// way out. A periodic autosave runs alongside, but only every 20
/// seconds, so an exit that skips this call loses up to that much of the
/// session.
pub(crate) fn save_session(state: &Rc<RefCell<AppState>>) {
    let st = state.borrow();
    let queue = st.player.queue_snapshot();
    // The position belongs to what plays: a Queue entry, or a track from
    // the tree, which is kept with it.
    let current_index = st.player.current_queue_index();
    let playing_from_the_tree = st.player.playing_from_the_tree();
    let position_secs = if current_index.is_some() || playing_from_the_tree.is_some() { st.player.position().map(clock_to_secs).unwrap_or(0.0) } else { 0.0 };
    let persisted = crate::state_store::PersistedState {
        roots: st.library.roots.clone(),
        queue: queue.iter().map(persisted_item).collect(),
        play_order: Some(st.player.play_order()),
        current_index,
        playing_from_the_tree: playing_from_the_tree.as_ref().map(persisted_item),
        position_secs,
        volume: st.player.volume(),
        shuffle: st.player.shuffle(),
        repeat: st.player.repeat(),
        skip_delete_confirmation: st.skip_delete_confirmation,
        language: st.language,
        excluded: st.library.excluded.iter().cloned().collect(),
        queue_visible: st.queue_visible,
        close_to_tray: st.close_to_tray,
        replaygain: st.replaygain,
        sort_albums_by_year: st.sort_albums_by_year,
        tidy_display_names: st.tidy_display_names,
    };
    if let Err(e) = crate::state_store::save(&persisted) {
        eprintln!("cratesound: failed to save session state: {e}");
    }
}

/// A Queue entry or the track from the tree, as the session file keeps it.
fn persisted_item(q: &QueueItem) -> crate::state_store::PersistedQueueItem {
    crate::state_store::PersistedQueueItem { path: q.path.clone(), display: q.display.clone(), trim_start_secs: q.trim.map(|(s, _)| clock_to_secs(s)), trim_end_secs: q.trim.and_then(|(_, e)| e).map(clock_to_secs) }
}

/// A playlist line's stretch of its file, for a cue track.
fn entry_trim(e: &playlist::Entry) -> Option<crate::player::TrimRange> {
    e.start.map(|s| (secs_to_clock(s), e.stop.map(secs_to_clock)))
}

/// A saved entry's stretch of its file, for a cue track.
fn saved_trim(q: &crate::state_store::PersistedQueueItem) -> Option<crate::player::TrimRange> {
    q.trim_start_secs.map(|s| (secs_to_clock(s), q.trim_end_secs.map(secs_to_clock)))
}

/// Ends the application from anywhere but the close button — the tray's
/// Quit, MPRIS `Quit` — with the session written first.
///
/// One way out, for MPRIS and the tray's Quit alike: two ways would
/// disagree, and a quit that does not save loses up to twenty seconds of
/// the session.
pub(crate) fn quit(state: &Rc<RefCell<AppState>>) {
    save_session(state);
    if let Some(app) = gio::Application::default() {
        app.quit();
    }
}

/// A short message over `parent` — for a refusal, which names its cause.
fn say(parent: &impl IsA<gtk::Window>, message: &str) {
    gtk::AlertDialog::builder().message(message).build().show(Some(parent));
}

/// The list of folders the library is built from, with a way to take one
/// out again.
///
/// Without this a folder could be added and never removed: the only way
/// out would be hand-editing the saved session file. It is also the one
/// place that says out loud what removing a folder does, since the
/// behaviour is otherwise invisible — nothing on disk changes, and
/// adding the folder again brings everything back.
fn show_library_folders(parent: &impl IsA<gtk::Window>, state: Rc<RefCell<AppState>>, refresh: Rc<dyn Fn()>) {
    let lang = state.borrow().language;

    let dialog = gtk::Window::builder().title(i18n::tr(lang, "folders.title")).modal(true).build();
    dialog.set_transient_for(Some(parent));

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let list = gtk::Box::new(gtk::Orientation::Vertical, 8);
    let roots = state.borrow().library.roots.clone();

    // Kept in the list rather than added only when the list starts
    // empty, so that removing the last folder leaves this behind
    // instead of a blank dialog with a Close button.
    let empty_label = gtk::Label::new(Some(i18n::tr(lang, "folders.empty")));
    empty_label.set_xalign(0.0);
    empty_label.add_css_class("dim-label");
    empty_label.set_visible(roots.is_empty());
    list.append(&empty_label);

    for root in roots {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);

        let name = gtk::Label::new(Some(&root.display().to_string()));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
        row.append(&name);

        // A folder that has gone away — an unplugged drive, a rename —
        // still counts as part of the library and contributes nothing.
        // Saying so beats leaving somebody to wonder why it is empty.
        if !root.is_dir() {
            let missing = gtk::Label::new(Some(i18n::tr(lang, "folders.missing")));
            missing.add_css_class("dim-label");
            row.append(&missing);
        }

        let remove_btn = gtk::Button::with_label(i18n::tr(lang, "delete.remove"));
        row.append(&remove_btn);
        list.append(&row);

        let state = state.clone();
        let refresh = refresh.clone();
        let list_for_row = list.clone();
        let row_widget = row.clone();
        let empty_label = empty_label.clone();
        remove_btn.connect_clicked(move |_| {
            {
                let mut st = state.borrow_mut();
                // Through `forget_root`, not `library.remove_root`, so
                // the caches let go of the folder's tracks and artwork
                // along with it.
                st.forget_root(&root);
                // The watcher is built from the root list, so leaving it
                // alone would keep polling a folder the library no
                // longer has anything to do with — every save inside it
                // would trigger a pointless rescan.
                let watched = st.library.roots.clone();
                st.watcher = FsWatcher::new(&watched).ok();
                empty_label.set_visible(st.library.roots.is_empty());
            }
            list_for_row.remove(&row_widget);
            refresh();
        });
    }
    content.append(&list);

    let hint = gtk::Label::new(Some(i18n::tr(lang, "folders.hint")));
    hint.set_wrap(true);
    hint.set_xalign(0.0);
    hint.set_max_width_chars(52);
    hint.add_css_class("dim-label");
    content.append(&hint);

    let button_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    button_row.set_halign(gtk::Align::End);
    button_row.set_margin_top(4);
    let close_btn = gtk::Button::with_label(i18n::tr(lang, "folders.close"));
    button_row.append(&close_btn);
    content.append(&button_row);

    dialog.set_child(Some(&content));
    {
        let dialog = dialog.clone();
        close_btn.connect_clicked(move |_| dialog.close());
    }
    dialog.present();
}

/// Puts the saved session's folders back, exactly as they were left —
/// hidden tracks included. Not the same thing as somebody adding a
/// folder, which is why it does not go through `add_root_and_rescan`:
/// un-hiding here would undo every "Remove from Library" on every
/// launch.
fn restore_roots(state: &Rc<RefCell<AppState>>, roots: Vec<PathBuf>) {
    let mut st = state.borrow_mut();
    for root in roots {
        st.library.restore_root(root);
    }
    let watched = st.library.roots.clone();
    st.watcher = FsWatcher::new(&watched).ok();
}

/// Somebody added a folder — from the button, or by dropping it on the
/// window. That is a statement about what they want in the library, so
/// anything hidden under it comes back.
///
/// Not `restore_roots`, which would make the two gestures one piece of
/// code: adding a folder would behave like a session restore, and the
/// way back from "Remove from Library" would only work by accident, in
/// the one case where the folder happened to already be a root.
fn add_root_and_rescan(state: &Rc<RefCell<AppState>>, path: PathBuf) {
    let mut st = state.borrow_mut();
    st.library.add_root(path);
    let watched = st.library.roots.clone();
    st.watcher = FsWatcher::new(&watched).ok();
}

/// Double-clicking (or pressing Enter on) a track plays it with
/// Next/Previous free to browse the rest of its album — the Queue is
/// left completely untouched either way (see `Player::play_scoped`).
fn play_from_tree_position(state: &Rc<RefCell<AppState>>, selection_model: &gtk::MultiSelection, position: u32) {
    let Some(row) = selection_model.item(position) else { return };
    let Some(list_row) = row.downcast_ref::<gtk::TreeListRow>() else { return };
    let Some(node) = tree_model::node_from_row(list_row) else { return };

    let st = state.borrow();
    if let tree_model::NodeKind::Track(key) = &node.kind {
        let (items, idx) = controls::album_scope_for_track(&st.library, key);
        if !items.is_empty() {
            let _ = st.player.play_scoped(items, idx);
        }
    }
}

/// Builds playback `QueueItem`s directly from a parsed `.cue` sheet,
/// without needing a scanned `Library` — used when a `.cue` is dropped
/// straight onto the window. Reuses `library::expand_cue_sheet` for the
/// actual track/offset computation, so this stays in sync with how the
/// same sheet would be expanded during a normal folder scan.
///
/// A track the library has is the library's entry: its album is the
/// release folder, where the sheet's first file alone would make it
/// `CD1`, and Repeat Album would take a sheet dropped in and the same
/// album played from the tree for two albums.
fn queue_items_from_cue_sheet(by_file: &crate::library::FileIndex<'_>, sheet: &crate::cue::CueSheet) -> Vec<QueueItem> {
    // Every FILE section of a sheet normally lives in the same
    // directory — Side A and Side B of one release, say — so deriving
    // the album context once, from the first section, keeps every track
    // from this sheet grouped as one album, which matters for Repeat
    // Album, which wraps around a contiguous run sharing the same
    // `album_path`.
    let album_path = sheet.files.first().and_then(|f| f.audio_file.parent()).map(|p| p.to_path_buf()).unwrap_or_default();
    let album_name = album_path.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let artist_name = album_path.parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    crate::library::expand_cue_sheet(sheet)
        .into_iter()
        .map(|t| {
            let trim = match t.source {
                crate::library::TrackSource::Cue { start, end } => Some((crate::player::clock_from_nanos(start.as_nanos()), end.map(|e| crate::player::clock_from_nanos(e.as_nanos())))),
                crate::library::TrackSource::File => None,
            };
            let known = controls::queue_item_for_file(by_file, &t.path, trim, None);
            if by_file.contains_key(t.path.as_path()) && known.trim == trim {
                return known;
            }
            QueueItem { path: t.path, album_path: album_path.clone(), display: crate::library::display_label(&artist_name, &album_name, &t.title), title: t.title, artist: artist_name.clone(), album: album_name.clone(), trim }
        })
        .collect()
}

fn flatten_all_tracks(library: &Library) -> Vec<QueueItem> {
    let mut out = Vec::new();
    for artist in &library.artists {
        for album in &artist.albums {
            for track in &album.tracks {
                out.push(controls::queue_item_from_track(artist, album, track));
            }
        }
    }
    out
}

/// A small confirmation dialog (Cancel / Confirm) for anything about to
/// write into the user's actual audio files — used by both the
/// folder-scan banner and the Info panel's per-track equivalent, so
/// there's exactly one real gate before any tag or cover write happens,
/// not just a caption next to the button that already performs it.
pub(crate) fn confirm_write_dialog(parent: Option<&impl IsA<gtk::Window>>, lang: i18n::Language, message: &str, on_confirm: impl Fn() + 'static) {
    let dialog = gtk::Window::builder().title(i18n::tr(lang, "writeconfirm.title")).modal(true).resizable(false).build();
    if let Some(p) = parent {
        dialog.set_transient_for(Some(p));
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);
    content.set_size_request(360, -1);

    let label = gtk::Label::new(Some(message));
    label.set_wrap(true);
    label.set_xalign(0.0);
    content.append(&label);

    let warning = gtk::Label::new(Some(i18n::tr(lang, "tagscan.write_warning")));
    warning.set_wrap(true);
    warning.set_xalign(0.0);
    warning.add_css_class("dim-label");
    warning.add_css_class("caption");
    content.append(&warning);

    let button_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    button_row.set_halign(gtk::Align::End);
    button_row.set_margin_top(4);
    let cancel_btn = gtk::Button::with_label(i18n::tr(lang, "delete.cancel"));
    let confirm_btn = gtk::Button::with_label(i18n::tr(lang, "writeconfirm.confirm"));
    confirm_btn.add_css_class("suggested-action");
    button_row.append(&cancel_btn);
    button_row.append(&confirm_btn);
    content.append(&button_row);

    dialog.set_child(Some(&content));

    {
        let dialog = dialog.clone();
        cancel_btn.connect_clicked(move |_| dialog.close());
    }
    {
        let dialog = dialog.clone();
        confirm_btn.connect_clicked(move |_| {
            on_confirm();
            dialog.close();
        });
    }

    dialog.present();
}

pub(crate) fn repeat_icon_name(mode: RepeatMode) -> &'static str {
    match mode {
        RepeatMode::Off => "media-playlist-consecutive-symbolic",
        RepeatMode::Track => "media-playlist-repeat-song-symbolic",
        RepeatMode::Album | RepeatMode::Playlist => "media-playlist-repeat-symbolic",
    }
}

#[derive(Clone)]
struct TagFillCandidate {
    path: PathBuf,
    /// The album folder the library files it under, where its cover is looked for first.
    album_path: PathBuf,
    title: String,
    /// None for a track with no artist or no album folder of its own: nothing is written there.
    artist: Option<String>,
    album: Option<String>,
}

/// The picture on disk a candidate's file is given, if any.
fn folder_cover_of(c: &TagFillCandidate) -> Option<PathBuf> {
    crate::library::cover_for(&c.album_path, &c.path)
}

/// One candidate's file filled with what the library names it, and the date and cover found for it.
fn fill_candidate(c: &TagFillCandidate, date: Option<&str>, cover: Option<&[u8]>) -> anyhow::Result<()> {
    crate::tag_fill::fill_missing_tags(&c.path, Some(&c.title), c.artist.as_deref(), c.album.as_deref(), date, cover)
}

/// Every plain-file track in the library. Cue-derived tracks are
/// excluded — several of them can share one physical file, so there's
/// no single sensible title/artist/album to write into that file's
/// tags.
fn candidates_from_library(library: &Library) -> Vec<TagFillCandidate> {
    let mut out = Vec::new();
    for artist in &library.artists {
        for album in &artist.albums {
            for track in &album.tracks {
                if track.source == crate::library::TrackSource::File {
                    out.push(TagFillCandidate { path: track.path.clone(), album_path: album.path.clone(), title: track.title.clone(), artist: artist.name.clone(), album: album.name.clone() });
                }
            }
        }
    }
    out
}

thread_local! {
    /// Whether a missing-tags scan is already running.
    ///
    /// The scan reads the tags of every file in the library on a
    /// background thread and shows nothing while it does, so on a large
    /// library there is a long stretch where the menu item looks
    /// unresponsive — and clicking it again started a second full pass
    /// over the same files, racing the first to write the same answer
    /// into the same banner. Only the main thread ever touches this,
    /// which is why a plain `Cell` is enough.
    static TAG_SCAN_RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };

    /// Set while a fill writes into files. A scan asked for meanwhile
    /// (a folder added, the menu item) would find the files not yet
    /// reached, show the Fill button again, and a click would start a
    /// second writer over the same files beside the first — two threads
    /// writing one file's tags, and two lookups a second where
    /// MusicBrainz asks for one. The banner shows the fill's progress all the while, so
    /// what is asked for during it can wait in silence.
    static TAG_FILL_RUNNING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Background-scans every plain-file track in the library for missing
/// title/artist/album tags or cover art (cheap local reads, no network)
/// and shows the dismissible banner if any are found. `announce_if_clean`
/// controls what happens when nothing's missing: `false` for the
/// automatic post-"Add folder" scan, where silence is right — most
/// folders are already well-tagged, and a banner every time would get
/// old fast; `true` for the explicit "Check for missing tags/covers…"
/// settings-menu action, where silence would look like the button did
/// nothing.
fn offer_tag_fill_scan(state: &Rc<RefCell<AppState>>, pending: &Rc<RefCell<Vec<TagFillCandidate>>>, tag_banner: &gtk::Box, tag_banner_label: &gtk::Label, tag_banner_warning: &gtk::Label, tag_banner_fill_btn: &gtk::Button, announce_if_clean: bool) {
    let lang = state.borrow().language;
    if TAG_FILL_RUNNING.with(|running| running.get()) {
        return;
    }
    if TAG_SCAN_RUNNING.with(|running| running.get()) {
        // Asked for again while one is already running. Refusing in
        // silence is the same "the button did nothing" hole this
        // function exists to avoid — and it is *why* a second click
        // happens, since a scan shows nothing until it finishes. Say
        // that a check is under way instead.
        if announce_if_clean {
            tag_banner_label.set_text(i18n::tr(lang, "tagscan.checking"));
            tag_banner_fill_btn.set_visible(false);
            tag_banner_warning.set_visible(false);
            tag_banner.set_visible(true);
        }
        return;
    }
    let all_candidates = {
        let st = state.borrow();
        candidates_from_library(&st.library)
    };
    if all_candidates.is_empty() {
        // An empty library has nothing to scan, but the menu item still
        // has to answer for itself: returning in silence here is
        // exactly the "looks like the button did nothing" case that
        // `announce_if_clean` exists to prevent, and it would happen
        // precisely when there is least on screen to explain it.
        if announce_if_clean {
            tag_banner_label.set_text(i18n::tr(lang, "tagscan.none_found"));
            tag_banner_fill_btn.set_visible(false);
            tag_banner_warning.set_visible(false);
            tag_banner.set_visible(true);
        }
        return;
    }

    let tag_banner = tag_banner.clone();
    let tag_banner_label = tag_banner_label.clone();
    let tag_banner_warning = tag_banner_warning.clone();
    let tag_banner_fill_btn = tag_banner_fill_btn.clone();
    let pending = pending.clone();

    // The scan itself takes as long as reading every file's tags takes,
    // and showing nothing at all until it finishes would mean, on a large
    // library, minutes of a menu item that looks broken. Only for an
    // explicit request: after adding a folder, silence is right, since
    // most folders turn out to have nothing missing and a banner every
    // time would wear out its welcome.
    if announce_if_clean {
        tag_banner_label.set_text(i18n::tr(lang, "tagscan.checking"));
        tag_banner_fill_btn.set_visible(false);
        tag_banner_warning.set_visible(false);
        tag_banner.set_visible(true);
    }

    TAG_SCAN_RUNNING.with(|running| running.set(true));
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let mut gapped = Vec::new();
        for c in all_candidates {
            let gaps = crate::panic_guard::guard(c.path.display(), || crate::tag_fill::read_tag_gaps(&c.path, &c.album_path)).and_then(|r| r.ok());
            if let Some(gaps) = gaps {
                if gaps.any() {
                    gapped.push(c);
                }
            }
        }
        let _ = tx.send_blocking(gapped);
    });

    glib::spawn_future_local(async move {
        let received = rx.recv().await;
        // Cleared however this ends, including the channel closing
        // without an answer — a flag left set would refuse every later
        // scan for the rest of the session.
        TAG_SCAN_RUNNING.with(|running| running.set(false));
        let Ok(gapped) = received else { return };
        if gapped.is_empty() {
            if announce_if_clean {
                tag_banner_label.set_text(i18n::tr(lang, "tagscan.none_found"));
                tag_banner_fill_btn.set_visible(false);
                // Nothing will actually be written in this case — the
                // warning about writing into files would be confusing
                // attached to a "nothing to do" message.
                tag_banner_warning.set_visible(false);
                tag_banner.set_visible(true);
            }
            return;
        }
        let n = gapped.len();
        *pending.borrow_mut() = gapped;
        tag_banner_label.set_text(&i18n::tag_scan_found_message(lang, n));
        tag_banner_warning.set_visible(true);
        tag_banner_fill_btn.set_sensitive(true);
        tag_banner_fill_btn.set_label(i18n::tr(lang, "tagscan.fill_button"));
        tag_banner_fill_btn.set_visible(true);
        tag_banner.set_visible(true);
    });
}

/// Applies the tag fill: for each candidate, looks up its release online
/// (MusicBrainz first, then iTunes as a fallback) for a release date and
/// cover, then writes whatever is still missing. Runs entirely on a
/// background thread with a deliberate pause between requests, respecting
/// MusicBrainz's request-rate guidance for unauthenticated clients. Never
/// overwrites an existing tag or embedded picture — see
/// `tag_fill::fill_missing_tags`. Every write's actual success or failure
/// is tracked and reported: a failure is logged with its exact reason and
/// counted honestly in the final summary, never assumed to have worked.
/// What one online lookup gave a release: its date and its cover.
type ReleaseAnswer = (Option<String>, Option<Vec<u8>>);

fn apply_tag_fill(lang: i18n::Language, candidates: Vec<TagFillCandidate>, tag_banner_label: gtk::Label, fill_btn: gtk::Button) {
    TAG_FILL_RUNNING.with(|running| running.set(true));
    let total = candidates.len();
    let attempted = Arc::new(AtomicUsize::new(0));
    let succeeded = Arc::new(AtomicUsize::new(0));
    let attempted_for_worker = attempted.clone();
    let succeeded_for_worker = succeeded.clone();

    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        // One lookup per release, not per track. Every track of an album
        // asks the same question — its artist and album — and asking it
        // again would mean twelve requests and twelve pauses for one
        // record, and twelve chances for the service to answer
        // differently.
        let mut asked: std::collections::HashMap<(String, String), ReleaseAnswer> = std::collections::HashMap::new();
        for c in &candidates {
            // A cover.jpg/folder.png/etc already sitting in the album's
            // own folder takes priority over anything fetched online —
            // it is the folder's own file, already matched to this exact
            // release by definition, and doesn't depend on an online
            // catalog having (or correctly matching) art for it.
            let folder_cover = folder_cover_of(c).and_then(|p| crate::panic_guard::guard(p.display(), || std::fs::read(&p)).and_then(|r| r.ok()));

            // The online lookup is only worth its cost when it can
            // actually contribute something. Each one waits on a remote
            // server — up to the request timeout, plus a deliberate
            // pause afterwards to stay within MusicBrainz's rate
            // guidance — so running it per track regardless turns a
            // library-wide fill into many minutes of mostly waiting,
            // during which nothing appears to happen. When a local
            // cover already exists and the file only needs its
            // title/artist/album (all derived from folder names), the
            // network can contribute nothing but a release date, which
            // is not worth stalling every single track for.
            let gaps = crate::panic_guard::guard(c.path.display(), || crate::tag_fill::read_tag_gaps(&c.path, &c.album_path)).and_then(|r| r.ok());
            // The services are asked only of a track with an artist and an album of its own: the library's
            // placeholder for a missing album names no release.
            let release = c.artist.clone().zip(c.album.clone());
            let needs_cover_from_online = gaps.map(|g| g.missing_cover).unwrap_or(true) && folder_cover.is_none() && release.is_some();
            let release = release.unwrap_or_default();
            let asked_now = needs_cover_from_online && !asked.contains_key(&release);
            if asked_now {
                let online_result = crate::panic_guard::guard(format!("{} — {}", release.0, release.1), || crate::metadata::fetch_online_release_info(&release.0, &release.1));
                if let Some(Err(e)) = &online_result {
                    eprintln!("cratesound: online lookup failed for {} — {}: {e}", release.0, release.1);
                }
                let online = online_result.and_then(|r| r.ok());
                asked.insert(release.clone(), (online.as_ref().and_then(|i| i.release_date.clone()), online.and_then(|i| i.cover)));
            }
            let (date, online_cover) = if needs_cover_from_online { asked.get(&release).cloned().unwrap_or_default() } else { (None, None) };
            let cover = folder_cover.or(online_cover);
            match crate::panic_guard::guard(c.path.display(), || fill_candidate(c, date.as_deref(), cover.as_deref())) {
                Some(Ok(())) => {
                    succeeded_for_worker.fetch_add(1, Ordering::Relaxed);
                }
                Some(Err(e)) => {
                    eprintln!("cratesound: failed to write tags for {}: {e}", c.path.display());
                }
                None => {} // panic_guard already printed its own diagnostic
            }
            attempted_for_worker.fetch_add(1, Ordering::Relaxed);
            // The pause exists purely to respect MusicBrainz's request
            // rate guidance, so it's only owed when a request was
            // actually made.
            if asked_now {
                std::thread::sleep(Duration::from_millis(1100));
            }
        }
        let _ = tx.send_blocking(());
    });

    let poll_label = tag_banner_label.clone();
    let poll_attempted = attempted.clone();
    let poll_id = glib::timeout_add_local(Duration::from_millis(300), move || {
        let n = poll_attempted.load(Ordering::Relaxed);
        poll_label.set_text(&i18n::tag_fill_progress(lang, n, total));
        glib::ControlFlow::Continue
    });

    glib::spawn_future_local(async move {
        let _ = rx.recv().await;
        TAG_FILL_RUNNING.with(|running| running.set(false));
        poll_id.remove();
        let ok = succeeded.load(Ordering::Relaxed);
        tag_banner_label.set_text(&i18n::tag_fill_done(lang, ok, total));
        fill_btn.set_visible(false);
    });
}

#[cfg(test)]
mod session_time_tests {
    use super::secs_to_clock;

    /// The saved session is a JSON file anyone can edit, and a number
    /// in it must not reach `ClockTime::from_nseconds` unchecked. An
    /// absurd one would saturate onto the single value that panics —
    /// during startup, so the application would go down on every launch
    /// until the file was found and deleted, which is exactly the outcome
    /// `state_store`'s corrupt-file handling exists to prevent.
    #[test]
    fn a_nonsense_position_in_the_session_file_does_not_take_startup_down() {
        assert_eq!(secs_to_clock(0.0), gstreamer::ClockTime::ZERO);
        assert_eq!(secs_to_clock(42.5).mseconds(), 42_500);
        assert_eq!(secs_to_clock(-1.0), gstreamer::ClockTime::ZERO, "a negative position is the start of the track");
        assert_eq!(secs_to_clock(f64::NAN), gstreamer::ClockTime::ZERO);
        assert_eq!(secs_to_clock(f64::INFINITY), gstreamer::ClockTime::MAX);
        assert_eq!(secs_to_clock(1e30), gstreamer::ClockTime::MAX);
    }
}

#[cfg(test)]
mod running_time_tests {
    use super::format_running_time;

    #[test]
    fn short_tracks_read_as_minutes_and_seconds() {
        assert_eq!(format_running_time(0), "0:00");
        assert_eq!(format_running_time(9), "0:09");
        assert_eq!(format_running_time(65), "1:05");
        assert_eq!(format_running_time(3599), "59:59");
    }

    /// The case all three call sites got wrong: past an hour, the
    /// minutes field simply kept counting up.
    #[test]
    fn an_hour_is_an_hour_not_sixty_minutes() {
        assert_eq!(format_running_time(3600), "1:00:00");
        assert_eq!(format_running_time(4800), "1:20:00", "an eighty-minute mix is not 80:00");
        assert_eq!(format_running_time(3753), "1:02:33", "the very example the transport bar sizes its labels against");
        assert_eq!(format_running_time(7425), "2:03:45");
    }
}


#[cfg(test)]
mod fill_tests {
    use super::*;

    /// **The cover the tree shows is the cover a fill takes.** An album keeps `cover.jpg` in its own folder and some
    /// tracks in a folder below it that is not named like a disc: the tree shows the album's cover, and a fill that
    /// found none would go online and embed somebody's cover beside it.
    #[test]
    fn a_track_below_its_album_takes_the_album_s_cover() {
        let root = std::env::temp_dir().join(format!("cratesound_extras_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("Artist/Album/Extras")).unwrap();
        std::fs::write(root.join("Artist/Album/cover.jpg"), b"a picture").unwrap();
        std::fs::write(root.join("Artist/Album/Extras/demo.flac"), b"").unwrap();
        let mut library = Library::new();
        library.add_root(root.clone());
        let covers: Vec<Option<PathBuf>> = candidates_from_library(&library).iter().map(folder_cover_of).collect();
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(covers, vec![Some(root.join("Artist/Album/cover.jpg"))]);
    }

    /// **No made-up name is written into the music files.** The library groups a file lying loose at a root, and one lying
    /// loose in an artist's folder, under names of its own making; those are not the files' names, and a fill writes
    /// no artist and no album it does not have.
    #[test]
    fn a_loose_untagged_file_is_filled_with_no_made_up_name() {
        use lofty::file::TaggedFileExt;
        use lofty::tag::Accessor;
        let root = std::env::temp_dir().join(format!("cratesound_loose_{}", std::process::id()));
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("Some Artist")).unwrap();
        let files = [root.join("loose.wav"), root.join("Some Artist").join("loose too.wav")];
        for f in &files {
            let location = format!("location={}", f.display());
            assert!(std::process::Command::new("gst-launch-1.0").args(["-q", "-e", "audiotestsrc", "num-buffers=10", "!", "audioconvert", "!", "wavenc", "!", "filesink", &location]).status().unwrap().success());
        }
        let mut library = Library::new();
        library.add_root(root.clone());
        let candidates = candidates_from_library(&library);
        for c in &candidates {
            fill_candidate(c, None, None).unwrap();
        }
        let names: Vec<(Option<String>, Option<String>)> = files
            .iter()
            .map(|f| {
                let file = lofty::probe::Probe::open(f).unwrap().read().unwrap();
                let tag = file.primary_tag();
                (tag.and_then(|t| t.artist().map(|s| s.into_owned())), tag.and_then(|t| t.album().map(|s| s.into_owned())))
            })
            .collect();
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(candidates.len(), 2, "both loose files are candidates");
        assert_eq!(names[0], (None, None), "the file at the root was given a made-up artist or album");
        assert_eq!(names[1], (Some("Some Artist".into()), None), "the file in the artist's folder was given a made-up album");
    }
}
