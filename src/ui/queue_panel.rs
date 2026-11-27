//! The side panel showing the actual play queue — separate from the
//! library tree, which stays a fixed, natural-sort view of the
//! filesystem.
//!
//! The Queue only ever changes through explicit user action: dragging a
//! row in from the tree, a "Shuffle Play" action, dragging within this
//! panel to reorder, or removing entries here. It never auto-populates,
//! and removing or reordering entries never interrupts whatever is
//! currently playing (see `player.rs`'s module docs for how that stays
//! decoupled).
//!
//! **It shows the Queue in the order it plays**: under shuffle that is
//! the shuffled order, and a row dragged moves in it, a row chosen plays
//! what is shown after it. The Queue's own order, under shuffle, is not
//! the order of anything heard.

use super::AppState;
use gtk4 as gtk;
use gtk4::prelude::*;
use gtk4::{gdk, gio, glib};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

pub struct QueuePanel {
    pub widget: gtk::Box,
}

/// One row of the panel. The panel shows the Queue in the order it
/// plays: under shuffle that is not the Queue's
/// own order, so a row knows both its place in what is shown and its
/// entry's index in the Queue.
struct QueueRow {
    /// Where the row is in what is shown, the order of play.
    place: usize,
    /// The entry's index in the Queue.
    index: usize,
    display: String,
    /// The track's own title, which is what the row shows.
    title: String,
    /// "Artist · Album" over the first row of each run of one album, and
    /// over no other: eleven rows each beginning "Massive Attack —
    /// Mezzanine —" would say the same thing eleven times and cut off the
    /// one part that differs.
    album_heading: Option<String>,
    is_current: bool,
    /// What the row is: its file and, for a cue track, where it starts.
    /// The Queue can be replaced elsewhere — Shuffle Play, a playlist
    /// opened — up to half a second before the timer redraws the panel,
    /// and a row acted on in that time would name an index in the new
    /// Queue.
    entry: (std::path::PathBuf, Option<u64>),
}

fn entry_of(item: &crate::player::QueueItem) -> (std::path::PathBuf, Option<u64>) {
    (item.path.clone(), item.trim.map(|(start, _)| start.nseconds()))
}

/// Whether the order of play still holds at the row's place the entry
/// the row shows.
fn still_there(state: &Rc<RefCell<AppState>>, row: &QueueRow) -> bool {
    state.borrow().player.queue_in_play_order().get(row.place).is_some_and(|(index, item)| *index == row.index && entry_of(item) == row.entry)
}

