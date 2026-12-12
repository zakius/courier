// Builds the window: each part's widgets first (the new_* functions), then
// the App that holds them, then the layout and the signals of each part.
use super::login;
use super::widgets::{fill_thread_row, MessageRowSlot};
use super::{App, ChatView, Composer, Effects, Images, Paging, Pin, Row, Sidebar, APP};
use crate::mgccore::{image_workers, in_order, ImageCache, Net};
use crate::model::*;
use crate::text::{emojify_last, emoticon, is_single_url};
use gtk::{gdk, gio, glib, prelude::*};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

pub fn build(gtk_app: &gtk::Application) {
    crate::perf::mark_app_start();
    // launched again: bring the existing window forward
    if let Some(w) = gtk_app.active_window().or_else(|| gtk_app.windows().into_iter().next()) {
        w.present();
        return;
    }
    let display = gdk::Display::default().unwrap();
    load_style(&display);
    let scale = display.monitors().item(0).and_downcast::<gdk::Monitor>().map_or(1, |m| m.scale_factor());

    // pictures pasted in an earlier run whose sends never went through
    let _ = std::fs::remove_dir_all(super::compose::paste_dir());
    let (tx, rx) = async_channel::unbounded::<Net>();
    // MGC_DATA picks another data dir. MGC_OFFLINE=1 never talks to Meta and
    // refuses every write: for trying out a copy of a data dir, never the real one.
    let offline = crate::offline_mode();
    let win = gtk::ApplicationWindow::builder().application(gtk_app).title("Mask Grimoire Courier").default_width(1100).default_height(800).build();
    let (notice_bar, notice_label) = new_notice();
    let app = Rc::new(App {
        tx: tx.clone(),
        win: win.clone(),
        top: gtk::Overlay::new(),
        stack: gtk::Stack::new(),
        login: login::Page::new(),
        relogin: login::Page::bar(),
        offline,
        me: RefCell::default(),
        current: RefCell::default(),
        messages: RefCell::default(),
        unconfirmed: RefCell::default(),
        pending_reactions: RefCell::default(),
        react_seq: Cell::new(0),
        notice_bar,
        notice_label,
        notice_timer: RefCell::default(),
        side: new_sidebar(&tx),
        pin: new_pin(),
        paging: new_paging(),
        view: new_chat_view(),
        compose: new_composer(),
        fx: new_effects(),
        images: Images { scale, jobs: image_workers(tx.clone()), cache: RefCell::new(ImageCache::new()), waiting: RefCell::default(), trim_timer: RefCell::default() },
    });

    let side = sidebar(&app);
    conversation(&app);
    composer(&app);

    let main = gtk::Box::new(gtk::Orientation::Vertical, 0);
    main.add_css_class("main");
    main.set_hexpand(true);
    main.append(&app.view.chat_stack);
    main.append(&app.notice_bar);
    main.append(&app.compose.area);
    main.add_controller(file_drop(&app));
    let main_area = gtk::Overlay::new(); // the effect rain falls over the whole conversation
    main_area.set_child(Some(&main));
    main_area.set_hexpand(true);
    main_area.add_overlay(&app.fx.layer);
    let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    root.append(&side);
    root.append(&main_area);
    // the login page until the core has an account to show
    app.stack.add_named(&app.login.root, Some("login"));
    app.stack.add_named(&root, Some("chats"));
    app.stack.set_visible_child_name("login");
    app.top.set_child(Some(&app.stack));
    win.set_child(Some(&app.top));
    {
        let app = app.clone();
        // focus moving through the messages (arrows, Home, End, Page keys)
        // scrolls the list itself: the cursor lands with it
        let a2 = app.clone();
        win.connect_focus_widget_notify(move |w| {
            if GtkWindowExt::focus(w).is_some_and(|f| f.is_ancestor(&a2.view.log)) {
                a2.view.regrab_until.set(glib::monotonic_time() + 400_000);
            }
        });
        win.connect_is_active_notify(move |w| {
            app.maybe_mark_read();
            app.trim_when_away();
            // back to the window with nothing focused: the message box
            if w.is_active() && GtkWindowExt::focus(w).is_none() && !app.current.borrow().is_empty() {
                app.compose.text.grab_focus();
            }
        });
    }
    add_window_keys(&app, &win, &app.side.search, &side);
    APP.with(|a| *a.borrow_mut() = Some(app.clone()));
    app.sync(); // the start page until a chat is open
    win.present();

    match std::env::var_os("MGC_DATA") {
        None if offline => app.login.failed("MGC_OFFLINE=1 works only on a copy of a data folder: set MGC_DATA to it.", false),
        dir => crate::mgccore::start(dir.map(Into::into).unwrap_or_else(|| glib::user_data_dir().join("mgc")), offline, tx),
    }
    glib::spawn_future_local(async move {
        while let Ok(n) = rx.recv().await {
            app.handle(n);
        }
    });
}

// The bar above the message box that says what an action did, with its ✕.
fn new_notice() -> (gtk::Box, gtk::Label) {
    let label = gtk::Label::new(None);
    label.set_xalign(0.0);
    label.set_hexpand(true);
    label.set_wrap(true);
    label.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bar.add_css_class("notice");
    bar.set_visible(false);
    bar.append(&label);
    let close = gtk::Button::with_label("✕");
    close.add_css_class("flat");
    close.set_valign(gtk::Align::Start);
    close.set_tooltip_text(Some("Close"));
    {
        let bar = bar.clone();
        close.connect_clicked(move |_| bar.set_visible(false));
    }
    bar.append(&close);
    (bar, label)
}

fn new_sidebar(tx: &async_channel::Sender<Net>) -> Sidebar {
    let threads = gio::ListStore::new::<glib::BoxedAnyObject>();
    let search = gtk::SearchEntry::new();
    search.set_placeholder_text(Some("Search chats (Ctrl+K)"));
    let filter = {
        let search = search.clone();
        gtk::CustomFilter::new(move |o| {
            let q = search.text().to_lowercase();
            q.is_empty() || o.downcast_ref::<glib::BoxedAnyObject>().is_some_and(|o| o.borrow::<Thread>().label().to_lowercase().contains(&q))
        })
    };
    let selection = gtk::NoSelection::new(Some(gtk::FilterListModel::new(Some(threads.clone()), Some(filter.clone()))));
    // filter as each key lands, not on search-changed: that comes from a
    // timeout (150 ms by default, still a main loop turn at 0), so an Enter
    // queued behind the last letter would open the previous text's first match
    search.connect_changed(move |_| filter.changed(gtk::FilterChange::Different));
    let scroller = gtk::ScrolledWindow::builder().vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    let status = gtk::Label::new(Some("connecting…"));
    status.add_css_class("status");
    status.set_xalign(0.0);
    status.set_ellipsize(gtk::pango::EllipsizeMode::End);
    Sidebar { threads, by_key: RefCell::default(), pins: RefCell::default(), no_backfill: RefCell::default(), lists: in_order(tx.clone()), pins_saving: Cell::new(0), fill_saving: Cell::new(0), rows: RefCell::default(), scroller, selection, search, status }
}

