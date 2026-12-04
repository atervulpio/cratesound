//! The right-click "Info" panel: reads a file's own embedded tags and
//! technical details. If the file has no cover — neither embedded nor a
//! standalone image in its album folder — offers a MusicBrainz/Cover
//! Art Archive lookup to supplement it, behind an explicit button, not
//! automatic: opening this panel is a request to see the file's local
//! info, and shouldn't by itself send anything over the network.
//! Anything fetched online is clearly labelled as such and only ever
//! displayed here unless separately confirmed for writing into the file
//! (see `tag_fill.rs`) — never fed into `library.rs`'s tree structure or
//! sort order either way.

use super::AppState;
use crate::metadata;
use gtk4 as gtk;
use gtk4::gdk;
use gtk4::glib;
use gtk4::prelude::*;
use std::cell::RefCell;
use std::rc::Rc;

pub fn show_for_track(state: &Rc<RefCell<AppState>>, track_key: &crate::library::TrackKey) {
    let lang = state.borrow().language;
    let (path, album_path, artist_name, album_name, track_title, stretch) = {
        let st = state.borrow();
        let Some((artist, album, track)) = st.library.track_at(track_key) else { return };
        let stretch = match track.source {
            crate::library::TrackSource::Cue { start, end } => Some(CueStretch { title: track.title.clone(), start, end }),
            crate::library::TrackSource::File => None,
        };
        (track.path.clone(), album.path.clone(), artist.name.clone(), album.name.clone(), track.title.clone(), stretch)
    };
    // A cue track is one stretch of a file that holds a whole side or
    // disc. Its title is not the file's, and writing it into the file
    // would make every other player show the whole side under one song's
    // name.
    let file_title = match track_key {
        crate::library::TrackKey::File(_) => Some(track_title),
        crate::library::TrackKey::Cue(..) => None,
    };

    let dialog = gtk::Window::builder().title(crate::i18n::tr(lang, "info.title")).default_width(420).default_height(480).modal(false).build();

    let content = gtk::Box::new(gtk::Orientation::Vertical, 8);
    content.set_margin_top(12);
    content.set_margin_bottom(12);
    content.set_margin_start(12);
    content.set_margin_end(12);

    let path_label = gtk::Label::new(Some(&path.to_string_lossy()));
    path_label.set_wrap(true);
    path_label.set_xalign(0.0);
    path_label.add_css_class("dim-label");
    content.append(&path_label);

    let spinner = gtk::Spinner::new();
    spinner.start();
    content.append(&spinner);

    dialog.set_child(Some(&content));
    dialog.present();

    // Discoverer I/O runs off the UI thread and reports back via a
    // channel pumped by the glib main loop, so the window never blocks.
    let (tx, rx) = async_channel::bounded(1);
    let path_for_read = path.clone();
    std::thread::spawn(move || {
        let result = crate::panic_guard::guard(path_for_read.display(), || metadata::read_track_info(&path_for_read)).unwrap_or_else(|| Err(anyhow::anyhow!("reading this file's metadata crashed the reader — the file may be corrupt or use an unsupported feature")));
        let _ = tx.send_blocking(result);
    });

    glib::spawn_future_local(async move {
        if let Ok(result) = rx.recv().await {
            content.remove(&spinner);
            match result {
                Ok(info) => populate(lang, &dialog, &content, &info, &path, &LibraryNames { album_path: &album_path, artist: artist_name.as_deref(), album: album_name.as_deref(), track: file_title.as_deref(), stretch: stretch.as_ref() }),
                Err(e) => {
                    let err_label = gtk::Label::new(Some(&crate::i18n::tr(lang, "info.read_error").replace("{error}", &e.to_string())));
                    err_label.set_wrap(true);
                    content.append(&err_label);
                }
            }
        }
    });
}

/// The names this dialog was opened for, as the library knows them.
///
/// Grouped because they always travel together and are always the
/// folder-derived names — distinct from the file's own embedded tags in
/// [`metadata::TrackInfo`], which may disagree and are preferred for
/// online lookups.
pub(crate) struct LibraryNames<'a> {
    /// The album folder the library files the track under, where its cover is looked for first.
    pub album_path: &'a std::path::Path,
    /// None where the track has no artist or album folder of its own.
    pub artist: Option<&'a str>,
    pub album: Option<&'a str>,
    /// The title the file itself should carry: `None` for a cue track,
    /// whose title belongs to a stretch of the file and not to the file.
    pub track: Option<&'a str>,
    /// For a cue track, the stretch of the file it is.
    pub stretch: Option<&'a CueStretch>,
}