pub fn build(state: Rc<RefCell<AppState>>) -> QueuePanel {
    let lang = state.borrow().language;
    let container = gtk::Box::new(gtk::Orientation::Vertical, 4);
    container.set_size_request(220, -1);
    container.set_margin_top(8);
    container.set_margin_bottom(8);
    container.set_margin_start(4);
    container.set_margin_end(8);
    container.add_css_class("panel-card");

    let header = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    let title = gtk::Label::new(Some(crate::i18n::tr(lang, "queue.title")));
    title.add_css_class("heading");
    title.set_hexpand(true);
    title.set_xalign(0.0);
    header.append(&title);
    let clear_btn = gtk::Button::from_icon_name("edit-clear-all-symbolic");
    clear_btn.add_css_class("flat");
    clear_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "queue.clear_tooltip")));
    header.append(&clear_btn);
    container.append(&header);

    let store = gio::ListStore::new::<glib::BoxedAnyObject>();
    let content_stack = gtk::Stack::new();

    // Brings the rows up to the Queue. Only touches `store` when the
    // Queue's content genuinely changed — splicing a `ListStore` is not
    // free, and doing it unconditionally competes for the same GTK
    // event-loop turn as other periodic work (tooltip timers among them)
    // closely enough to visibly starve it.
    //
    // Called on a timer, for the changes made elsewhere (the tree's
    // menu, gapless advance), and at once after every change made in
    // this panel. Every row carries the Queue index it was built with;
    // waiting for the timer would leave those indices up to half a second
    // stale, and a second remove or a remove after a reorder would hit a
    // row other than the one clicked.
    let sync: Rc<dyn Fn()> = {
        let state = state.clone();
        let store = store.clone();
        let content_stack = content_stack.clone();
        let last_signature: RefCell<Vec<(usize, String, bool)>> = RefCell::new(Vec::new());
        Rc::new(move || {
            let st = state.borrow();
            let items = st.player.queue_in_play_order();
            let current = st.player.current_queue_index();
            drop(st);
            let signature: Vec<(usize, String, bool)> = items.iter().map(|(index, item)| (*index, item.display.clone(), current == Some(*index))).collect();
            if signature == *last_signature.borrow() {
                return;
            }
            let row = |place: usize, (index, item): &(usize, crate::player::QueueItem)| {
                // An album is its folder, as album repeat counts it, not
                // its name: two discs of one name are two runs.
                let starts_an_album = place == 0 || items.get(place - 1).is_none_or(|(_, before)| before.album_path != item.album_path);
                let album_heading = starts_an_album.then(|| item.artist_and_album()).filter(|heading| !heading.is_empty());
                glib::Object::from(glib::BoxedAnyObject::new(QueueRow { place, index: *index, display: item.display.clone(), title: item.shown_title().to_string(), album_heading, is_current: current == Some(*index), entry: entry_of(item) }))
            };
            // Only the highlight moved — every track change — and only its
            // two rows are written again. Writing the whole list would let
            // go of every row selected for a removal at each new track.
            let only_the_highlight = {
                let last = last_signature.borrow();
                last.len() == signature.len() && store.n_items() as usize == signature.len() && last.iter().zip(&signature).all(|(a, b)| (a.0, &a.1) == (b.0, &b.1))
            };
            if only_the_highlight {
                let changed: Vec<usize> = last_signature.borrow().iter().zip(&signature).enumerate().filter(|(_, (a, b))| a.2 != b.2).map(|(i, _)| i).collect();
                for i in changed {
                    store.splice(i as u32, 1, &[row(i, &items[i])]);
                }
                *last_signature.borrow_mut() = signature;
                return;
            }
            *last_signature.borrow_mut() = signature;
            content_stack.set_visible_child_name(if items.is_empty() { "empty" } else { "list" });
            let rows: Vec<glib::Object> = items.iter().enumerate().map(|(i, item)| row(i, item)).collect();
            let n = store.n_items();
            store.splice(0, n, &rows);
        })
    };

    let factory = gtk::SignalListItemFactory::new();
    let state_for_setup = state.clone();
    let sync_for_setup = sync.clone();
    factory.connect_setup(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
        text.set_hexpand(true);
        text.set_valign(gtk::Align::Center);
        let heading = gtk::Label::new(None);
        heading.set_xalign(0.0);
        heading.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        heading.add_css_class("dim-label");
        heading.add_css_class("row-detail");
        heading.add_css_class("queue-album");
        let label = gtk::Label::new(None);
        label.set_xalign(0.0);
        label.set_ellipsize(gtk4::pango::EllipsizeMode::End);
        text.append(&heading);
        text.append(&label);
        let remove_btn = gtk::Button::from_icon_name("list-remove-symbolic");
        remove_btn.add_css_class("flat");
        remove_btn.set_tooltip_text(Some(crate::i18n::tr(lang, "queue.remove_tooltip")));
        row.append(&text);
        row.append(&remove_btn);
        list_item.set_child(Some(&row));

        // Attached once here, not in `connect_bind` (which fires on
        // every recycle), reading the row's current data at click time
        // via `list_item.item()` — avoids piling up duplicate signal
        // handlers on a widget GTK reuses as the list scrolls.
        let state = state_for_setup.clone();
        let sync = sync_for_setup.clone();
        remove_btn.connect_clicked(glib::clone!(@weak list_item => move |_| {
            let Some(boxed) = list_item.item().and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok()) else { return };
            let (index, there) = {
                let row: std::cell::Ref<QueueRow> = boxed.borrow();
                (row.index, still_there(&state, &row))
            };
            if there {
                state.borrow().player.remove_from_queue(index);
            }
            sync();
        }));

        // Drag-to-reorder: drag any row and drop it on another to move
        // it there. Both source and target read the row's current index
        // at drag/drop time via `list_item`, the same recycling-safe
        // pattern used throughout this codebase.
        let drag_source = gtk::DragSource::new();
        drag_source.set_actions(gdk::DragAction::MOVE);
        drag_source.connect_prepare(glib::clone!(@weak list_item => @default-return None, move |_src, _x, _y| {
            let boxed = list_item.item().and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok())?;
            let place = boxed.borrow::<QueueRow>().place;
            Some(gdk::ContentProvider::for_value(&(place as u32).to_value()))
        }));
        row.add_controller(drag_source);

        let drop_target = gtk::DropTarget::new(u32::static_type(), gdk::DragAction::MOVE);
        let state_for_drop = state_for_setup.clone();
        let sync = sync_for_setup.clone();
        drop_target.connect_drop(glib::clone!(@weak list_item => @default-return false, move |_target, value, _x, _y| {
            let Ok(from) = value.get::<u32>() else { return false };
            let Some(boxed) = list_item.item().and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok()) else { return false };
            let (to, there) = {
                let row = boxed.borrow::<QueueRow>();
                (row.place, still_there(&state_for_drop, &row))
            };
            if there {
                state_for_drop.borrow().player.move_in_play_order(from as usize, to);
            }
            sync();
            there
        }));
        row.add_controller(drop_target);
    });
    factory.connect_bind(move |_, list_item| {
        let list_item = list_item.downcast_ref::<gtk::ListItem>().unwrap();
        let Some(boxed) = list_item.item().and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok()) else { return };
        let data: std::cell::Ref<QueueRow> = boxed.borrow();
        // This walks the exact widget tree built in `connect_setup`
        // above — a Box whose first child is the text column, the album
        // heading over the title — and must
        // stay in sync with it; see the identical note in
        // `tree_model.rs`'s own `connect_bind`.
        let row = list_item.child().and_then(|w| w.downcast::<gtk::Box>().ok()).unwrap();
        let text = row.first_child().and_then(|w| w.downcast::<gtk::Box>().ok()).unwrap();
        let heading = text.first_child().and_then(|w| w.downcast::<gtk::Label>().ok()).unwrap();
        let label = heading.next_sibling().and_then(|w| w.downcast::<gtk::Label>().ok()).unwrap();
        heading.set_text(data.album_heading.as_deref().unwrap_or_default());
        heading.set_visible(data.album_heading.is_some());
        label.set_text(&data.title);
        super::set_class(&label, "now-playing-row", data.is_current);
        // The whole "Artist — Album — Track" stays a hover away, for a
        // title cut short by a narrow panel.
        label.set_tooltip_text(Some(&data.display));
    });

    // A MultiSelection, not a SingleSelection, so Ctrl+A and multi-row
    // Delete work here too, for the same reason as the library tree.
    let selection = gtk::MultiSelection::new(Some(store.clone()));
    let list_view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    list_view.set_single_click_activate(false);

    let scroller = gtk::ScrolledWindow::new();
    scroller.set_vexpand(true);
    scroller.set_child(Some(&list_view));

    // An empty queue shows what to actually do with it rather than a
    // blank column — the queue never fills itself, so without this
    // there's nothing indicating it's populated by dragging.
    let empty_hint = gtk::Label::new(Some(crate::i18n::tr(lang, "queue.empty_hint")));
    empty_hint.set_wrap(true);
    empty_hint.set_justify(gtk::Justification::Center);
    empty_hint.set_max_width_chars(24);
    empty_hint.set_valign(gtk::Align::Center);
    empty_hint.set_vexpand(true);
    empty_hint.add_css_class("empty-state-body");

    content_stack.set_vexpand(true);
    // Sized by the page shown, for the reason the library's stack is
    // (`mod.rs`): the hint's text wraps.
    content_stack.set_hhomogeneous(false);
    content_stack.set_vhomogeneous(false);
    content_stack.add_named(&empty_hint, Some("empty"));
    content_stack.add_named(&scroller, Some("list"));
    content_stack.set_visible_child_name("empty");
    container.append(&content_stack);

    // Drop target for dragging an Artist/Album/Track row in from the
    // library tree to enqueue it — the only surface a "drag into the
    // queue" gesture makes sense on.
    {
        let drop_target = gtk::DropTarget::new(glib::types::Type::STRING, gdk::DragAction::COPY);
        let state_for_drop = state.clone();
        let sync = sync.clone();
        drop_target.connect_drop(move |_target, value, _x, _y| {
            let Ok(payload) = value.get::<String>() else { return false };
            let Some(kind) = super::tree_model::decode_node(&payload) else { return false };
            super::controls::enqueue_node_kind(&state_for_drop, &kind);
            sync();
            true
        });
        let container_for_hover = container.clone();
        drop_target.connect_enter(move |_, _, _| {
            container_for_hover.add_css_class("drop-target-active");
            gdk::DragAction::COPY
        });
        let container_for_leave = container.clone();
        drop_target.connect_leave(move |_| {
            container_for_leave.remove_css_class("drop-target-active");
        });
        container.add_controller(drop_target);
    }

    {
        let state = state.clone();
        let sync = sync.clone();
        let selection = selection.clone();
        list_view.connect_activate(move |_, position| {
            let row = selection.item(position).and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok());
            let chosen = row.and_then(|boxed| {
                let row = boxed.borrow::<QueueRow>();
                still_there(&state, &row).then_some(row.index)
            });
            if let Some(index) = chosen {
                let _ = state.borrow().player.jump_to_queue_index(index);
            }
            sync();
        });
    }
    {
        let state = state.clone();
        let sync = sync.clone();
        clear_btn.connect_clicked(move |_| {
            state.borrow().player.clear_queue();
            sync();
        });
    }

    // Ctrl+A (select every row in this panel) and Delete (remove every
    // selected row), scoped to this list view specifically so they
    // don't compete with the library tree's identical shortcuts — GTK
    // routes key events to whichever widget actually has focus.
    {
        let state = state.clone();
        let selection = selection.clone();
        let sync = sync.clone();
        let key_controller = gtk::EventControllerKey::new();
        key_controller.connect_key_pressed(move |_, key, _, modifiers| {
            if key == gdk::Key::a && modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                selection.select_all();
                return glib::Propagation::Stop;
            }
            if key == gdk::Key::Delete || key == gdk::Key::KP_Delete {
                let n = selection.n_items();
                let mut indices: Vec<usize> = Vec::new();
                for pos in 0..n {
                    if selection.is_selected(pos) {
                        if let Some(boxed) = selection.item(pos).and_then(|i| i.downcast::<glib::BoxedAnyObject>().ok()) {
                            let row = boxed.borrow::<QueueRow>();
                            if still_there(&state, &row) {
                                indices.push(row.index);
                            }
                        }
                    }
                }
                // Removes from the highest index down, so earlier
                // indices in the same batch stay valid as the queue
                // shrinks.
                indices.sort_unstable_by(|a, b| b.cmp(a));
                let st = state.borrow();
                for idx in indices {
                    st.player.remove_from_queue(idx);
                }
                drop(st);
                sync();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        list_view.add_controller(key_controller);
    }

    // The timer catches what changes the Queue from outside this panel:
    // the tree's menu, gapless advance, a session restore.
    glib::timeout_add_local(Duration::from_millis(500), move || {
        sync();
        glib::ControlFlow::Continue
    });

    QueuePanel { widget: container }
}