fn new_pin() -> Pin {
    let root = gtk::Box::new(gtk::Orientation::Vertical, 6);
    root.add_css_class("pin");
    root.set_visible(false);
    let text = gtk::Label::new(Some("Older encrypted messages are locked. Enter your Messenger PIN to restore them."));
    text.set_wrap(true);
    text.set_xalign(0.0);
    let entry = gtk::PasswordEntry::new();
    entry.set_placeholder_text(Some("••••••"));
    entry.set_hexpand(true);
    let go = gtk::Button::with_label("Unlock");
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.append(&entry);
    row.append(&go);
    let err = gtk::Label::new(None);
    err.add_css_class("failed");
    err.set_xalign(0.0);
    root.append(&text);
    root.append(&row);
    root.append(&err);
    Pin { root, err, entry, go, tried: RefCell::default(), refused: RefCell::default() }
}

fn new_paging() -> Paging {
    Paging {
        gen: Cell::new(0),
        shown_gen: Cell::new(0),
        loading: Cell::new(false),
        no_more: Cell::new(false),
        load_failed: Cell::new(false),
        meta_done: Cell::new(false),
        empty_streak: Cell::new(0),
        last_async: Cell::new(false),
        opening: Cell::new(false),
        last_meta: Cell::new(0),
    }
}

fn new_chat_view() -> ChatView {
    let msgs = gio::ListStore::new::<glib::BoxedAnyObject>();
    let log = gtk::ListView::new(Some(gtk::NoSelection::new(Some(msgs.clone()))), None::<gtk::ListItemFactory>);
    log.add_css_class("log");
    let scroller = gtk::ScrolledWindow::builder().child(&log).vexpand(true).hscrollbar_policy(gtk::PolicyType::Never).build();
    let header = gtk::Label::new(None);
    header.set_xalign(0.0);
    header.set_ellipsize(gtk::pango::EllipsizeMode::End);
    header.set_single_line_mode(true);
    let header_lock = gtk::Label::new(Some("🔒"));
    header_lock.set_tooltip_text(Some("End-to-end encrypted"));
    header_lock.set_visible(false);
    let chat_stack = gtk::Stack::new();
    chat_stack.set_vexpand(true);
    let content_stack = gtk::Stack::new();
    content_stack.set_vexpand(true);
    let empty_label = gtk::Label::new(None);
    let empty_retry = gtk::Button::with_label("Retry");
    empty_retry.add_css_class("retry");
    empty_retry.set_visible(false);
    let jump = gtk::Button::with_label("↓");
    jump.add_css_class("jump");
    jump.set_halign(gtk::Align::End);
    jump.set_valign(gtk::Align::End);
    jump.set_visible(false);
    jump.set_tooltip_text(Some("Jump to the latest message (Esc)"));
    let actions_bar = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    actions_bar.add_css_class("actions");
    actions_bar.set_visible(false);
    let actions_hover = gtk::EventControllerMotion::new();
    actions_bar.add_controller(actions_hover.clone());
    let log_area = gtk::Overlay::new();
    log_area.set_child(Some(&scroller));
    log_area.set_vexpand(true);
    log_area.add_overlay(&jump);
    log_area.add_overlay(&actions_bar);
    ChatView {
        header,
        header_lock,
        chat_stack,
        content_stack,
        empty_label,
        empty_retry,
        msgs,
        log,
        scroller,
        log_area,
        jump,
        actions_bar,
        actions_hover,
        hover_target: RefCell::default(),
        hover_gen: Cell::new(0),
        new_from: Cell::new(None),
        flash: RefCell::default(),
        flash_timer: RefCell::default(),
        focused: RefCell::default(),
        row_widgets: RefCell::default(),
        bound_slots: RefCell::default(),
        slots_dirty: Cell::new(false),
        focus_timer: RefCell::default(),
        read_timer: RefCell::default(),
        shown_at: Cell::new(0),
        hold_read: Cell::new(false),
        cursor: RefCell::default(),
        regrab_until: Cell::new(0),
        in_layout: Cell::new(false),
        scrolling_self: Cell::new(false),
        opening_scroll: Cell::new(false),
        grab_pending: Cell::new(false),
        jump_dirty: Cell::new(false),
        jump_idle: Cell::new(false),
        anchor_timer: RefCell::default(),
        esc_scrolled_at: Cell::new(0),
    }
}

fn new_composer() -> Composer {
    // Enter sends, Shift+Enter adds a line
    let text = gtk::TextView::new();
    text.set_wrap_mode(gtk::WrapMode::WordChar);
    text.set_hexpand(true);
    text.set_accepts_tab(false); // Tab moves on, as in any form
    text.add_css_class("input");
    let reply_label = gtk::Label::new(None);
    reply_label.set_xalign(0.0);
    reply_label.set_hexpand(true);
    reply_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    reply_label.set_single_line_mode(true);
    let reply_bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    reply_bar.add_css_class("replying");
    reply_bar.append(&reply_label);
    reply_bar.set_visible(false);
    let picker_list = gtk::ListBox::new();
    picker_list.add_css_class("picker");
    picker_list.set_can_focus(false); // typing stays in the composer while the list is open
    let picker = gtk::Popover::builder().child(&picker_list).autohide(false).has_arrow(false).position(gtk::PositionType::Top).build();
    picker.set_parent(&text);
    let send_button = gtk::Button::with_label("👍");
    send_button.add_css_class("send");
    send_button.set_valign(gtk::Align::End);
    let attach_strip = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    attach_strip.add_css_class("attachments");
    attach_strip.set_visible(false);
    let area = gtk::Box::new(gtk::Orientation::Vertical, 0);
    area.add_css_class("composer");
    Composer {
        area,
        text,
        send_button,
        composing: Cell::new(false),
        drafts: RefCell::default(),
        tags: RefCell::default(),
        reply_to: RefCell::default(),
        reply_bar,
        reply_label,
        members: RefCell::default(),
        members_loading: RefCell::default(),
        picker,
        picker_list,
        picked: RefCell::default(),
        picker_at: Cell::new(0),
        attachments: RefCell::default(),
        attach_strip,
        otid_last: Cell::new(0),
        otid_counter: Cell::new(0),
    }
}

