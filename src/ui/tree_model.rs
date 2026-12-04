//! Builds the GTK4 tree view for the library. Artist and Album rows
//! appear once each as group headers; track rows show only the track
//! title. Backed by a `gtk::TreeListModel` over a `gio::ListStore` of
//! `glib::BoxedAnyObject<Node>` — this avoids writing a full GObject
//! subclass just to carry a small Rust enum around.

use super::AppState;
use crate::library::{Library, TrackKey};
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

/// Identifies what a tree row stands for.
///
/// Rows carry *stable identities* — directory paths and [`TrackKey`]s —
/// rather than positions in `library.artists[..].albums[..].tracks[..]`.
///
/// Positions would be wrong: `Library::rescan` rebuilds those vectors
/// wholesale on every filesystem-watcher event (polled every 700 ms),
/// every exclusion and every root added. A positional row identity
/// captured before a rescan and acted on after it would address a
/// *different* track. With every lookup through `.get()`, this would
/// never panic — Play, Enqueue and Remove from Library would simply,
/// silently operate on the wrong item, which is harder to notice and
/// harder to diagnose than a crash.
///
/// Resolve one with [`Library::artist_at`], [`Library::album_at`] or
/// [`Library::track_at`]. A stale identity now resolves to `None` and
/// the action does nothing, instead of hitting the wrong track.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum NodeKind {
    Artist(PathBuf),
    Album(PathBuf),
    Track(TrackKey),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub label: String,
}

pub fn node_from_row(row: &gtk::TreeListRow) -> Option<Node> {
    let item = row.item()?;
    let boxed = item.downcast_ref::<glib::BoxedAnyObject>()?;
    let node: std::cell::Ref<Node> = boxed.borrow();
    Some(node.clone())
}

/// Encodes a node as a small string payload for internal drag-and-drop
/// (a tree row dragged into the Queue). Deliberately not a custom
/// GObject/GType — a plain string is enough, and avoids GObject
/// subclassing just to move three integers across a drag operation.
pub fn encode_node(kind: &NodeKind) -> String {
    match kind {
        NodeKind::Artist(path) => format!("cratesound-node:artist:{}", path.to_string_lossy()),
        NodeKind::Album(path) => format!("cratesound-node:album:{}", path.to_string_lossy()),
        NodeKind::Track(TrackKey::File(path)) => format!("cratesound-node:track:{}", path.to_string_lossy()),
        NodeKind::Track(TrackKey::Cue(path, start_ms)) => format!("cratesound-node:cue:{start_ms}:{}", path.to_string_lossy()),
    }
}

/// The inverse of [`encode_node`].
///
/// Splitting is limited so that a path containing `:` survives intact.
/// A path that is not valid UTF-8 does not round-trip — `to_string_lossy`
/// replaces the invalid bytes — and will simply fail to resolve, so the
/// drop does nothing rather than landing on the wrong track.
pub fn decode_node(s: &str) -> Option<NodeKind> {
    let body = s.strip_prefix("cratesound-node:")?;
    let (tag, rest) = body.split_once(':')?;
    match tag {
        "artist" => Some(NodeKind::Artist(PathBuf::from(rest))),
        "album" => Some(NodeKind::Album(PathBuf::from(rest))),
        "track" => Some(NodeKind::Track(TrackKey::File(PathBuf::from(rest)))),
        "cue" => {
            let (start_ms, path) = rest.split_once(':')?;
            Some(NodeKind::Track(TrackKey::Cue(PathBuf::from(path), start_ms.parse().ok()?)))
        }
        _ => None,
    }
}

#[cfg(test)]
mod dnd_tests {
    use super::*;

    #[test]
    fn node_encode_decode_roundtrips() {
        let cases = [
            NodeKind::Artist(PathBuf::from("/music/Boards of Canada")),
            NodeKind::Album(PathBuf::from("/music/Boards of Canada/Geogaddi")),
            NodeKind::Track(TrackKey::File(PathBuf::from("/music/Boards of Canada/Geogaddi/01 Ready Lets Go.flac"))),
            NodeKind::Track(TrackKey::Cue(PathBuf::from("/music/Live Set/set.flac"), 180_500)),
            // A path containing the separator must survive intact.
            NodeKind::Album(PathBuf::from("/music/Artist/Album: The Sequel")),
        ];
        for kind in cases {
            let encoded = encode_node(&kind);
            assert_eq!(decode_node(&encoded), Some(kind.clone()), "round trip failed for {kind:?}");
        }
    }