/// A cue track as the panel shows it: its sheet's title and its own
/// length, not the file's — the whole side's name, its forty-five
/// minutes and its lyrics — for every track of it.
pub(crate) struct CueStretch {
    pub title: String,
    pub start: std::time::Duration,
    pub end: Option<std::time::Duration>,
}

fn populate(lang: crate::i18n::Language, window: &gtk::Window, content: &gtk::Box, info: &metadata::TrackInfo, path: &std::path::Path, names: &LibraryNames<'_>) {
    let LibraryNames { album_path, artist: artist_name, album: album_name, track: track_title, stretch } = *names;
    // Prefers the file's own embedded artist/album tags for the online
    // lookup when present — more likely to match MusicBrainz's own
    // naming — falling back to the folder-derived names everything else
    // uses.
    let lookup_artist = info.artist.clone().filter(|s| !s.trim().is_empty()).or_else(|| artist_name.map(str::to_string));
    let lookup_album = info.album.clone().filter(|s| !s.trim().is_empty()).or_else(|| album_name.map(str::to_string));

    // A cover.jpg/folder.png/etc in the album's own folder takes
    // priority over an embedded picture — the same rule used everywhere
    // else this application looks for cover art (see
    // `library::cover_for`).
    let folder_cover = crate::library::cover_for(album_path, path).and_then(|p| std::fs::read(p).ok());
    let display_cover = folder_cover.or_else(|| info.cover.clone());

    if let Some(cover) = &display_cover {
        match load_texture_from_bytes(cover) {
            Ok(texture) => {
                let picture = gtk::Picture::for_paintable(&texture);
                picture.set_size_request(-1, 220);
                picture.set_content_fit(gtk::ContentFit::Contain);
                content.append(&picture);
            }
            Err(e) => eprintln!("cratesound: found a cover image for {} but could not decode it: {e}", path.display()),
        }
    } else {
        // No cover anywhere local — neither embedded nor a folder image
        // — so a search is offered, behind its own explicit button
        // rather than run automatically: opening this dialog is a
        // request to see the file's local info, and shouldn't by itself
        // imply consent to a network lookup. See
        // `build_online_lookup_section`.
        // Asked only of a track with an artist and an album: nobody's release is called "no album".
        if let (Some(artist), Some(album)) = (&lookup_artist, &lookup_album) {
            content.append(&build_online_lookup_section(lang, artist, album));
        }
    }

    let grid = gtk::Grid::new();
    grid.set_row_spacing(4);
    grid.set_column_spacing(12);
    let mut row = 0;

    let mut add_row = |label: &str, value: Option<String>| {
        if let Some(v) = value {
            if v.trim().is_empty() {
                return;
            }
            let key = gtk::Label::new(Some(label));
            key.set_xalign(0.0);
            key.add_css_class("dim-label");
            let val = gtk::Label::new(Some(&v));
            val.set_xalign(0.0);
            val.set_wrap(true);
            grid.attach(&key, 0, row, 1, 1);
            grid.attach(&val, 1, row, 1, 1);
            row += 1;
        }
    };

    let (title, duration) = match stretch {
        Some(cue) => (Some(cue.title.clone()), cue.end.or(info.duration).map(|end| end.saturating_sub(cue.start))),
        None => (info.title.clone(), info.duration),
    };
    add_row(crate::i18n::tr(lang, "info.field_title"), title);
    add_row(crate::i18n::tr(lang, "info.field_artist"), info.artist.clone());
    add_row(crate::i18n::tr(lang, "info.field_album"), info.album.clone());
    add_row(crate::i18n::tr(lang, "info.field_year"), info.date.clone());
    add_row(crate::i18n::tr(lang, "info.field_genre"), info.genre.clone());
    add_row(crate::i18n::tr(lang, "info.field_duration"), duration.map(format_duration));
    add_row(crate::i18n::tr(lang, "info.field_codec"), info.codec.clone());
    add_row(crate::i18n::tr(lang, "info.field_bitrate"), info.bitrate_bps.map(|b| format!("{} kbps", b / 1000)));
    add_row(crate::i18n::tr(lang, "info.field_sample_rate"), info.sample_rate_hz.map(|s| format!("{s} Hz")));
    add_row(crate::i18n::tr(lang, "info.field_bit_depth"), info.bit_depth.map(|d| format!("{d}-bit")));

    content.append(&grid);

    if !info.other.is_empty() {
        let sep = gtk::Separator::new(gtk::Orientation::Horizontal);
        content.append(&sep);
        let other_label = gtk::Label::new(Some(crate::i18n::tr(lang, "info.other_metadata")));
        other_label.set_xalign(0.0);
        other_label.add_css_class("dim-label");
        content.append(&other_label);
        for (k, v) in &info.other {
            let l = gtk::Label::new(Some(&format!("{k}: {v}")));
            l.set_xalign(0.0);
            l.set_wrap(true);
            content.append(&l);
        }
    }

    // Lyrics, when a .lrc sits beside the track. Read from disk only —
    // this panel never fetches lyrics, by design.
    // A `.lrc` beside a cue sheet's image is the whole image's, timed
    // from its start: not this track's words.
    if let Some(lines) = crate::lyrics::load_for(path).filter(|_| stretch.is_none()) {
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        let heading = gtk::Label::new(Some(crate::i18n::tr(lang, "info.lyrics")));
        heading.set_xalign(0.0);
        heading.add_css_class("heading");
        content.append(&heading);

        let note = gtk::Label::new(Some(crate::i18n::tr(lang, "info.lyrics_source")));
        note.set_xalign(0.0);
        note.set_wrap(true);
        note.add_css_class("dim-label");
        note.add_css_class("caption");
        content.append(&note);

        let body = lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n");
        let lyrics_label = gtk::Label::new(Some(&body));
        lyrics_label.set_xalign(0.0);
        lyrics_label.set_wrap(true);
        lyrics_label.set_selectable(true);
        content.append(&lyrics_label);
    }

    let missing_title = track_title.is_some() && info.title.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    let missing_artist = info.artist.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    let missing_album = info.album.as_deref().map(|s| s.trim().is_empty()).unwrap_or(true);
    // Not missing if there's a folder cover either — matches
    // `tag_fill::read_tag_gaps`'s own rule, so this section and the
    // library-wide scan always agree on what counts as missing.
    let missing_cover = display_cover.is_none();
    if missing_title || missing_artist || missing_album || missing_cover {
        content.append(&gtk::Separator::new(gtk::Orientation::Horizontal));
        content.append(&build_tag_fill_section(lang, window, path, album_path, lookup_artist.as_deref(), lookup_album.as_deref(), track_title));
    }
}