fn new_effects() -> Effects {
    let bar = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    bar.add_css_class("fxbar");
    bar.set_visible(false);
    let layer = gtk::Fixed::new();
    layer.set_can_target(false);
    layer.set_overflow(gtk::Overflow::Hidden);
    layer.set_visible(false);
    Effects { words: RefCell::default(), bar, rained: RefCell::default(), layer, drops: RefCell::default(), gen: Cell::new(0) }
}

// The chat list's side of the window: search, the login and PIN boxes, the
// list and the status line.
fn sidebar(app: &Rc<App>) -> gtk::Box {
    let search = &app.side.search;
    let thread_list = gtk::ListView::new(Some(app.side.selection.clone()), Some(thread_factory(app)));
    thread_list.add_css_class("threads");
    {
        // Enter on a focused chat opens it; arrows only move the focus, so
        // walking the list can't open (and mark read) the chats it passes
        let a = app.clone();
        thread_list.connect_activate(move |list, pos| {
            let o = list.model().and_then(|m| m.item(pos)).and_downcast::<glib::BoxedAnyObject>();
            if let Some(o) = o {
                let key = o.borrow::<Thread>().key.clone();
                a.open_thread(key);
            }
        });
    }
    {
        // search: Enter opens the first match, Escape clears, ↓ walks into the list
        let a = app.clone();
        // opening clears the search, so the whole list is back for Alt+↑/↓
        search.connect_activate(move |s| {
            let first = a.side.selection.model().and_then(|m| m.item(0)).and_downcast::<glib::BoxedAnyObject>();
            if let Some(o) = first {
                let key = o.borrow::<Thread>().key.clone();
                s.set_text("");
                a.open_thread(key);
                a.compose.text.grab_focus();
            }
        });
        let a = app.clone();
        search.connect_stop_search(move |s| {
            s.set_text("");
            a.compose.text.grab_focus();
        });
        let keys = gtk::EventControllerKey::new();
        let list = thread_list.clone();
        keys.connect_key_pressed(move |_, k, _, _| {
            if k == gdk::Key::Down && list.model().is_some_and(|m| m.n_items() > 0) {
                // the flag only marks the row; focus goes there with the list's
                list.scroll_to(0, gtk::ListScrollFlags::FOCUS, None);
                list.grab_focus();
                return glib::Propagation::Stop;
            }
            glib::Propagation::Proceed
        });
        search.add_controller(keys);
    }
    let no_match = gtk::Label::new(Some("No matching chats"));
    no_match.add_css_class("muted");
    no_match.add_css_class("nomatch");
    no_match.set_visible(false);
    {
        let (no_match, search) = (no_match.clone(), search.clone());
        app.side.selection.connect_items_changed(move |m, _, _, _| no_match.set_visible(m.n_items() == 0 && !search.text().is_empty()));
    }
    {
        let (entry, go) = (app.pin.entry.clone(), app.pin.go.clone());
        let app = app.clone();
        let submit_pin = move |e: &gtk::PasswordEntry| {
            let pin = e.text().to_string();
            if pin.len() != 6 || !pin.chars().all(|c| c.is_ascii_digit()) {
                app.pin.err.set_text("The PIN is 6 digits");
                e.grab_focus();
                return;
            }
            app.submit_pin(pin);
        };
        let e = entry.clone();
        let s2 = submit_pin.clone();
        go.connect_clicked(move |_| s2(&e));
        entry.connect_activate(move |e| submit_pin(e));
    }
    let side = gtk::Box::new(gtk::Orientation::Vertical, 0);
    side.add_css_class("side");
    side.set_size_request(320, -1);
    side.append(search);
    side.append(&app.relogin.root);
    side.append(&app.pin.root);
    side.append(&no_match);
    app.side.scroller.set_child(Some(&thread_list));
    side.append(&app.side.scroller);
    side.append(&app.side.status);
    side
}

// The open chat: its header, the message list with the jump button over it,
// and the start page that shows while no chat is open.
fn conversation(app: &Rc<App>) {
    let v = &app.view;
    v.log.set_factory(Some(&message_factory(app)));
    wire_scroll(app);
    {
        let app = app.clone();
        v.jump.connect_clicked(move |_| {
            app.scroll_to_latest();
            app.compose.text.grab_focus();
        });
    }
    {
        // a click in the conversation hands focus back to the message box,
        // unless it selected text to copy
        let click = gtk::GestureClick::new();
        let app = app.clone();
        click.connect_released(move |_, _, _, _| {
            let app = app.clone();
            glib::idle_add_local_once(move || {
                let selecting = GtkWindowExt::focus(&app.win).and_downcast::<gtk::Label>().is_some_and(|l| l.selection_bounds().is_some());
                if !selecting {
                    app.compose.text.grab_focus();
                }
            });
        });
        v.log.add_controller(click);
    }
    let header_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    header_box.add_css_class("header");
    header_box.append(&v.header);
    header_box.append(&v.header_lock);
    {
        // Position the single shared floating hover/focus action bar beside the
        // hovered message's anchor (left of yours, right of theirs), clamped inside `log_area`.
        let app = app.clone();
        v.log_area.connect_get_child_position(move |o, child| {
            if child != &app.view.actions_bar {
                return None;
            }
            let (anchor, mine) = {
                let target = app.view.hover_target.borrow();
                let target = target.as_ref()?;
                (target.anchor.upgrade()?, target.mine)
            };
            if !anchor.is_mapped() {
                return None;
            }
            let b = anchor.compute_bounds(o)?;
            let (_, w, _, _) = child.measure(gtk::Orientation::Horizontal, -1);
            let (_, h, _, _) = child.measure(gtk::Orientation::Vertical, w);
            let x = if mine { b.x() as i32 - 6 - w } else { (b.x() + b.width()) as i32 + 6 };
            let y = (b.y() + b.height() / 2.0) as i32 - h / 2;
            Some(gdk::Rectangle::new(
                x.clamp(0, (o.width() - w).max(0)),
                y.clamp(0, (o.height() - h).max(0)),
                w,
                h,
            ))
        });
    }
    {
        let app = app.clone();
        v.actions_hover.connect_leave(move |_| {
            let row = app.view.hover_target.borrow().as_ref().map(|t| t.row.clone()).unwrap_or_default();
            app.maybe_hide_hover_actions(row);
        });
    }
    {
        let app = app.clone();
        v.empty_retry.connect_clicked(move |_| app.retry_load());
    }
    let empty_page = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    empty_page.add_css_class("empty");
    empty_page.set_halign(gtk::Align::Center);
    empty_page.set_valign(gtk::Align::Start);
    empty_page.append(&v.empty_label);
    empty_page.append(&v.empty_retry);
    v.content_stack.add_named(&v.log_area, Some("list"));
    v.content_stack.add_named(&empty_page, Some("empty"));
    v.content_stack.set_visible_child_name("list");
    let chat = gtk::Box::new(gtk::Orientation::Vertical, 0);
    chat.append(&header_box);
    chat.append(&v.content_stack);
    v.chat_stack.add_named(&start_page(), Some("start"));
    v.chat_stack.add_named(&chat, Some("chat"));
}