    #[test]
    fn decode_rejects_garbage() {
        assert_eq!(decode_node("not a node"), None);
        assert_eq!(decode_node("cratesound-node:bogus:abc"), None);
        assert_eq!(decode_node("cratesound-node:cue:notanumber:/x.flac"), None);
        assert_eq!(decode_node("cratesound-node:track"), None); // no payload at all
        assert_eq!(decode_node("cratesound-node:cue:500"), None); // start offset but no path
        // Not garbage under the new encoding: a track path may contain
        // colons, and everything after the tag is taken as the path.
        assert_eq!(decode_node("cratesound-node:track:1:2"), Some(NodeKind::Track(TrackKey::File(PathBuf::from("1:2")))));
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;
    use crate::library::{Album, Artist, Track, TrackSource};
    use std::path::PathBuf;

    fn track(title: &str) -> Track {
        Track { path: PathBuf::from(format!("/music/{title}.flac")), title: title.to_string(), source: TrackSource::File }
    }

    fn sample_artist() -> Artist {
        Artist {
            name: Some("Boards of Canada".to_string()),
            path: PathBuf::from("/music/Boards of Canada"),
            albums: vec![Album { name: Some("Geogaddi".to_string()), path: PathBuf::from("/music/Boards of Canada/Geogaddi"), tracks: vec![track("Gyroscope"), track("Music Is Math")] }],
        }
    }

    #[test]
    fn empty_query_matches_everything() {
        assert!(artist_matches(&sample_artist(), ""));
    }

    #[test]
    fn matches_by_artist_name_case_insensitively() {
        assert!(artist_matches(&sample_artist(), "boards"));
        assert!(artist_matches(&sample_artist(), "BOARDS OF CANADA"));
    }

    #[test]
    fn matches_by_album_name_even_when_artist_name_does_not_match() {
        assert!(artist_matches(&sample_artist(), "geogaddi"));
    }

    #[test]
    fn matches_by_track_title_even_when_neither_artist_nor_album_name_matches() {
        assert!(artist_matches(&sample_artist(), "gyroscope"));
    }

    #[test]
    fn non_matching_query_excludes_the_artist() {
        assert!(!artist_matches(&sample_artist(), "pink floyd"));
    }
}

/// The side of an album row's cover, in pixels.
const ALBUM_THUMBNAIL_SIDE: i32 = 52;

/// The size album artwork is decoded to for a tree row, in pixels. The
/// row draws it at `ALBUM_THUMBNAIL_SIDE`; twice that leaves the picture sharp on a
/// high-DPI screen and is still nothing to hold on to.
const THUMBNAIL_PIXELS: i32 = 2 * ALBUM_THUMBNAIL_SIDE;

fn decode_thumbnail(bytes: &[u8]) -> Result<gtk::gdk::Texture, glib::Error> {
    super::decode_cover(bytes, THUMBNAIL_PIXELS)
}

/// Shows — and, on first sight, requests — an album's cover thumbnail.
/// The representative track is always the album's first, in the same
/// natural-sort/cue order the tree itself uses: an embedded cover is
/// normally identical across every track of a release, so reading just
/// one is enough, keeping this to one background job per album rather
/// than one per track.
fn bind_album_thumbnail(state: &Rc<RefCell<AppState>>, thumbnail: &gtk::Picture, album_path: &std::path::Path) {
    // Hidden first, whatever happens next. Rows are recycled as the
    // list scrolls, so this Picture may still be holding the artwork of
    // whatever album it displayed a moment ago — and two of the paths
    // below return without setting anything, which left that previous
    // album's cover sitting on a row that is not its own.
    thumbnail.set_visible(false);

    // Decoded once per album and kept (see `AppState::cover_textures`).
    // A row binds every time it scrolls into view, and decoding a
    // sleeve scan on each of those passes is the single most expensive
    // thing this list could do per row.
    if let Some(known) = state.borrow().cover_textures.get(album_path) {
        if let Some(texture) = known {
            thumbnail.set_paintable(Some(texture));
            thumbnail.set_visible(true);
        }
        return;
    }

    let decoded = {
        let st = state.borrow();
        let Some((_, album)) = st.library.album_at(album_path) else { return };
        let Some(first_track) = album.tracks.first() else { return };

        match st.cover_cache.get(&album.path) {
            Some(Some(bytes)) => match decode_thumbnail(&bytes) {
                Ok(texture) => Some(texture),
                Err(e) => {
                    // The cover file was found and read successfully —
                    // this is a decode failure specifically (an
                    // unsupported encoding variant, or a genuinely
                    // corrupt file), worth surfacing rather than
                    // silently looking identical to "no cover exists at
                    // all". Remembered as "no cover" all the same:
                    // retrying the same bytes on every bind would fail
                    // the same way and print this on every scroll.
                    eprintln!("cratesound: found a cover image for {} but could not decode it: {e}", album.path.display());
                    None
                }
            },
            Some(None) => None, // resolved: genuinely no cover
            None => {
                // Not resolved yet. Nothing is remembered, so the next
                // bind — after the lookup lands — asks again.
                st.cover_cache.request(album.path.clone(), first_track.path.clone());
                return;
            }
        }
    };

    if let Some(texture) = &decoded {
        thumbnail.set_paintable(Some(texture));
        thumbnail.set_visible(true);
    }
    let mut st = state.borrow_mut();
    st.cover_textures.insert(album_path.to_path_buf(), decoded);
    // The decoded texture is the copy that gets used; the bytes it came
    // from are a second copy of the same picture, and the cache has no
    // other reader for them.
    st.cover_cache.release_bytes(album_path);
}

/// Duration text for a track row: the cached value if known, formatted
/// as `m:ss`; otherwise triggers a background lookup (see
/// `duration_cache.rs`) and returns an empty string for now — the
/// `rebind_visible` refresh in `ui/mod.rs` picks up the result once it
/// resolves. A cue track with a known end boundary skips the background
/// lookup entirely: its duration is exact arithmetic (end minus start)
/// from the sheet itself, available instantly.
fn track_duration_text(state: &Rc<RefCell<AppState>>, track_key: &TrackKey) -> String {
    let st = state.borrow();
    let Some((_, _, track)) = st.library.track_at(track_key) else { return String::new() };

    if let crate::library::TrackSource::Cue { start, end: Some(end) } = track.source {
        return format_mmss(end.saturating_sub(start));
    }

    let key = track.key();
    if let Some(d) = st.duration_cache.get(&key) {
        format_mmss(d)
    } else {
        let offset = match track.source {
            crate::library::TrackSource::Cue { start, .. } => start,
            crate::library::TrackSource::File => std::time::Duration::ZERO,
        };
        st.duration_cache.request(key, track.path.clone(), offset);
        String::new()
    }
}

fn format_mmss(d: std::time::Duration) -> String {
    super::format_running_time(d.as_secs())
}

/// Search matching for the library tree: a query matches an artist by
/// its own name, or by any album/track underneath it matching. Once an
/// artist is included as a match, its full discography still shows
/// underneath it unfiltered when expanded — search finds the right
/// artist quickly, it doesn't prune every level of the tree beneath it.
/// Case-insensitive regardless of the query's own casing: it is
/// lowercased once here, and not again for every name it is held
/// against, which on a keystroke would be once per track in the library.
fn artist_matches(artist: &crate::library::Artist, query: &str) -> bool {
    let query = query.to_lowercase();
    let has = |name: &str| name.to_lowercase().contains(&query);
    query.is_empty() || artist.name.as_deref().is_some_and(has) || artist.albums.iter().any(|album| album.name.as_deref().is_some_and(has) || album.tracks.iter().any(|t| has(&t.title)))
}

/// The top-level artist rows, filtered by the current search.
fn artist_nodes(library: &Library, search_query: &str, lang: crate::i18n::Language) -> Vec<Node> {
    library
        .artists
        .iter()
        .filter(|artist| artist_matches(artist, search_query))
        .map(|artist| Node { kind: NodeKind::Artist(artist.path.clone()), label: artist.name.clone().unwrap_or_else(|| crate::i18n::tr(lang, "library.no_artist").to_string()) })
        .collect()
}

fn track_nodes(album: &crate::library::Album) -> Vec<Node> {
    album.tracks.iter().map(|track| Node { kind: NodeKind::Track(track.key()), label: track.title.clone() }).collect()
}

/// The rows that belong directly under `kind`, as the library stands
/// right now. `None` means there is nothing to expand: a track row, or
/// an identity the library no longer has.
///
/// Kept as a plain function over the library rather than inline in the
/// tree model's expand callback, because it is needed twice — once when
/// a row is first expanded, and again on every refresh, to notice that
/// what it produced last time is out of date.
fn child_nodes(library: &Library, tidy_display_names: bool, lang: crate::i18n::Language, kind: &NodeKind) -> Option<Vec<Node>> {
    match kind {
        NodeKind::Artist(artist_path) => {
            let artist = library.artist_at(artist_path)?;
            if artist.albums.len() == 1 && artist.albums[0].name.is_none() {
                // The only group this artist has is the loose tracks, which have no album: they are
                // listed straight under the artist, a lone "Unknown Album" row next to real albums elsewhere
                // reading as a mistake. The track rows carry their own keys, so nothing is lost.
                Some(track_nodes(&artist.albums[0]))
            } else {
                Some(
                    artist
                        .albums
                        .iter()
                        .map(|album| {
                            // Display-only tidying: the folder on disk
                            // is untouched, so a mistake here costs
                            // nothing more than one oddly-shown line.
                            let label = match &album.name {
                                Some(name) if tidy_display_names => crate::naming::tidy(name),
                                Some(name) => name.clone(),
                                None => crate::i18n::tr(lang, "library.no_album").to_string(),
                            };
                            Node { kind: NodeKind::Album(album.path.clone()), label }
                        })
                        .collect(),
                )
            }
        }
        NodeKind::Album(album_path) => {
            let (_, album) = library.album_at(album_path)?;
            Some(track_nodes(album))
        }
        NodeKind::Track(..) => None,
    }
}

/// What a row list is, for comparison purposes: each row's identity and
/// the text it shows. Two lists that summarise the same way need no
/// update, and updating a list of rows is what costs the tree its
/// expanded state.
fn summarize(nodes: &[Node]) -> Vec<(NodeKind, String)> {
    nodes.iter().map(|n| (n.kind.clone(), n.label.clone())).collect()
}

fn summarize_store(store: &gio::ListStore) -> Vec<(NodeKind, String)> {
    store
        .iter::<glib::Object>()
        .flatten()
        .filter_map(|o| o.downcast::<glib::BoxedAnyObject>().ok())
        .map(|b| {
            let n: std::cell::Ref<Node> = b.borrow();
            (n.kind.clone(), n.label.clone())
        })
        .collect()
}

fn objects_for(nodes: &[Node]) -> Vec<glib::Object> {
    nodes.iter().map(|n| glib::Object::from(glib::BoxedAnyObject::new(n.clone()))).collect()
}

/// The child row lists handed to `TreeListModel`, kept and reused per
/// identity instead of being rebuilt each time a row is expanded.
///
/// This exists so a refresh can reach inside an expanded row. GTK asks
/// for a row's children exactly once, when it is first expanded, and
/// holds on to whatever model comes back — it never asks again, so a
/// model built once and thrown away goes stale the moment the library
/// changes underneath it. Holding the same `ListStore` per identity
/// means a refresh can update its contents in place, and GTK shows the
/// change.
type ChildStores = Rc<RefCell<HashMap<NodeKind, gio::ListStore>>>;

/// A no-argument callback shared between the tree and its callers.
pub type RefreshFn = Rc<dyn Fn()>;

/// What [`build_tree_view`] hands back: the view itself, its selection
/// model, a full-rebuild callback, and a rebind-only callback.
pub type TreeViewParts = (gtk::ListView, gtk::MultiSelection, RefreshFn, RefreshFn);

/// Returns `(list_view, selection_model, refresh_fn, rebind_visible_fn)`.
/// Call `refresh_fn` whenever `state.library` structurally changes on
/// disk — it rebuilds the tree model itself, carefully preserving
/// expand state where possible (see its own comment). Call
/// `rebind_visible_fn` for non-structural updates that only change what
/// a row displays, such as a background duration lookup resolving.
pub fn build_tree_view(state: Rc<RefCell<AppState>>) -> TreeViewParts {
    let root_store = gio::ListStore::new::<glib::BoxedAnyObject>();
    {
        let st = state.borrow();
        root_store.splice(0, 0, &objects_for(&artist_nodes(&st.library, &st.search_query, st.language)));
    }

    // One store per expandable identity, reused for the whole session —
    // see `ChildStores`.
    let child_stores: ChildStores = Rc::new(RefCell::new(HashMap::new()));

    // Built early so both the factory (context menu, Ctrl+A, Delete)
    // and the returned value can use the exact same instance.
    //
    // Rewrites a row list only when that list actually changed. GTK
    // tracks each row's expanded/collapsed state against the specific
    // GObject instance at that position, so splicing in fresh
    // `BoxedAnyObject`s unconditionally — even ones identical to what
    // is already there — makes GTK treat every row as brand new and
    // collapses the tree. This runs on a 700 ms timer, so doing that
    // unconditionally would collapse the tree under the user while
    // they browse.
    //
    // Comparing *only the list of artist names* is not enough. Anything
    // that changes inside an artist — a track removed, a file deleted on
    // disk, an album appearing — leaves that list identical, so the
    // refresh would return having done nothing, and the expanded rows
    // would go on showing what the library no longer has, the header's
    // own track count dropping while the row for the removed track stays
    // on screen. Every level is compared, and only the levels that
    // changed are rewritten, so an edit inside one album costs that
    // album its expansion and nothing else its own.
    let refresh: Rc<dyn Fn()> = {
        let root_store = root_store.clone();
        let child_stores = child_stores.clone();
        let state = state.clone();
        Rc::new(move || {
            // Worked out first, applied afterwards. A splice makes GTK
            // ask for rows, which re-enters the expand callback below,
            // which borrows both `state` and `child_stores` — so
            // neither may still be borrowed here when the splices run.
            let (root_update, child_updates, vanished) = {
                let st = state.borrow();
                // The same search filter the splice itself applies:
                // comparing against the unfiltered library would see
                // "nothing changed" on every keystroke and skip the
                // update before the filter ever took effect.
                let fresh_roots = artist_nodes(&st.library, &st.search_query, st.language);
                let root_update = (summarize_store(&root_store) != summarize(&fresh_roots)).then_some(fresh_roots);

                let mut child_updates: Vec<(gio::ListStore, Vec<Node>)> = Vec::new();
                let mut vanished: Vec<NodeKind> = Vec::new();
                for (kind, store) in child_stores.borrow().iter() {
                    match child_nodes(&st.library, st.tidy_display_names, st.language, kind) {
                        Some(fresh) => {
                            if summarize_store(store) != summarize(&fresh) {
                                child_updates.push((store.clone(), fresh));
                            }
                        }
                        // The artist or album itself is gone from the
                        // library; its rows go with it, and keeping the
                        // store would just be a leak.
                        None => vanished.push(kind.clone()),
                    }
                }
                (root_update, child_updates, vanished)
            };

            if !vanished.is_empty() {
                let mut stores = child_stores.borrow_mut();
                for kind in vanished {
                    stores.remove(&kind);
                }
            }
            // Children before the root: rewriting the root replaces the
            // artist rows wholesale, and any child list that also
            // needed updating is reached through them.
            for (store, nodes) in child_updates {
                store.splice(0, store.n_items(), &objects_for(&nodes));
            }
            if let Some(nodes) = root_update {
                root_store.splice(0, root_store.n_items(), &objects_for(&nodes));
            }
        })
    };

    let state_for_expand = state.clone();
    let child_stores_for_expand = child_stores.clone();
    let tree_model = gtk::TreeListModel::new(root_store, false, false, move |item| {
        let boxed = item.downcast_ref::<glib::BoxedAnyObject>()?;
        let kind = {
            let node: std::cell::Ref<Node> = boxed.borrow();
            node.kind.clone()
        };
        // Already known: hand back the same store, which `refresh` has
        // been keeping current all along. Building a fresh one here
        // instead would drop this row's children back to whatever the
        // library said at this instant — right today, stale tomorrow.
        if let Some(existing) = child_stores_for_expand.borrow().get(&kind).cloned() {
            return Some(existing.upcast::<gio::ListModel>());
        }
        let nodes = {
            let st = state_for_expand.borrow();
            child_nodes(&st.library, st.tidy_display_names, st.language, &kind)?
        };
        let store = gio::ListStore::new::<glib::BoxedAnyObject>();
        store.splice(0, 0, &objects_for(&nodes));
        child_stores_for_expand.borrow_mut().insert(kind, store.clone());
        Some(store.upcast::<gio::ListModel>())
    });

    // A MultiSelection, not a SingleSelection, so Ctrl+A, Ctrl-click,
    // and Shift-click all work — both the Delete key and the context
    // menu's "Remove from Library" action rely on being able to act on
    // more than one row at a time.
    let selection_model = gtk::MultiSelection::new(Some(tree_model.clone()));

    let factory = gtk::SignalListItemFactory::new();

    // One popover, reused for every row, parented once to the list view
    // itself and repositioned per click.
    let popover = gtk::PopoverMenu::builder().has_arrow(false).build();

    factory.connect_setup(glib::clone!(@strong state, @strong popover, @strong selection_model, @strong refresh => move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
        let expander = gtk::TreeExpander::new();
        let row_box = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        // An album row's cover; an artist row and a track row have none.
        let thumbnail = gtk::Picture::new();
        thumbnail.set_content_fit(gtk::ContentFit::Cover);
        thumbnail.set_valign(gtk::Align::Center);
        thumbnail.set_size_request(ALBUM_THUMBNAIL_SIDE, ALBUM_THUMBNAIL_SIDE);
        thumbnail.add_css_class("tree-thumbnail");
        thumbnail.set_visible(false);
        // The name, and under it in grey what is in it: an artist's
        // albums and tracks, an album's year and tracks. A track has
        // only its name.
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        let detail = gtk::Label::new(None);
        detail.set_xalign(0.0);
        detail.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        detail.add_css_class("dim-label");
        detail.add_css_class("row-detail");
        text.append(&label);
        text.append(&detail);
        let duration_label = gtk::Label::new(None);
        duration_label.set_xalign(1.0);
        duration_label.set_valign(gtk::Align::Center);
        duration_label.add_css_class("dim-label");
        duration_label.add_css_class("numeric");
        row_box.append(&thumbnail);
        row_box.append(&text);
        row_box.append(&duration_label);
        expander.set_child(Some(&row_box));
        list_item.set_child(Some(&expander));

        // The right-click context menu, scoped to this specific row
        // widget. Because `expander` is recycled by GTK as the list
        // scrolls, `list_item.item()` is read at the moment the gesture
        // actually fires rather than captured up front — that always
        // reflects whatever this row widget currently displays.
        let gesture = gtk::GestureClick::new();
        gesture.set_button(3);
        gesture.connect_pressed(glib::clone!(@strong state, @strong popover, @strong selection_model, @strong refresh, @weak list_item, @weak expander => move |_gesture, _n, x, y| {
            let Some(row) = list_item.item().and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) else { return };
            let Some(node) = node_from_row(&row) else { return };
            let position = list_item.position();

            // Right-clicking a row that's already part of a larger
            // selection acts on the whole selection, the standard
            // file-manager convention; otherwise it selects just this
            // row.
            let nodes = if selection_model.is_selected(position) && selection_model.selection().size() > 1 {
                selected_nodes(&selection_model)
            } else {
                selection_model.select_item(position, true);
                vec![node]
            };
            show_context_menu(&popover, &expander, x, y, &state, &nodes, &refresh);
        }));
        expander.add_controller(gesture);

        // **Two clicks on an album's own picture play it.**
        //
        // **On the picture and not on the row**, and that is the distinction
        // rather than an accident: a double click anywhere in the tree already
        // means *open this*, and giving it a second meaning would make opening
        // an album a coin toss. The cover is a thing of its own, it is drawn
        // only for albums, and nothing else on the window uses it.
        //
        // Read at the moment the gesture fires, like the menu above it, because
        // GTK hands this same widget to another row as the list scrolls.
        let on_the_cover = gtk::GestureClick::new();
        on_the_cover.set_button(1);
        on_the_cover.connect_pressed(glib::clone!(@strong state, @weak list_item => move |_g, presses, _x, _y| {
            if presses < 2 { return }
            let Some(row) = list_item.item().and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) else { return };
            let Some(node) = node_from_row(&row) else { return };
            if matches!(node.kind, NodeKind::Album(_)) {
                super::controls::play_nodes(&state, &[node]);
            }
        }));
        thumbnail.add_controller(on_the_cover);

        // Any row — artist, album, or track — can be dragged out and
        // dropped on the Queue panel to enqueue it. Same "row → indices"
        // lookup pattern as the context menu above, so a recycled row
        // always reports its current content.
        let drag_source = gtk::DragSource::new();
        drag_source.set_actions(gdk::DragAction::COPY);
        drag_source.connect_prepare(glib::clone!(@weak list_item => @default-return None, move |_src, _x, _y| {
            let row = list_item.item().and_then(|i| i.downcast::<gtk::TreeListRow>().ok())?;
            let node = node_from_row(&row)?;
            let payload = encode_node(&node.kind);
            Some(gdk::ContentProvider::for_value(&payload.to_value()))
        }));
        expander.add_controller(drag_source);
    }));

    let state_for_bind = state.clone();
    factory.connect_bind(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(row) = list_item.item().and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) else { return };
        let expander = list_item.child().and_then(|w| w.downcast::<gtk::TreeExpander>().ok()).unwrap();
        expander.set_list_row(Some(&row));

        let Some(node) = node_from_row(&row) else { return };
        let row_box = expander.child().and_then(|w| w.downcast::<gtk::Box>().ok()).unwrap();
        // This walks the exact widget tree built in `connect_setup`
        // above — thumbnail, then the text column (label over detail),
        // then duration_label, by sibling order — and must stay in sync
        // with it: changing that structure in one place without updating
        // this walk turns these `.unwrap()` calls into a panic the next
        // time a row binds, which is immediately, and constantly, as the
        // list scrolls.
        let thumbnail = row_box.first_child().and_then(|w| w.downcast::<gtk::Picture>().ok()).unwrap();
        let text = thumbnail.next_sibling().and_then(|w| w.downcast::<gtk::Box>().ok()).unwrap();
        let label = text.first_child().and_then(|w| w.downcast::<gtk::Label>().ok()).unwrap();
        let detail = label.next_sibling().and_then(|w| w.downcast::<gtk::Label>().ok()).unwrap();
        let duration_label = text.next_sibling().and_then(|w| w.downcast::<gtk::Label>().ok()).unwrap();
        // Long names are ellipsized to keep the column width stable;
        // the tooltip keeps the full text reachable.
        label.set_tooltip_text(Some(&node.label));
        label.set_text(&node.label);
        // The grey line: an artist's albums and tracks, an album's year
        // and tracks; none for a track. Read from the library at each
        // bind rather than kept in the row: a row whose kept text changes
        // is a new row to the tree, and a new row is a closed one, so a
        // track added or removed would close the artist around it.
        let line = {
            let st = state_for_bind.borrow();
            match &node.kind {
                NodeKind::Artist(artist_path) => st.library.artist_at(artist_path).map(|artist| crate::i18n::artist_detail(st.language, artist.album_count(), artist.track_count())),
                NodeKind::Album(album_path) => st.library.album_at(album_path).map(|(_, album)| crate::i18n::album_detail(st.language, album.name.as_deref().and_then(crate::naming::any_year), album.tracks.len())),
                NodeKind::Track(_) => None,
            }
        };
        detail.set_text(line.as_deref().unwrap_or_default());
        detail.set_visible(line.is_some());
        // Where the playing track is, the artist and the album holding it
        // are in its colour too, so the way to it shows from the top of
        // a collapsed tree. The artist is the one the library files the
        // playing album under, not one found by the folders' nesting: the
        // loose files' artist has the library's root for its folder, and
        // every album lies under that.
        let holds_the_playing = {
            let st = state_for_bind.borrow();
            st.player.current_item().is_some_and(|current| match &node.kind {
                NodeKind::Artist(artist_path) => st.library.album_at(&current.album_path).is_some_and(|(artist, _)| artist.path == *artist_path),
                NodeKind::Album(album_path) => current.album_path == *album_path,
                NodeKind::Track(track_key) => super::controls::key_of(&current) == *track_key,
            })
        };
        // Rows are recycled, so everything below is set on every bind.
        super::set_class(&label, "now-playing-row", holds_the_playing);
        super::set_class(&label, "artist-name", matches!(node.kind, NodeKind::Artist(_)));
        // Breathing room above each artist, set on the whole row so the
        // expander arrow moves with the text.
        expander.set_margin_top(match node.kind {
            NodeKind::Artist(_) => 6,
            NodeKind::Album(_) => 2,
            NodeKind::Track(_) => 0,
        });
        match &node.kind {
            NodeKind::Album(album_path) => bind_album_thumbnail(&state_for_bind, &thumbnail, album_path),
            _ => thumbnail.set_visible(false),
        }
        duration_label.set_text(&match &node.kind {
            NodeKind::Track(track_key) => track_duration_text(&state_for_bind, track_key),
            _ => String::new(),
        });
    });

    let list_view = gtk::ListView::new(Some(selection_model.clone()), Some(factory.clone()));
    list_view.set_single_click_activate(false);
    popover.set_parent(&list_view);

    // A second, narrower refresh: re-runs `connect_bind` for every
    // currently visible row (picking up, say, a newly resolved
    // background duration) without touching the tree model at all, so
    // expanded/collapsed state — which `TreeListModel` tracks
    // independently of the factory — is completely unaffected.
    // Detaching and reattaching the same factory instance is enough to
    // make GTK rebuild the visible row widgets from scratch.
    let rebind_visible: Rc<dyn Fn()> = {
        let list_view = list_view.clone();
        let factory = factory.clone();
        Rc::new(move || {
            list_view.set_factory(None::<&gtk::ListItemFactory>);
            list_view.set_factory(Some(&factory));
        })
    };

    (list_view, selection_model, refresh, rebind_visible)
}