/// Shown only when this file's own tags or cover are missing something
/// — offers to write it in directly, from the folder-derived names plus
/// a release date/cover from the same lookup used for the cover art
/// above. The per-track counterpart to the "Complete Tags Automatically" banner shown
/// after scanning a whole folder; both go through
/// `tag_fill::fill_missing_tags`, which never overwrites a tag or
/// embedded picture the file already has.
fn build_tag_fill_section(lang: crate::i18n::Language, window: &gtk::Window, path: &std::path::Path, album_path: &std::path::Path, artist: Option<&str>, album: Option<&str>, title: Option<&str>) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let label = gtk::Label::new(Some(crate::i18n::tr(lang, "info.missing_tags_note")));
    label.set_xalign(0.0);
    label.set_wrap(true);
    label.add_css_class("dim-label");
    section.append(&label);

    // The same always-visible disclosure as the folder-scan banner —
    // writing into the actual audio file also gets its own explicit
    // confirmation dialog below, not just this caption, before anything
    // actually happens; see `super::confirm_write_dialog`.
    let warning = gtk::Label::new(Some(crate::i18n::tr(lang, "tagscan.write_warning")));
    warning.set_xalign(0.0);
    warning.set_wrap(true);
    warning.add_css_class("dim-label");
    warning.add_css_class("caption");
    section.append(&warning);

    let fill_btn = gtk::Button::with_label(crate::i18n::tr(lang, "info.fill_tags_button"));
    fill_btn.set_halign(gtk::Align::Start);
    section.append(&fill_btn);

    let path = path.to_path_buf();
    let album_path = album_path.to_path_buf();
    let artist = artist.map(str::to_string);
    let album = album.map(str::to_string);
    let title = title.map(str::to_string);
    let label_for_click = label.clone();
    let window = window.clone();
    fill_btn.connect_clicked(move |btn| {
        let btn = btn.clone();
        let label_for_click = label_for_click.clone();
        let path = path.clone();
        let album_path = album_path.clone();
        let artist = artist.clone();
        let album = album.clone();
        let title = title.clone();
        super::confirm_write_dialog(Some(&window), lang, &crate::i18n::write_confirm_question(lang, 1), move || {
            // One writer at a time, as for the banner's fill: running
            // beside it, two threads would write one file.
            if super::TAG_FILL_RUNNING.with(|running| running.get()) {
                label_for_click.set_text(crate::i18n::tr(lang, "info.fill_busy"));
                return;
            }
            super::TAG_FILL_RUNNING.with(|running| running.set(true));
            btn.set_sensitive(false);
            label_for_click.set_text(crate::i18n::tr(lang, "info.looking_up"));
            let (tx, rx) = async_channel::bounded(1);
            let path = path.clone();
            let album_path = album_path.clone();
            let artist = artist.clone();
            let album = album.clone();
            let title = title.clone();
            std::thread::spawn(move || {
                let folder_cover = crate::library::cover_for(&album_path, &path).and_then(|p| crate::panic_guard::guard(p.display(), || std::fs::read(&p)).and_then(|r| r.ok()));
                // Online only for a cover the folder does not have, as the
                // banner's fill asks: going online whatever was missing
                // would write the first answer's date into the file.
                let gaps = crate::panic_guard::guard(path.display(), || crate::tag_fill::read_tag_gaps(&path, &album_path)).and_then(|r| r.ok());
                let needs_cover_from_online = gaps.map(|g| g.missing_cover).unwrap_or(true) && folder_cover.is_none();
                let online = match (needs_cover_from_online, &artist, &album) {
                    (true, Some(artist), Some(album)) => crate::panic_guard::guard(format!("{artist} — {album}"), || metadata::fetch_online_release_info(artist, album)).and_then(|r| r.ok()),
                    _ => None,
                };
                let date = online.as_ref().and_then(|i| i.release_date.clone());
                let cover = folder_cover.or_else(|| online.as_ref().and_then(|i| i.cover.clone()));
                let result = crate::panic_guard::guard(path.display(), || crate::tag_fill::fill_missing_tags(&path, title.as_deref(), artist.as_deref(), album.as_deref(), date.as_deref(), cover.as_deref())).unwrap_or_else(|| Err(anyhow::anyhow!("writing tags crashed — the file may be corrupt or use an unsupported feature")));
                let _ = tx.send_blocking(result);
            });
            let btn = btn.clone();
            let label_for_result = label_for_click.clone();
            glib::spawn_future_local(async move {
                let result = rx.recv().await;
                super::TAG_FILL_RUNNING.with(|running| running.set(false));
                match result {
                    Ok(Ok(())) => {
                        label_for_result.set_text(crate::i18n::tr(lang, "info.tags_filled_in"));
                        btn.set_visible(false);
                    }
                    Ok(Err(e)) => {
                        label_for_result.set_text(&crate::i18n::tr(lang, "info.write_error").replace("{error}", &e.to_string()));
                        btn.set_sensitive(true);
                    }
                    Err(_) => {
                        label_for_result.set_text(crate::i18n::tr(lang, "info.internal_error"));
                        btn.set_sensitive(true);
                    }
                }
            });
        });
    });

    section
}