// What moves the message list: the cursor (see ChatView), loading older
// pages near the top, and marking read at the bottom.
fn wire_scroll(app: &Rc<App>) {
    let scroller = &app.view.scroller;
    {
        // after GTK lays out the window the rows are where they'll be drawn:
        // the moment to read them, for the cursor and the jump button. This
        // runs before paint, so what it changes (a scroll correction, the jump
        // button) is laid out again and drawn in the same frame rather than
        // the next: GTK repeats the layout phase while one is queued.
        let app = app.clone();
        app.win.clone().connect_realize(move |win| {
            let Some(clock) = win.frame_clock() else { return };
            let loaded = |app: &App| app.paging.shown_gen.get() == app.paging.gen.get() && !app.current.borrow().is_empty();
            if crate::perf::enabled() {
                clock.connect_before_paint(|_| crate::perf::on_frame_start());
                clock.connect_layout(|_| crate::perf::on_frame_layout_done());
                let app = app.clone();
                clock.connect_after_paint(move |_| {
                    let (vadj, n_items) = if app.messages.borrow().is_empty() {
                        ((0.0, 0.0, 0.0), 0)
                    } else {
                        let a = app.view.scroller.vadjustment();
                        ((a.value(), a.upper(), a.page_size()), app.active_row_count())
                    };
                    crate::perf::on_after_paint(loaded(&app), vadj, n_items);
                });
            }
            let app = app.clone();
            clock.connect_layout(move |_| {
                let was_opening = loaded(&app) && app.view.opening_scroll.replace(false);
                if was_opening && app.view.cursor.borrow().is_none() && !app.pinned() {
                    app.keep_cursor();
                }
                let landing = glib::monotonic_time() < app.view.regrab_until.get();
                if app.view.grab_pending.replace(false) || landing {
                    app.grab_cursor();
                }
                if app.view.jump_dirty.replace(false) {
                    app.show_jump();
                }
            });
        });
    }
    {
        let app = app.clone();
        scroller.vadjustment().connect_value_changed(move |a| {
            if app.view.actions_bar.is_visible() {
                app.hide_hover_actions();
            }
            let user_scroll = !app.view.in_layout.get()
                && !app.view.scrolling_self.get()
                && !app.view.opening_scroll.get()
                && glib::monotonic_time() >= app.view.regrab_until.get();
            // you scrolled (wheel, scrollbar, keys): the cursor goes with you
            if !app.view.in_layout.get() && !app.view.scrolling_self.get() && !app.view.opening_scroll.get() {
                app.view.grab_pending.set(true);
            }
            if user_scroll && a.value() < 400.0 && a.upper() > a.page_size() {
                app.load_older();
            }
            if app.pinned() {
                app.maybe_mark_read(); // scrolled down to what arrived
            }
            app.update_jump();
        });
    }
    {
        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let app = app.clone();
        scroll.connect_scroll(move |_, _, _| {
            app.view.hold_read.set(false);
            app.view.regrab_until.set(0); // scrolling takes over from a scroll the app started
            app.view.opening_scroll.set(false);
            // and tries a page that failed again (offline, Meta is never there)
            if app.paging.load_failed.get() && !app.offline {
                app.retry_load();
            }
            glib::Propagation::Proceed
        });
        scroller.add_controller(scroll);
    }
    {
        // the list laid out again: rows or the view changed size. The value
        // can't be set here: the list ignores changes while it updates its
        // adjustment and undoes them at its next layout. So right after.
        // Skip during `opening_scroll`: `GtkListView::scroll_to` already anchors
        // Frame 1 itself, and a `Priority::HIGH` `keep_cursor()` would trigger a
        // redundant second layout pass before paint.
        let app = app.clone();
        scroller.vadjustment().connect_changed(move |a| {
            if !app.view.opening_scroll.get() && !app.view.in_layout.replace(true) {
                let app = app.clone();
                glib::idle_add_local_full(glib::Priority::HIGH, move || {
                    app.view.in_layout.set(false);
                    if glib::monotonic_time() >= app.view.regrab_until.get() && !app.view.grab_pending.get() {
                        app.keep_cursor();
                    }
                    glib::ControlFlow::Break
                });
            }
            // a chat too short to scroll never sends a scroll event: keep loading
            // older pages while it doesn't fill the view (deferred past layout so
            // mutating the model doesn't trigger a second layout pass mid-frame)
            if !app.messages.borrow().is_empty()
                && a.upper() <= a.page_size()
                && a.upper() > 0.0
                && a.page_size() > 0.0
                && !app.current.borrow().is_empty()
                && app.paging.shown_gen.get() == app.paging.gen.get()
                && !app.paging.loading.get()
                && !app.paging.no_more.get()
                && !app.paging.load_failed.get()
            {
                let app = app.clone();
                let gen = app.paging.gen.get();
                glib::idle_add_local_once(move || {
                    if app.paging.gen.get() == gen {
                        let a = app.view.scroller.vadjustment();
                        if a.upper() <= a.page_size() && a.upper() > 0.0 && a.page_size() > 0.0 {
                            app.load_older();
                        }
                    }
                });
            }
            app.update_jump(); // rows measured: what's below the view may have changed
        });
    }
}