/// All currently selected nodes, in model order.
pub fn selected_nodes(model: &gtk::MultiSelection) -> Vec<Node> {
    let mut out = Vec::new();
    let n = model.n_items();
    for pos in 0..n {
        if model.is_selected(pos) {
            if let Some(row) = model.item(pos).and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) {
                if let Some(node) = node_from_row(&row) {
                    out.push(node);
                }
            }
        }
    }
    out
}

/// Removes the tracks behind `nodes` from the library view only — never
/// touches disk, files stay exactly where they are; see
/// `Library::exclude_keys`. Confirms first, with a "Don't ask again"
/// option persisted across sessions, unless the user already opted out.
pub fn remove_from_library(parent: &(impl IsA<gtk::Widget> + Clone), state: Rc<RefCell<AppState>>, nodes: Vec<Node>, refresh: Rc<dyn Fn()>) {
    if nodes.is_empty() {
        return;
    }
    let keys = resolve_keys(&state, &nodes);
    if keys.is_empty() {
        return;
    }

    if state.borrow().skip_delete_confirmation {
        state.borrow_mut().forget_tracks(keys);
        refresh();
        return;
    }
    let lang = state.borrow().language;

    let message = crate::i18n::remove_confirm_message(lang, keys.len());
    let window = parent.as_ref().root().and_then(|r| r.downcast::<gtk::Window>().ok());

    let dialog = gtk::Window::builder().title(crate::i18n::tr(lang, "delete.title")).modal(true).resizable(false).build();
    if let Some(w) = &window {
        dialog.set_transient_for(Some(w));
    }

    let content = gtk::Box::new(gtk::Orientation::Vertical, 12);
    content.set_margin_top(16);
    content.set_margin_bottom(16);
    content.set_margin_start(16);
    content.set_margin_end(16);

    let label = gtk::Label::new(Some(&message));
    label.set_wrap(true);
    label.set_xalign(0.0);
    content.append(&label);

    let dont_ask = gtk::CheckButton::with_label(crate::i18n::tr(lang, "delete.dont_ask_again"));
    content.append(&dont_ask);

    let button_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    button_row.set_halign(gtk::Align::End);
    button_row.set_margin_top(4);
    let cancel_btn = gtk::Button::with_label(crate::i18n::tr(lang, "delete.cancel"));
    let remove_btn = gtk::Button::with_label(crate::i18n::tr(lang, "delete.remove"));
    remove_btn.add_css_class("destructive-action");
    button_row.append(&cancel_btn);
    button_row.append(&remove_btn);
    content.append(&button_row);

    dialog.set_child(Some(&content));

    {
        let dialog = dialog.clone();
        cancel_btn.connect_clicked(move |_| dialog.close());
    }
    {
        let dialog = dialog.clone();
        let state = state.clone();
        remove_btn.connect_clicked(move |_| {
            if dont_ask.is_active() {
                state.borrow_mut().skip_delete_confirmation = true;
            }
            state.borrow_mut().forget_tracks(keys.clone());
            refresh();
            dialog.close();
        });
    }

    dialog.present();
}