fn format_duration(d: std::time::Duration) -> String {
    super::format_running_time(d.as_secs())
}

/// The section shown in place of a cover when the file has none locally:
/// looks up the album on MusicBrainz (then iTunes as a fallback) and
/// pulls its front cover, plus the date it first came out, when the same
/// lookup has one. The result is only ever displayed here — nothing is
/// written back to the file unless separately confirmed through
/// `build_tag_fill_section`.
fn build_online_lookup_section(lang: crate::i18n::Language, artist: &str, album: &str) -> gtk::Box {
    let section = gtk::Box::new(gtk::Orientation::Vertical, 6);

    let placeholder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    placeholder.set_size_request(-1, 160);
    placeholder.add_css_class("dim-label");
    let placeholder_icon = gtk::Image::from_icon_name("image-missing-symbolic");
    placeholder_icon.set_pixel_size(48);
    placeholder_icon.set_halign(gtk::Align::Center);
    placeholder_icon.set_valign(gtk::Align::Center);
    placeholder_icon.set_hexpand(true);
    placeholder.append(&placeholder_icon);
    section.append(&placeholder);
    // One picture, made once, shown or hidden. Made per search, a second
    // "Search again" would remove the placeholder a second time (a
    // GTK-CRITICAL) and put a second cover on top of the first; a search
    // that then found none would leave the old cover under "no cover
    // found".
    let found_cover = gtk::Picture::new();
    found_cover.set_size_request(-1, 220);
    found_cover.set_content_fit(gtk::ContentFit::Contain);
    found_cover.set_visible(false);
    section.prepend(&found_cover);

    let status = gtk::Label::new(Some(crate::i18n::tr(lang, "info.no_cover_embedded")));
    status.set_xalign(0.0);
    status.add_css_class("dim-label");
    status.set_wrap(true);
    section.append(&status);

    // Deliberately requires this explicit click rather than firing the
    // moment this panel opens — sending the artist/album to an online
    // service is a real network request, and merely opening "Info"
    // (which reads as "show me this file's own local info") shouldn't
    // by itself imply consent to that. One button throughout: its own
    // label changes from "Search…" to "Search again" once a lookup has
    // run.
    let search_btn = gtk::Button::with_label(crate::i18n::tr(lang, "info.search_online_button"));
    search_btn.set_halign(gtk::Align::Start);
    section.append(&search_btn);

    let online_grid = gtk::Grid::new();
    online_grid.set_row_spacing(4);
    online_grid.set_column_spacing(12);
    section.append(&online_grid);

    let run_lookup = {
        let found_cover = found_cover.clone();
        let placeholder = placeholder.clone();
        let status = status.clone();
        let search_btn = search_btn.clone();
        let online_grid = online_grid.clone();
        let artist = artist.to_string();
        let album = album.to_string();
        Rc::new(move || {
            status.set_text(crate::i18n::tr(lang, "info.searching"));
            status.set_visible(true);
            search_btn.set_sensitive(false);
            while let Some(child) = online_grid.first_child() {
                online_grid.remove(&child);
            }

            let (tx, rx) = async_channel::bounded(1);
            let artist = artist.clone();
            let album = album.clone();
            std::thread::spawn(move || {
                let result = crate::panic_guard::guard(format!("{artist} — {album}"), || metadata::fetch_online_release_info(&artist, &album)).unwrap_or_else(|| Err(anyhow::anyhow!("the lookup crashed unexpectedly")));
                let _ = tx.send_blocking(result);
            });

            let found_cover = found_cover.clone();
            let placeholder = placeholder.clone();
            let status = status.clone();
            let search_btn = search_btn.clone();
            let online_grid = online_grid.clone();
            glib::spawn_future_local(async move {
                let outcome = rx.recv().await;
                search_btn.set_sensitive(true);
                search_btn.set_label(crate::i18n::tr(lang, "info.search_again_button"));
                match outcome {
                    Ok(Ok(info)) => {
                        let texture = info.cover.as_deref().and_then(|bytes| load_texture_from_bytes(bytes).map_err(|e| eprintln!("cratesound: fetched a cover image online but could not decode it: {e}")).ok());
                        found_cover.set_paintable(texture.as_ref());
                        found_cover.set_visible(texture.is_some());
                        placeholder.set_visible(texture.is_none());
                        let mut r = 0;
                        let mut add = |label: &str, value: Option<String>| {
                            if let Some(v) = value.filter(|v| !v.trim().is_empty()) {
                                let key = gtk::Label::new(Some(label));
                                key.set_xalign(0.0);
                                key.add_css_class("dim-label");
                                let val = gtk::Label::new(Some(&v));
                                val.set_xalign(0.0);
                                online_grid.attach(&key, 0, r, 1, 1);
                                online_grid.attach(&val, 1, r, 1, 1);
                                r += 1;
                            }
                        };
                        let from = |key: &str| crate::i18n::tr(lang, key).replace("{source}", info.source);
                        add(&from("info.release_date"), info.release_date);
                        if info.cover.is_some() {
                            status.set_text(&from("info.cover_found"));
                        } else if r > 0 {
                            status.set_text(&from("info.no_cover_found_matched"));
                        } else {
                            status.set_text(crate::i18n::tr(lang, "info.matched_no_details"));
                        }
                    }
                    Ok(Err(e)) => {
                        status.set_text(&crate::i18n::tr(lang, "info.no_match").replace("{error}", &e.to_string()));
                    }
                    Err(_) => {
                        status.set_text(crate::i18n::tr(lang, "info.internal_error_lookup"));
                    }
                }
            });
        })
    };

    search_btn.connect_clicked(move |_| run_lookup());

    section
}

/// The Info panel shows the cover at 220 pixels tall, larger than
/// anywhere else, so it decodes to a correspondingly larger limit —
/// still a fraction of a full sleeve scan.
const INFO_COVER_PIXELS: i32 = 512;

fn load_texture_from_bytes(bytes: &[u8]) -> Result<gdk::Texture, glib::Error> {
    super::decode_cover(bytes, INFO_COVER_PIXELS)
}