// Lays out the message box's area and wires up typing, sending, the
// @mention list, pasting and attaching.
fn composer(app: &Rc<App>) {
    let c = &app.compose;
    let text = &c.text;
    let text_scroll = gtk::ScrolledWindow::builder().child(text).propagate_natural_height(true).max_content_height(160).hscrollbar_policy(gtk::PolicyType::Never).hexpand(true).build();
    // a TextView has no placeholder of its own
    let placeholder = gtk::Label::new(Some("Message…"));
    placeholder.add_css_class("placeholder");
    placeholder.set_can_target(false);
    placeholder.set_halign(gtk::Align::Start);
    placeholder.set_valign(gtk::Align::Center);
    let text_area = gtk::Overlay::new();
    text_area.set_child(Some(&text_scroll));
    text_area.add_overlay(&placeholder);
    text.buffer().connect_changed(move |b| placeholder.set_visible(b.char_count() == 0));
    // Enter sends the text; the Send button with an empty box sends the quick emoji
    let submit = {
        let app = app.clone();
        move |from_button: bool| {
            let b = app.compose.text.buffer();
            let mut s = b.text(&b.start_iter(), &b.end_iter(), false).to_string();
            let files = app.has_attachments();
            if s.trim().is_empty() && from_button && !files {
                s = app.quick_emoji();
            }
            if (!s.trim().is_empty() || files) && !app.current.borrow().is_empty() {
                b.set_text("");
                app.compose.picker.popdown();
                app.send(emojify_last(&s)); // a ":)" right before Enter
            }
        }
    };
    let cancel_reply = gtk::Button::with_label("✕");
    cancel_reply.add_css_class("flat");
    {
        let app = app.clone();
        cancel_reply.connect_clicked(move |_| app.set_reply(None));
    }
    c.reply_bar.append(&cancel_reply);
    {
        let app = app.clone();
        text.buffer().connect_changed(move |_| app.update_picker());
    }
    {
        // moving the cursor (arrows, Home/End, a click) re-checks for "@"
        let app = app.clone();
        text.buffer().connect_mark_set(move |b, _, mark| {
            if *mark == b.get_insert() {
                app.update_picker();
            }
        });
    }
    {
        // leaving the composer closes the list, except for a click on the list itself
        let over_list = gtk::EventControllerMotion::new();
        c.picker_list.add_controller(over_list.clone());
        let focus = gtk::EventControllerFocus::new();
        let app = app.clone();
        focus.connect_leave(move |_| {
            if !over_list.contains_pointer() {
                app.compose.picker.popdown();
            }
        });
        text.add_controller(focus);
    }
    {
        // keys belong to the input method while it's composing
        let app = app.clone();
        text.connect_preedit_changed(move |_, s| app.compose.composing.set(!s.is_empty()));
    }
    {
        let picker = c.picker.clone();
        app.win.connect_destroy(move |_| picker.unparent());
    }
    {
        let app = app.clone();
        c.picker_list.connect_row_activated(move |_, row| app.pick(row.index() as usize));
    }
    {
        let submit = submit.clone();
        c.send_button.connect_clicked(move |_| submit(true));
    }
    {
        let app = app.clone();
        text.buffer().connect_changed(move |_| {
            app.update_send_button();
            app.update_fx_bar();
        });
    }
    text.add_controller(composer_keys(app, submit));
    wire_paste(app);
    let attach_button = gtk::Button::with_label("📎");
    attach_button.add_css_class("flat");
    attach_button.set_valign(gtk::Align::End);
    attach_button.set_tooltip_text(Some("Attach files (or paste or drop them)"));
    {
        let app = app.clone();
        attach_button.connect_clicked(move |_| {
            let (app, key) = (app.clone(), app.current.borrow().clone());
            let win = app.win.clone();
            gtk::FileDialog::builder().title("Attach files").modal(true).build().open_multiple(Some(&win), gio::Cancellable::NONE, move |r| {
                let Ok(list) = r else {
                    app.compose.text.grab_focus(); // cancelled
                    return;
                };
                let files = (0..list.n_items()).filter_map(|i| list.item(i).and_downcast::<gio::File>()).filter_map(|f| f.path()).collect();
                app.attach(&key, files);
            });
        });
    }
    let input_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    input_row.append(&attach_button);
    input_row.append(&emoji_button(text));
    input_row.append(&text_area);
    input_row.append(&c.send_button);
    // many attachments scroll sideways instead of widening the window
    let strip_scroll = gtk::ScrolledWindow::builder().child(&c.attach_strip).vscrollbar_policy(gtk::PolicyType::Never).propagate_natural_height(true).build();
    c.attach_strip.bind_property("visible", &strip_scroll, "visible").sync_create().build();
    c.area.append(&c.reply_bar);
    c.area.append(&strip_scroll);
    c.area.append(&app.fx.bar);
    c.area.append(&input_row);
}

// Ctrl+V of local files or of a picture attaches them; text pastes as usual.
fn wire_paste(app: &Rc<App>) {
    let app = app.clone();
    app.compose.text.clone().connect_paste_clipboard(move |tv| {
        let clip = tv.clipboard();
        let formats = clip.formats().union_deserialize_types();
        let files = formats.contains_type(gdk::FileList::static_type());
        let picture = formats.contains_type(gdk::Texture::static_type());
        let has_text = formats.contains_type(glib::Type::STRING);
        if !files && !picture {
            return;
        }
        tv.stop_signal_emission_by_name("paste-clipboard");
        let (app, tv, key) = (app.clone(), tv.clone(), app.current.borrow().clone());
        glib::spawn_future_local(async move {
            let mut uris = None;
            if files {
                let list = clip.read_value_future(gdk::FileList::static_type(), glib::Priority::DEFAULT).await;
                if let Some(list) = list.ok().and_then(|v| v.get::<gdk::FileList>().ok()) {
                    let paths: Vec<_> = list.files().iter().filter_map(|f| f.path()).collect();
                    if !paths.is_empty() {
                        return app.attach(&key, paths);
                    }
                    // links, not files: they paste as text
                    uris = Some(list.files().iter().map(|f| f.uri().to_string()).collect::<Vec<_>>().join("\n"));
                }
            }
            let text = if has_text { clip.read_text_future().await.ok().flatten().map(|t| t.to_string()) } else { None };
            // copied text often brings a picture of itself along, and a
            // browser's "Copy Image" brings the image's address
            if picture && text.as_deref().is_none_or(is_single_url) {
                match clip.read_texture_future().await {
                    Ok(Some(t)) => return app.attach_picture(&key, &t),
                    _ => app.notice("Couldn't read the copied picture", true),
                }
            }
            if let Some(t) = text.or(uris) {
                insert_text(&tv, &t);
            }
        });
    });
}