fn resolve_keys(state: &Rc<RefCell<AppState>>, nodes: &[Node]) -> Vec<crate::library::TrackKey> {
    let st = state.borrow();
    let mut keys = Vec::new();
    for node in nodes {
        match &node.kind {
            NodeKind::Artist(path) => {
                if let Some(artist) = st.library.artist_at(path) {
                    keys.extend(artist.albums.iter().flat_map(|al| al.tracks.iter()).map(|t| t.key()));
                }
            }
            NodeKind::Album(path) => {
                if let Some((_, album)) = st.library.album_at(path) {
                    keys.extend(album.tracks.iter().map(|t| t.key()));
                }
            }
            NodeKind::Track(key) => {
                // Resolved rather than used directly, so a row whose
                // track has since disappeared from the library
                // contributes nothing instead of a key that matches
                // nothing.
                if st.library.track_at(key).is_some() {
                    keys.push(key.clone());
                }
            }
        }
    }
    // Once each: an artist selected with its own albums named every
    // track twice, and the confirmation counted them twice.
    let mut seen = std::collections::HashSet::new();
    keys.retain(|key| seen.insert(key.clone()));
    keys
}

fn show_context_menu(popover: &gtk::PopoverMenu, row_widget: &(impl IsA<gtk::Widget> + Clone), x: f64, y: f64, state: &Rc<RefCell<AppState>>, nodes: &[Node], refresh: &Rc<dyn Fn()>) {
    let lang = state.borrow().language;
    let menu = gio::Menu::new();
    menu.append(Some(crate::i18n::tr(lang, "menu.play")), Some("track.play"));
    menu.append(Some(crate::i18n::tr(lang, "menu.add_to_queue")), Some("track.enqueue"));
    if nodes.iter().any(|n| matches!(n.kind, NodeKind::Artist(_) | NodeKind::Album(..))) {
        menu.append(Some(crate::i18n::tr(lang, "menu.shuffle_play")), Some("track.shuffle_play"));
    }
    if nodes.len() == 1 && matches!(nodes[0].kind, NodeKind::Track(..)) {
        menu.append(Some(crate::i18n::tr(lang, "menu.info")), Some("track.info"));
    }
    menu.append(Some(crate::i18n::tr(lang, "menu.remove_from_library")), Some("track.remove"));
    popover.set_menu_model(Some(&menu));

    let actions = gio::SimpleActionGroup::new();
    let nodes_owned = nodes.to_vec();

    let state1 = state.clone();
    let nodes1 = nodes_owned.clone();
    let act_play = gio::SimpleAction::new("play", None);
    act_play.connect_activate(move |_, _| super::controls::play_nodes(&state1, &nodes1));
    actions.add_action(&act_play);

    let state2 = state.clone();
    let nodes2 = nodes_owned.clone();
    let act_enqueue = gio::SimpleAction::new("enqueue", None);
    act_enqueue.connect_activate(move |_, _| super::controls::enqueue_nodes(&state2, &nodes2));
    actions.add_action(&act_enqueue);

    let state_shuffle = state.clone();
    let nodes_shuffle = nodes_owned.clone();
    let act_shuffle = gio::SimpleAction::new("shuffle_play", None);
    act_shuffle.connect_activate(move |_, _| super::controls::shuffle_play_nodes(&state_shuffle, &nodes_shuffle));
    actions.add_action(&act_shuffle);

    if nodes.len() == 1 {
        if let NodeKind::Track(key) = &nodes[0].kind {
            let state3 = state.clone();
            let key = key.clone();
            let act_info = gio::SimpleAction::new("info", None);
            act_info.connect_activate(move |_, _| super::info_dialog::show_for_track(&state3, &key));
            actions.add_action(&act_info);
        }
    }

    let state4 = state.clone();
    let nodes4 = nodes_owned;
    let refresh4 = refresh.clone();
    let row_widget_owned = row_widget.clone();
    let act_remove = gio::SimpleAction::new("remove", None);
    act_remove.connect_activate(move |_, _| remove_from_library(&row_widget_owned, state4.clone(), nodes4.clone(), refresh4.clone()));
    actions.add_action(&act_remove);

    popover.insert_action_group("track", Some(&actions));

    // The gesture's (x, y) are relative to `row_widget`; translated into
    // the popover's parent (the list view) coordinate space so the
    // popup lands under the actual click, not at row-relative (0, 0).
    let point = row_widget.as_ref().compute_point(&popover.parent().unwrap(), &gtk4::graphene::Point::new(x as f32, y as f32));
    let (px, py) = point.map(|p| (p.x(), p.y())).unwrap_or((x as f32, y as f32));

    popover.set_pointing_to(Some(&gtk4::gdk::Rectangle::new(px as i32, py as i32, 1, 1)));
    popover.popup();
}