// Files dropped anywhere on the conversation are attached; capture phase, or
// the message box would take them as text. Dragged links arrive as non-local
// files: they go into the message box as text.
fn file_drop(app: &Rc<App>) -> gtk::DropTarget {
    let drop = gtk::DropTarget::new(gdk::FileList::static_type(), gdk::DragAction::COPY);
    drop.set_propagation_phase(gtk::PropagationPhase::Capture);
    let app = app.clone();
    drop.connect_drop(move |_, v, _, _| {
        let Ok(list) = v.get::<gdk::FileList>() else { return false };
        let paths: Vec<_> = list.files().iter().filter_map(|f| f.path()).collect();
        if paths.is_empty() {
            insert_text(&app.compose.text, &list.files().iter().map(|f| f.uri().to_string()).collect::<Vec<_>>().join("\n"));
        } else {
            let key = app.current.borrow().clone();
            app.attach(&key, paths);
        }
        true
    });
    drop
}

// Courier owns its look: GTK's built-in theme underneath, our stylesheet above the
// user's gtk.css (KDE injects its colours there), dark or light decided here
// from the desktop's preference.
fn load_style(display: &gdk::Display) {
    let settings = gtk::Settings::default().unwrap();
    // KDE writes only the older prefer-dark key to settings.ini; GTK 4.20+
    // also exposes gtk-interface-color-scheme, queried dynamically so builds
    // against GTK 4.18 (Debian Trixie) work without compile-time 4.20 symbols.
    let scheme_prop = settings.find_property("gtk-interface-color-scheme");
    let scheme_dark = scheme_prop.as_ref().is_some_and(|p| {
        let Some(cls) = glib::EnumClass::with_type(p.value_type()) else { return false };
        let val = settings.property_value(p.name());
        // SAFETY: `val` holds the enum type described by `p.value_type()`.
        let raw = unsafe { glib::gobject_ffi::g_value_get_enum(val.as_ptr()) };
        cls.value(raw).is_some_and(|v| v.nick() == "dark")
    });
    #[allow(deprecated)]
    let dark = settings.is_gtk_application_prefer_dark_theme() || scheme_dark;
    settings.set_gtk_theme_name(Some("Default"));
    if let Some(p) = &scheme_prop {
        if let Some(val) = glib::EnumClass::with_type(p.value_type()).and_then(|c| c.to_value_by_nick(if dark { "dark" } else { "light" })) {
            settings.set_property_from_value(p.name(), &val);
        }
    } else {
        #[allow(deprecated)]
        settings.set_gtk_application_prefer_dark_theme(dark);
    }
    // built in, so a copied binary never pairs with a stale style.css on disk
    let css_text = include_str!("../../style.css");
    let css_text = if dark { css_text } else { css_text.split("/* dark */").next().unwrap_or_default() };
    let css = gtk::CssProvider::new();
    css.load_from_string(css_text);
    gtk::style_context_add_provider_for_display(display, &css, gtk::STYLE_PROVIDER_PRIORITY_USER + 1);
}

// The chat list's rows.
fn thread_factory(app: &Rc<App>) -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    let for_setup = app.clone();
    f.connect_setup(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        // the row's contents are swapped in place when its chat changes
        let holder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        // clicking the open chat closes it (and clicking again reopens, which
        // also retries a load that failed)
        let click = gtk::GestureClick::new();
        let (app, weak) = (for_setup.clone(), item.downgrade());
        click.connect_released(move |_, n_press, _, _| {
            if n_press != 1 {
                return; // a double-click opens, and doesn't close again
            }
            let o = weak.upgrade().and_then(|i| i.item()).and_downcast::<glib::BoxedAnyObject>();
            if let Some(o) = o {
                let key = o.borrow::<Thread>().key.clone();
                if key == *app.current.borrow() {
                    app.close_thread();
                } else {
                    app.open_thread(key);
                }
            }
        });
        holder.add_controller(click);
        let menu_click = gtk::GestureClick::new();
        menu_click.set_button(gdk::BUTTON_SECONDARY);
        let (app, weak) = (for_setup.clone(), item.downgrade());
        menu_click.connect_pressed(move |g, _, x, y| {
            let o = weak.upgrade().and_then(|i| i.item()).and_downcast::<glib::BoxedAnyObject>();
            if let (Some(o), Some(w)) = (o, g.widget()) {
                let key = o.borrow::<Thread>().key.clone();
                app.chat_menu(&w, x, y, key);
            }
            g.set_state(gtk::EventSequenceState::Claimed);
        });
        holder.add_controller(menu_click);
        item.set_child(Some(&holder));
    });
    let for_bind = app.clone();
    f.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let o = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
        let holder = item.child().and_downcast::<gtk::Box>().unwrap();
        let t = o.borrow::<Thread>();
        for_bind.side.rows.borrow_mut().insert(t.key.clone(), holder.downgrade());
        fill_thread_row(&for_bind, &holder, &t);
    });
    let app = app.clone();
    f.connect_unbind(move |_, item| {
        let item = item.downcast_ref::<gtk::ListItem>().unwrap();
        let holder = item.child().and_downcast::<gtk::Box>().unwrap();
        if let Some(o) = item.item().and_downcast::<glib::BoxedAnyObject>() {
            let key = o.borrow::<Thread>().key.clone();
            let mut rows = app.side.rows.borrow_mut();
            if rows.get(&key).and_then(|w| w.upgrade()).is_some_and(|h| h == holder) {
                rows.remove(&key);
            }
        }
        while let Some(c) = holder.first_child() {
            holder.remove(&c);
        }
    });
    f
}