/// The decode path, which needs no display of its own.
#[cfg(test)]
mod thumbnail_tests {
    use super::*;

    /// A sleeve scan is commonly a couple of thousand pixels square,
    /// and every album's stays in memory for the session. Decoded at
    /// full size it measures around 12 MB each; the row draws it at
    /// `ALBUM_THUMBNAIL_SIDE`.
    #[test]
    fn a_large_cover_is_decoded_down_to_thumbnail_size() {
        let png = solid_png(2000, 2000);
        let texture = decode_thumbnail(&png).expect("a valid PNG should decode");
        assert!(texture.width() <= THUMBNAIL_PIXELS && texture.height() <= THUMBNAIL_PIXELS, "decoded {}x{}, which is not a thumbnail", texture.width(), texture.height());
        assert_eq!(texture.width(), texture.height(), "a square cover stays square");
    }

    /// A cover smaller than the thumbnail box is not blown up to fill
    /// it, which would only cost memory and sharpness.
    #[test]
    fn a_small_cover_is_left_at_its_own_size() {
        let png = solid_png(40, 40);
        let texture = decode_thumbnail(&png).expect("a valid PNG should decode");
        assert_eq!((texture.width(), texture.height()), (40, 40));
    }

    /// A non-square cover keeps its shape rather than being squeezed
    /// into the box.
    #[test]
    fn a_wide_cover_keeps_its_proportions() {
        let png = solid_png(1000, 500);
        let texture = decode_thumbnail(&png).expect("a valid PNG should decode");
        assert_eq!((texture.width(), texture.height()), (THUMBNAIL_PIXELS, THUMBNAIL_PIXELS / 2));
    }

    #[test]
    fn something_that_is_not_an_image_fails_rather_than_panicking() {
        assert!(decode_thumbnail(b"not an image at all").is_err());
        assert!(decode_thumbnail(&[]).is_err());
    }

    /// A one-colour PNG of the given size, built here so the test does
    /// not need an image file on disk.
    fn solid_png(width: u32, height: u32) -> Vec<u8> {
        fn chunk(kind: &[u8], data: &[u8]) -> Vec<u8> {
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc_input = kind.to_vec();
            crc_input.extend_from_slice(data);
            out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
            out
        }
        fn crc32(data: &[u8]) -> u32 {
            let mut table = [0u32; 256];
            for (n, entry) in table.iter_mut().enumerate() {
                let mut c = n as u32;
                for _ in 0..8 {
                    c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
                }
                *entry = c;
            }
            let mut crc = 0xFFFF_FFFFu32;
            for byte in data {
                crc = table[((crc ^ *byte as u32) & 0xFF) as usize] ^ (crc >> 8);
            }
            crc ^ 0xFFFF_FFFF
        }
        /// Stored (uncompressed) deflate blocks, so the test needs no
        /// compressor of its own.
        fn deflate_stored(raw: &[u8]) -> Vec<u8> {
            let mut out = vec![0x78, 0x01];
            let mut adler_a: u32 = 1;
            let mut adler_b: u32 = 0;
            for byte in raw {
                adler_a = (adler_a + *byte as u32) % 65521;
                adler_b = (adler_b + adler_a) % 65521;
            }
            for (i, block) in raw.chunks(65_535).enumerate() {
                let last = if (i + 1) * 65_535 >= raw.len() { 1u8 } else { 0u8 };
                out.push(last);
                out.extend_from_slice(&(block.len() as u16).to_le_bytes());
                out.extend_from_slice(&(!(block.len() as u16)).to_le_bytes());
                out.extend_from_slice(block);
            }
            out.extend_from_slice(&((adler_b << 16) | adler_a).to_be_bytes());
            out
        }

        // One row: the per-row filter byte, then the pixels.
        let mut row = Vec::with_capacity(1 + 3 * width as usize);
        row.push(0u8); // filter: none
        for _ in 0..width {
            row.extend_from_slice(&[0x40, 0x80, 0xC0]);
        }
        let mut raw = Vec::with_capacity(height as usize * row.len());
        for _ in 0..height {
            raw.extend_from_slice(&row);
        }
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit truecolour
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend_from_slice(&chunk(b"IHDR", &header));
        png.extend_from_slice(&chunk(b"IDAT", &deflate_stored(&raw)));
        png.extend_from_slice(&chunk(b"IEND", b""));
        png
    }
}