// The conversation's rows: widget trees are built once per pool item in
// connect_setup, updated in place on connect_bind, and only dynamic children
// (media/players, reactions, seen-by) are cleared on connect_unbind.
fn message_factory(app: &Rc<App>) -> gtk::SignalListItemFactory {
    let f = gtk::SignalListItemFactory::new();
    let slots: Rc<RefCell<HashMap<usize, Rc<MessageRowSlot>>>> = Rc::default();
    {
        let (app, slots) = (app.clone(), slots.clone());
        f.connect_setup(move |_, item| {
            crate::perf::add_setup();
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            item.set_activatable(false);
            item.set_focusable(false);
            let slot = Rc::new(MessageRowSlot::new(&app));
            item.set_child(Some(&slot.root));
            slots.borrow_mut().insert(item.as_ptr() as usize, slot);
        });
    }
    {
        let (app, slots) = (app.clone(), slots.clone());
        f.connect_bind(move |_, item| {
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            let slot = slots.borrow().get(&(item.as_ptr() as usize)).cloned().unwrap();
            let o = item.item().and_downcast::<glib::BoxedAnyObject>().unwrap();
            app.view.bound_slots.borrow_mut().insert(o.as_ptr() as usize, slot.clone());
            let row = o.borrow::<Row>();
            slot.bind(&app, &row.kind, None);
        });
    }
    {
        let (app, slots) = (app.clone(), slots.clone());
        f.connect_unbind(move |_, item| {
            crate::perf::add_unbind();
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            if let Some(slot) = slots.borrow().get(&(item.as_ptr() as usize)).cloned() {
                if let Some(o) = item.item().and_downcast::<glib::BoxedAnyObject>() {
                    let ptr = o.as_ptr() as usize;
                    let mut bound = app.view.bound_slots.borrow_mut();
                    if bound.get(&ptr).is_some_and(|s| Rc::ptr_eq(s, &slot)) {
                        bound.remove(&ptr);
                    }
                }
                slot.unbind(&app);
            }
        });
    }
    {
        let slots = slots.clone();
        f.connect_teardown(move |_, item| {
            crate::perf::add_teardown();
            let item = item.downcast_ref::<gtk::ListItem>().unwrap();
            slots.borrow_mut().remove(&(item.as_ptr() as usize));
        });
    }
    f
}

// What shows while no chat is open: where to start, and the keys worth knowing.
fn start_page() -> gtk::Box {
    let page = gtk::Box::new(gtk::Orientation::Vertical, 16);
    page.add_css_class("start");
    page.set_halign(gtk::Align::Center);
    page.set_valign(gtk::Align::Center);
    let pick = gtk::Label::new(Some("Pick a chat"));
    pick.add_css_class("pick");
    page.append(&pick);
    let keys = gtk::Grid::builder().row_spacing(4).column_spacing(16).build();
    keys.add_css_class("keys");
    let list = [("Ctrl+K", "Search chats"), ("Alt+↑ / Alt+↓", "Previous / next chat"), ("↑", "From an empty message box: reply or react"), ("Esc", "Close the chat")];
    for (i, (k, what)) in list.into_iter().enumerate() {
        let k = gtk::Label::new(Some(k));
        k.set_xalign(1.0);
        let what = gtk::Label::new(Some(what));
        what.set_xalign(0.0);
        keys.attach(&k, 0, i as i32, 1, 1);
        keys.attach(&what, 1, i as i32, 1, 1);
    }
    page.append(&keys);
    page
}

// The emoji chooser button; a picked emoji goes in at the cursor.
//
// Filling the chooser measures every emoji in two fonts: the label's, and
// GSK's unhinted copy for the text node bounds (style.css keeps GTK's measure
// of the unparented label from adding a third). With a COLRv1 emoji font each
// measure renders the glyph, so the first open kept the main thread busy for
// about a second and grew memory by about 400 MB of glyph cache. So the
// chooser is built once the user starts writing a message, and its emoji are
// measured in idle time before it opens; sessions that never write a message
// don't pay for it.
fn emoji_button(text: &gtk::TextView) -> gtk::MenuButton {
    let button = gtk::MenuButton::builder().child(&gtk::Label::new(Some("🙂"))).valign(gtk::Align::End).build();
    button.add_css_class("flat");
    {
        let text = text.clone();
        button.set_create_popup_func(move |button| {
            add_emoji_chooser(button, &text);
        });
    }
    let started = Cell::new(false);
    let weak = button.downgrade();
    let view = text.downgrade(); // the view owns the buffer
    text.buffer().connect_changed(move |b| {
        if started.get() || b.char_count() == 0 {
            return;
        }
        started.set(true);
        let (Some(button), Some(view)) = (weak.upgrade(), view.upgrade()) else { return };
        // opened before the first keystroke: the open measured it all
        if button.popover().is_some() {
            return;
        }
        warm_emoji(add_emoji_chooser(&button, &view));
    });
    button
}

fn add_emoji_chooser(button: &gtk::MenuButton, text: &gtk::TextView) -> gtk::EmojiChooser {
    if let Some(chooser) = button.popover().and_downcast::<gtk::EmojiChooser>() {
        return chooser;
    }
    let chooser = gtk::EmojiChooser::new();
    let text = text.clone();
    chooser.connect_emoji_picked(move |_, e| {
        text.buffer().insert_at_cursor(e);
        text.grab_focus();
    });
    button.set_popover(Some(&chooser));
    chooser
}

// Measures the chooser's emoji labels the way its first layout and snapshot
// will, a few per idle call, so the open finds those glyphs in cairo's cache.
// Runs at low priority, after GTK's own fill (a default-priority idle).
fn warm_emoji(chooser: gtk::EmojiChooser) {
    let mut labels: Option<Vec<gtk::Label>> = None;
    let mut next = 0;
    glib::idle_add_local_full(glib::Priority::LOW, move || {
        // shown: its first frame measured every emoji, so the rest is done
        if chooser.is_mapped() {
            return glib::ControlFlow::Break;
        }
        let labels = labels.get_or_insert_with(|| emoji_labels(chooser.upcast_ref()));
        let start = std::time::Instant::now();
        while next < labels.len() && start.elapsed() < std::time::Duration::from_millis(2) {
            let label = &labels[next];
            // A hidden popover's labels keep the font they had before they
            // were styled until the chooser is first shown, so measure a copy
            // laid out in a context made from the label's current style.
            let layout = gtk::pango::Layout::new(&label.create_pango_context());
            layout.set_attributes(label.attributes().as_ref());
            layout.set_text(&label.text());
            layout.pixel_extents(); // the label's measure
            gtk::Snapshot::new().append_layout(&layout, &gdk::RGBA::BLACK); // the text node's bounds
            next += 1;
        }
        if next < labels.len() { glib::ControlFlow::Continue } else { glib::ControlFlow::Break }
    });
}