/// Tests that drive the real `TreeListModel`, because the behaviour
/// they pin down lives entirely in how GTK caches a row's children —
/// none of it is visible from the pure functions above.
///
/// It runs on the one thread GTK is allowed on
/// (`main_thread::on_the_gtk_thread`), and its sections share one
/// library on disk; each carries its own failure message.
///
/// It needs a display. On a machine without one it says so and passes,
/// rather than failing a build for a reason unrelated to the code.
#[cfg(test)]
mod live_tree_tests {
    use super::*;

    fn state_with(library: crate::library::Library) -> Rc<RefCell<AppState>> {
        Rc::new(RefCell::new(AppState {
            library,
            player: Rc::new(crate::player::Player::new().expect("gstreamer should initialise")),
            watcher: None,
            duration_cache: crate::duration_cache::DurationCache::new(),
            cover_cache: crate::cover_cache::CoverCache::new(),
            cover_textures: HashMap::new(),
            skip_delete_confirmation: true,
            search_query: String::new(),
            language: crate::i18n::Language::English,
            queue_visible: false,
            close_to_tray: false,
            replaygain: false,
            sort_albums_by_year: false,
            tidy_display_names: false,
        }))
    }

    fn library_at(dir: &std::path::Path) -> crate::library::Library {
        let mut library = crate::library::Library::new();
        library.add_root(dir.to_path_buf());
        library
    }