// The labels inside the chooser's emoji buttons (CSS name "emoji"), in the
// chooser's order, so the first sections are measured first.
fn emoji_labels(root: &gtk::Widget) -> Vec<gtk::Label> {
    fn walk(w: &gtk::Widget, out: &mut Vec<gtk::Label>) {
        let mut child = w.first_child();
        while let Some(c) = child {
            if c.css_name() == "emoji" {
                out.extend(c.first_child().and_downcast::<gtk::Label>());
            } else {
                walk(&c, out);
            }
            child = c.next_sibling();
        }
    }
    let mut out = Vec::new();
    walk(root, &mut out);
    out
}

// The message box's keys: the @mention list, Escape, ↑ into the messages,
// emoticons on space, Enter to send.
fn composer_keys(app: &Rc<App>, submit: impl Fn(bool) + 'static) -> gtk::EventControllerKey {
    let keys = gtk::EventControllerKey::new();
    let app = app.clone();
    keys.connect_key_pressed(move |_, key, _, mods| {
        if app.compose.composing.get() {
            return glib::Propagation::Proceed;
        }
        let enter = key == gdk::Key::Return || key == gdk::Key::KP_Enter;
        // the @mention list: arrows move, Enter/Tab pick, Escape closes
        if app.compose.picker.is_visible() {
            let sel = app.compose.picker_list.selected_row().map_or(0, |r| r.index());
            let n = app.compose.picked.borrow().len() as i32;
            let mv = |to: i32| app.compose.picker_list.select_row(app.compose.picker_list.row_at_index(to.rem_euclid(n.max(1))).as_ref());
            match key {
                gdk::Key::Down => mv(sel + 1),
                gdk::Key::Up => mv(sel - 1),
                gdk::Key::Tab | gdk::Key::Return | gdk::Key::KP_Enter => app.pick(sel as usize),
                gdk::Key::Escape => app.compose.picker.popdown(),
                _ => return glib::Propagation::Proceed,
            }
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Escape {
            // cancels a reply, else jumps to the latest message, else closes the chat
            if app.compose.reply_to.borrow().is_some() {
                app.set_reply(None);
            } else if !app.pinned() {
                app.scroll_to_latest();
                app.view.esc_scrolled_at.set(glib::monotonic_time());
            } else if glib::monotonic_time() - app.view.esc_scrolled_at.get() > 600_000 {
                // not right after an Escape that scrolled: a double tap or a held key stays
                app.close_thread();
            }
            return glib::Propagation::Stop;
        }
        if key == gdk::Key::Up && app.compose.text.buffer().char_count() == 0 {
            // an empty box: ↑ walks into the messages
            let last = app.messages.borrow().last().map(|m| m.id.clone());
            if let Some(id) = last {
                app.focus_row(&id);
                return glib::Propagation::Stop;
            }
        }
        if key == gdk::Key::space && !mods.contains(gdk::ModifierType::CONTROL_MASK) {
            // ":)" then a space gives 🙂
            let buf = app.compose.text.buffer();
            let cursor = buf.iter_at_mark(&buf.get_insert());
            let mut line = cursor;
            line.set_line_offset(0);
            let before = buf.text(&line, &cursor, false).to_string();
            let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
            if let Some(e) = emoticon(word) {
                let mut start = buf.iter_at_offset(cursor.offset() - word.chars().count() as i32);
                let mut end = cursor;
                buf.delete(&mut start, &mut end);
                buf.insert(&mut start, e);
            }
        }
        if enter && !mods.contains(gdk::ModifierType::SHIFT_MASK) {
            submit(false);
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    keys
}

// Ctrl+K: chat search; Alt+↑/↓: previous/next chat; typing anywhere outside a
// text field goes to the message box.
fn add_window_keys(app: &Rc<App>, win: &gtk::ApplicationWindow, search: &gtk::SearchEntry, side: &gtk::Box) {
    let keys = gtk::EventControllerKey::new();
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let (a1, search) = (app.clone(), search.clone());
    keys.connect_key_pressed(move |_, k, _, mods| {
        // these would move the focus to the chat behind the video
        if super::widgets::video_open() {
            return glib::Propagation::Proceed;
        }
        let ctrl = mods.contains(gdk::ModifierType::CONTROL_MASK);
        let alt = mods.contains(gdk::ModifierType::ALT_MASK);
        if ctrl && (k == gdk::Key::k || k == gdk::Key::K) {
            search.grab_focus();
            search.select_region(0, -1);
            return glib::Propagation::Stop;
        }
        if alt && (k == gdk::Key::Up || k == gdk::Key::Down) {
            a1.switch_chat(if k == gdk::Key::Up { -1 } else { 1 });
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    win.add_controller(keys);
    // this one runs after the focused widget (bubble phase), so rows, buttons
    // and entries keep their keys
    let keys = gtk::EventControllerKey::new();
    let (app, win2, side2) = (app.clone(), win.clone(), side.clone());
    keys.connect_key_pressed(move |_, k, _, mods| {
        let focus = GtkWindowExt::focus(&win2);
        let elsewhere = focus.is_some_and(|f| f.is::<gtk::Text>() || f.is::<gtk::TextView>() || f.is::<gtk::Button>() || f.is_ancestor(&side2) || f.ancestor(gtk::Popover::static_type()).is_some());
        let plain = !mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK | gdk::ModifierType::SUPER_MASK);
        if let Some(c) = k.to_unicode().filter(|c| !c.is_control() && plain && !elsewhere && !app.current.borrow().is_empty()) {
            app.compose.text.grab_focus();
            app.compose.text.buffer().insert_at_cursor(&c.to_string());
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    win.add_controller(keys);
}

// Text into the message box at the cursor, over any selection, as a paste does.
fn insert_text(tv: &gtk::TextView, text: &str) {
    let buf = tv.buffer();
    buf.delete_selection(true, tv.is_editable());
    buf.insert_interactive_at_cursor(text, tv.is_editable());
    tv.scroll_mark_onscreen(&buf.get_insert());
    tv.grab_focus();
}