    /// Expands every row that can be expanded, repeatedly: the tree
    /// grows as rows open, so one pass is not enough.
    fn expand_everything(model: &gtk::MultiSelection) {
        for _ in 0..16 {
            let mut opened = false;
            for pos in 0..model.n_items() {
                let Some(row) = model.item(pos).and_then(|i| i.downcast::<gtk::TreeListRow>().ok()) else { continue };
                if row.is_expandable() && !row.is_expanded() {
                    row.set_expanded(true);
                    opened = true;
                    break;
                }
            }
            if !opened {
                return;
            }
        }
    }

    fn nodes_on_screen(model: &gtk::MultiSelection) -> Vec<Node> {
        (0..model.n_items())
            .filter_map(|pos| model.item(pos).and_then(|i| i.downcast::<gtk::TreeListRow>().ok()))
            .filter_map(|row| node_from_row(&row))
            .collect()
    }

    fn track_labels(model: &gtk::MultiSelection) -> Vec<String> {
        nodes_on_screen(model).into_iter().filter(|n| matches!(n.kind, NodeKind::Track(..))).map(|n| n.label).collect()
    }

    fn album_label(model: &gtk::MultiSelection) -> Option<String> {
        nodes_on_screen(model).into_iter().find(|n| matches!(n.kind, NodeKind::Album(..))).map(|n| n.label)
    }

    #[test]
    fn the_tree_follows_the_library_without_closing_itself() {
        crate::main_thread::on_the_gtk_thread(|| {
            if !gtk::is_initialized() {
                eprintln!("skipping: no display available");
                return;
            }

            // --- A removed track leaves an already-expanded album. ---
            //
            // The failure this guards against: the track staying on screen,
            // because GTK asks for a row's children exactly once and a
            // refresh with no way to reach inside a row already open would
            // drop the header's count and leave the row.
            let dir = std::env::temp_dir().join(format!("cratesound_tree_test_{}", std::process::id()));
            std::fs::create_dir_all(dir.join("Artist/Album")).unwrap();
            std::fs::write(dir.join("Artist/Album/01 - One.flac"), b"").unwrap();
            std::fs::write(dir.join("Artist/Album/02 - Two.flac"), b"").unwrap();

            let state = state_with(library_at(&dir));
            let (_view, selection, refresh, _rebind) = build_tree_view(state.clone());
            expand_everything(&selection);
            assert_eq!(track_labels(&selection), vec!["01 - One", "02 - Two"], "both tracks show once the album is open");

            let doomed = state.borrow().library.artists[0].albums[0].tracks[0].key();
            state.borrow_mut().forget_tracks(vec![doomed]);
            refresh();
            assert_eq!(track_labels(&selection), vec!["02 - Two"], "the removed track must leave the tree, not just the count in the header");

            // --- A refresh that changes nothing changes nothing. ---
            //
            // Why rebuilding everything is wrong: this runs on a 700 ms
            // timer, so a refresh that rebuilds unconditionally closes the
            // tree under the user's hands while they browse.
            expand_everything(&selection);
            let open_rows = selection.n_items();
            assert!(open_rows > 2, "the tree is open: artist, album and track are all rows");
            refresh();
            refresh();
            assert_eq!(selection.n_items(), open_rows, "nothing changed, so nothing should have collapsed");

            // --- Collapsing and reopening lands on the same tree. ---
            let artist_row = selection.item(0).unwrap().downcast::<gtk::TreeListRow>().unwrap();
            artist_row.set_expanded(false);
            refresh();
            artist_row.set_expanded(true);
            expand_everything(&selection);
            assert_eq!(selection.n_items(), open_rows, "reopening a row shows the same tree it had");

            // --- Removing a folder takes its caches with it. ---
            //
            // `forget_root` is the companion to `forget_tracks`; the
            // folders dialog calls it so that a removed folder does not
            // leave its tracks' durations and its albums' decoded artwork
            // resident, to be served again if the folder comes back.
            {
                let album_path = state.borrow().library.artists[0].albums[0].path.clone();
                state.borrow_mut().cover_textures.insert(album_path.clone(), None);
                assert!(state.borrow().cover_textures.contains_key(&album_path), "test premise: something is cached for this album");

                let root = state.borrow().library.roots[0].clone();
                state.borrow_mut().forget_root(&root);
                refresh();

                assert!(state.borrow().library.roots.is_empty(), "the folder is out of the library");
                assert!(state.borrow().cover_textures.is_empty(), "and its artwork is not still held");
                assert_eq!(track_labels(&selection), Vec::<String>::new(), "nor are its rows still in the tree");
            }

            // --- A row's text is in the row, so tidying must rewrite it. ---
            //
            // Same mechanism from the other side: the identity survives and
            // only the label changes, and the label lives in the object the
            // tree is holding, where re-drawing the row cannot reach it.
            let tidy_dir = std::env::temp_dir().join(format!("cratesound_tree_tidy_{}", std::process::id()));
            std::fs::create_dir_all(tidy_dir.join("Artist/2004 - Album [ABCD 123]")).unwrap();
            std::fs::write(tidy_dir.join("Artist/2004 - Album [ABCD 123]/01 - One.flac"), b"").unwrap();
            let tidy_state = state_with(library_at(&tidy_dir));
            let (_view2, selection2, refresh2, _rebind2) = build_tree_view(tidy_state.clone());
            expand_everything(&selection2);
            assert_eq!(album_label(&selection2).as_deref(), Some("2004 - Album [ABCD 123]"));
            tidy_state.borrow_mut().tidy_display_names = true;
            refresh2();
            assert_eq!(album_label(&selection2).as_deref(), Some("Album"), "the tidied name must reach a row that is already on screen");

            std::fs::remove_dir_all(&dir).ok();
            std::fs::remove_dir_all(&tidy_dir).ok();
    });
    }
}

