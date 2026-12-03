// The window's state, and what ties its parts together: events from the
// core, logging in, opening and closing a chat. What each part does is in
// its own file: sidebar (the chat list), paging (loading a chat's pages),
// view (the message list), compose (the message box), effects, widgets
// (rows and media) and window (building it all).
mod compose;
mod effects;
mod login;
mod paging;
mod sidebar;
mod view;
mod widgets;
mod window;

pub use window::build;

use crate::model::*;
use crate::mgccore::{call, call_bg, file_name, ListCall, local_media, ImageCache, ImageJob, Net, Source, MAX_ATTACHMENT, MAX_ATTACHMENTS};
use crate::text::*;
use gtk::{gdk, gio, glib, prelude::*};
use serde::de::DeserializeOwned;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;
use compose::confirm;
use widgets::{avatar, fill_thread_row, popup_menu};

thread_local! {
    pub static APP: RefCell<Option<Rc<App>>> = RefCell::default();
}

// One falling emoji of the word-effect rain.
struct RainDrop {
    label: gtk::Label,
    x: f64,
    delay: f64,
    dur: f64,
    spin: f64,
}

// One row of the chat view. `key` changes whenever the row would look
// different, so sync() can tell which rows need rebuilding.
struct Row {
    key: String,
    kind: RowKind,
}

enum RowKind {
    // "Loading older messages…" / "Beginning of conversation" above the first message
    Top(String),
    // a page that failed to load, with a Retry button
    Failed(String),
    Day(String),
    // "New messages", above the first one you hadn't read when the chat opened
    Divider,
    // first/last: position in a run of messages from one sender on one day;
    // seen: members whose read position is this message; flash: just jumped to
    // newest: the chat's last message, which keeps room for seen-by avatars
    Msg { m: Message, first: bool, last: bool, group: bool, seen: Vec<Reader>, flash: bool, newest: bool },
    // "Loading messages…" / "No messages" in an empty chat
    Empty(String),
}

pub struct App {
    tx: async_channel::Sender<Net>,
    pub win: gtk::ApplicationWindow,
    top: gtk::Overlay, // the window's content, with the video viewer over it
    stack: gtk::Stack, // the login page or the chats
    login: login::Page,
    relogin: login::Page, // above the chat list, when the session ends while the chats show
    offline: bool,
    me: RefCell<String>,
    current: RefCell<String>, // the open chat's key, empty for none
    // the open chat, sorted by (ts, id); the list view is rebuilt from it
    messages: RefCell<Vec<Message>>,
    unconfirmed: RefCell<HashMap<String, Vec<Message>>>, // per chat: sends not echoed back yet
    notice_bar: gtk::Box,
    notice_label: gtk::Label,
    notice_timer: RefCell<Option<glib::SourceId>>,
    side: Sidebar,
    pin: Pin,
    paging: Paging,
    view: ChatView,
    compose: Composer,
    fx: Effects,
    images: Images,
}

// The chat list beside the conversation.
struct Sidebar {
    threads: gio::ListStore, // every chat: pinned ones first, then newest activity first
    // Courier's own chat settings, never sent to Meta; None until loaded, so
    // a failed load can't lead to a save that wipes the stored list
    pins: RefCell<Option<Vec<String>>>, // pinned chats' keys, top first
    no_backfill: RefCell<Option<Vec<String>>>, // chats whose history isn't filled in automatically
    lists: mpsc::Sender<ListCall>, // loads and saves of those two, in order
    pins_saving: Cell<u32>,        // saves of the pins not answered yet
    fill_saving: Cell<u32>,        // and of no_backfill
    rows: RefCell<HashMap<String, glib::WeakRef<gtk::Box>>>, // chat key -> its row, while shown
    scroller: gtk::ScrolledWindow,
    selection: gtk::NoSelection, // the list as shown: filtered by the search
    search: gtk::SearchEntry,
    status: gtk::Label, // the connection's state, under the list
}

// The box above the chat list that asks for the encrypted-history PIN.
struct Pin {
    root: gtk::Box,
    err: gtk::Label,
    entry: gtk::PasswordEntry,
    go: gtk::Button, // "Unlock"
    tried: RefCell<String>,
    refused: RefCell<Option<String>>, // a PIN Meta refused: never sent twice
}

// Loading the open chat's pages. `gen` counts newest-page loads, so answers
// for a chat you've left are dropped; `shown_gen` is the one on screen.
struct Paging {
    gen: Cell<u64>,
    shown_gen: Cell<u64>,
    loading: Cell<bool>,
    no_more: Cell<bool>,
    load_failed: Cell<bool>, // the last page asked for didn't come; no more until Retry or a scroll
    meta_done: Cell<bool>,   // Meta said there's no older history
    empty_streak: Cell<u32>, // empty async answers from Meta in a row
    last_async: Cell<bool>,  // the last older-history answer arrives over the socket
    opening: Cell<bool>,     // the next newest page is the chat being opened
    last_meta: Cell<i64>,    // when Meta was last asked for older history (ms)
}

// The open conversation: its rows, where the view is, and what has focus.
struct ChatView {
    header: gtk::Label,
    header_lock: gtk::Label,
    chat_stack: gtk::Stack, // the start page, or the open chat
    msgs: gio::ListStore,   // the rows shown, built from `messages` by sync()
    log: gtk::ListView,
    scroller: gtk::ScrolledWindow,
    jump: gtk::Button,
    new_from: Cell<Option<i64>>, // your read position when the chat opened
    flash: RefCell<String>,      // message just jumped to from a reply quote
    flash_timer: RefCell<Option<glib::SourceId>>,
    focused: RefCell<String>, // id of the message row with keyboard focus
    row_widgets: RefCell<HashMap<String, glib::WeakRef<gtk::Box>>>, // message id -> its row, while shown
    focus_timer: RefCell<Option<glib::SourceId>>,
    read_timer: RefCell<Option<glib::SourceId>>,
    shown_at: Cell<i64>,        // when the open chat's first page was shown (monotonic µs)
    hold_read: Cell<bool>,      // opened at the divider, not interacted with yet
    // What stays put on screen when rows change height: a message whose row
    // (with its reactions and seen-by) ends this far above the bottom edge,
    // or None when caught up: then the list's very bottom stays put, and
    // anything new pushes the rest up. Only you move it, by scrolling,
    // jumping or sending.
    cursor: RefCell<Option<(String, f64)>>,
    regrab_until: Cell<i64>, // an app scroll is landing: until then each frame takes the cursor from it, and it isn't restored (monotonic µs)
    in_layout: Cell<bool>,   // the list is laying out: a scroll now is its own, not yours
    scrolling_self: Cell<bool>,
    // you scrolled: the cursor is taken once the rows are where the scroll
    // put them, after the next frame (until then their places are old)
    grab_pending: Cell<bool>,
    jump_dirty: Cell<bool>, // the jump button is judged again after the next frame, too
    anchor_timer: RefCell<Option<glib::SourceId>>, // puts the list's anchor on the cursor row once scrolling stops
    esc_scrolled_at: Cell<i64>, // when Escape last jumped to the latest message (monotonic µs)
}

// The message box and what goes out with the next message.
struct Composer {
    area: gtk::Box, // everything under the conversation; hidden while no chat is open
    text: gtk::TextView,
    send_button: gtk::Button,
    composing: Cell<bool>, // an input method has text in progress
    // per chat: unsent text and the people tagged in it
    drafts: RefCell<HashMap<String, (String, Vec<(String, String)>)>>,
    tags: RefCell<Vec<(String, String)>>, // (id, name) of the people tagged in the text
    reply_to: RefCell<Option<Message>>,
    reply_bar: gtk::Box,
    reply_label: gtk::Label,
    // the @mention list
    members: RefCell<HashMap<String, Vec<Member>>>,
    members_loading: RefCell<HashSet<String>>,
    picker: gtk::Popover,
    picker_list: gtk::ListBox,
    picked: RefCell<Vec<Member>>,
    picker_at: Cell<i32>, // char offset of the "@" being completed
    attachments: RefCell<HashMap<String, Vec<PathBuf>>>, // per chat: files to go with the next message
    attach_strip: gtk::Box,
    otid_last: Cell<i64>,
    otid_counter: Cell<i64>,
}

// Word effects: the chats' effect words and the emoji rain.
struct Effects {
    words: RefCell<HashMap<String, Vec<FxWord>>>, // per chat
    bar: gtk::Box,
    rained: RefCell<HashSet<String>>, // messages whose effect has played
    layer: gtk::Fixed,
    drops: RefCell<Vec<RainDrop>>,
    gen: Cell<u64>, // counts rains, so a newer one takes over
}

// Pictures: decoding jobs, the decoded cache, and who waits for what.
struct Images {
    scale: i32,
    jobs: mpsc::Sender<ImageJob>,
    cache: RefCell<ImageCache<gdk::Texture>>,
    waiting: RefCell<HashMap<String, Vec<(glib::WeakRef<gtk::Picture>, Option<Rc<dyn Fn()>>)>>>,
    trim_timer: RefCell<Option<glib::SourceId>>,
}

impl App {
    // A call to the core off the GTK thread; `failed` is sent if it fails.
    fn fetch<T: DeserializeOwned + Send + 'static>(&self, request: serde_json::Value, wrap: impl FnOnce(T) -> Net + Send + 'static, failed: Option<Net>) {
        let tx = self.tx.clone();
        std::thread::spawn(move || match call(request) {
            Ok(v) => {
                let _ = tx.send_blocking(wrap(v));
            }
            Err(_) => {
                if let Some(f) = failed {
                    let _ = tx.send_blocking(f);
                }
            }
        });
    }

    // Shows a picture in pic at w x h logical pixels; decoded once per size.
    fn image(&self, pic: &gtk::Picture, src: Source, w: i32, h: i32) {
        self.image_or(pic, src, w, h, None);
    }

    // The same, calling `failed` if the picture can't be had.
    fn image_or(&self, pic: &gtk::Picture, src: Source, w: i32, h: i32, failed: Option<Rc<dyn Fn()>>) {
        if matches!(&src, Source::Picture(url) if url.is_empty()) {
            return;
        }
        let key = format!("{w}x{h} {}", src.key());
        pic.set_widget_name(&key); // rows are recycled; a late image must match
        let cached = self.images.cache.borrow_mut().get(&key);
        if let Some(t) = cached {
            pic.set_paintable(Some(&t));
            return;
        }
        let mut waiting = self.images.waiting.borrow_mut();
        let list = waiting.entry(key.clone()).or_default();
        list.push((pic.downgrade(), failed));
        if list.len() == 1 {
            let _ = self.images.jobs.send((key, src, w * self.images.scale, h * self.images.scale));
        }
    }

    fn handle(self: &Rc<Self>, n: Net) {
        match n {
            Net::Started(Ok(me)) => {
                if !me.is_empty() {
                    self.show_chats(me); // what's stored shows while connecting
                }
                crate::mgccore::connect(self.tx.clone());
            }
            Net::Started(Err(e)) => self.login.failed(&e, false),
            Net::Account(me) => self.show_chats(me),
            Net::LoginNeeded(params) => self.need_login(params),
            Net::LoginFailed(e) => self.login_view().failed(&e, true),
            Net::Status(s) => {
                self.set_status(&s);
                self.login.status(&s);
            }
            Net::Error(e) => self.notice(&e, true),
            Net::History(st) => {
                let show = st == "pin-needed";
                if !show && GtkWindowExt::focus(&self.win).is_some_and(|f| f.is_ancestor(&self.pin.root)) {
                    self.side.search.grab_focus(); // keys typed for the PIN must not land in the composer
                }
                self.pin.root.set_visible(show);
            }
            Net::PinResult(err) => {
                if let Some(row) = self.pin.entry.parent() {
                    row.set_sensitive(true);
                }
                match err {
                    Some(e) => {
                        *self.pin.refused.borrow_mut() = Some(self.pin.tried.take());
                        self.pin.err.set_text(if e.is_empty() { "wrong PIN" } else { &e });
                        // back to the PIN only if you're still there (a late answer mustn't take the composer)
                        let focus = GtkWindowExt::focus(&self.win);
                        if focus.as_ref().is_none_or(|f| f.is_ancestor(&self.pin.root)) {
                            self.pin.entry.grab_focus();
                        }
                    }
                    None => {
                        self.pin.err.set_text("");
                        self.pin.entry.set_text("");
                        self.pin.root.set_visible(false);
                        self.notice("Encrypted history unlocked", false);
                        if !self.current.borrow().is_empty() {
                            self.load_newest(); // encrypted chats can page further now
                        }
                    }
                }
            }
            Net::Effects { key, list } => {
                self.fx.words.borrow_mut().insert(key, list);
                self.update_fx_bar();
            }
            Net::Keys { pins, saved, list } => self.got_list(pins, saved, list),
            Net::Threads(list) => {
                // 6 = folder rows, not chats
                let list: Vec<Thread> = list.into_iter().filter(|t| t.kind != 6).collect();
                self.set_threads(list);
            }
            Net::Event(ev) => match ev.kind.as_str() {
                "thread" => {
                    if let Some(t) = ev.thread.filter(|t| t.kind != 6) {
                        let current = t.key == *self.current.borrow();
                        self.upsert_thread(t);
                        if current {
                            self.sync(); // seen-by positions may have moved
                            self.update_send_button();
                            self.update_jump(); // the unread count below, once marked read
                            self.maybe_mark_read();
                        }
                    }
                }
                "status" => {
                    if let Some(st) = ev.status {
                        self.set_status(&st);
                    }
                }
                "history" => self.refresh_pin(),
                "lists" => self.load_lists(),
                "login" => {
                    if let Some(params) = ev.login {
                        self.need_login(params);
                    }
                }
                "message" => {
                    if let Some(m) = ev.message {
                        self.learn_fx(&m);
                        if !m.otid.is_empty() {
                            // the echo of a send: it's no longer waiting, whichever chat is open
                            for list in self.unconfirmed.borrow_mut().values_mut() {
                                confirm(list, |x| x.otid == m.otid);
                            }
                        }
                        if m.thread_key == *self.current.borrow() {
                            self.on_message(m);
                        }
                    }
                }
                _ => {}
            },
            Net::SendFailed { otid, why } => {
                let fail = |m: &mut Message| {
                    if m.otid == otid && m.state == Pending::Sending {
                        m.state = Pending::Failed;
                    }
                };
                self.unconfirmed.borrow_mut().values_mut().flatten().for_each(fail);
                self.messages.borrow_mut().iter_mut().for_each(fail);
                self.sync();
                self.notice(&format!("Not sent: {why}"), true);
            }
            Net::Saved(path) => match path {
                Some(p) => {
                    self.notice(&format!("Saved {}", p.display()), false);
                    gtk::FileLauncher::new(Some(&gio::File::for_path(&p))).open_containing_folder(Some(&self.win), gio::Cancellable::NONE, |_| {});
                }
                None => self.notice("Couldn't save the file", true),
            },
            Net::Members { key, list } => {
                self.compose.members_loading.borrow_mut().remove(&key);
                self.compose.members.borrow_mut().insert(key, list);
                if self.compose.text.has_focus() {
                    self.update_picker();
                }
            }
            Net::LoadFailed { gen } => {
                if gen != self.paging.gen.get() {
                    return;
                }
                self.paging.loading.set(false);
                self.paging.load_failed.set(true);
                self.sync();
                if self.paging.shown_gen.get() != gen {
                    // the chat isn't shown yet: keep trying while it's open
                    let app = self.clone();
                    glib::timeout_add_local_once(Duration::from_secs(3), move || {
                        if app.paging.gen.get() == gen && app.paging.shown_gen.get() != gen && !app.paging.loading.get() {
                            app.paging.load_failed.set(false);
                            app.fetch_newest(gen);
                            app.sync();
                        }
                    });
                }
            }
            Net::OlderFromMeta { gen, answer } => {
                if gen != self.paging.gen.get() {
                    return;
                }
                self.paging.loading.set(false);
                let Some((more, is_async)) = answer else {
                    // tried again on Retry or the next scroll, not in a loop
                    self.paging.load_failed.set(true);
                    self.sync();
                    return;
                };
                self.paging.meta_done.set(!more);
                self.paging.last_async.set(is_async);
                self.load_older(); // whatever Meta sent is in the local database now
            }
            Net::Messages { gen, older, list } => {
                if gen != self.paging.gen.get() {
                    return; // a page for a chat you've since left
                }
                self.paging.loading.set(false);
                self.paging.load_failed.set(false);
                if older && list.is_empty() {
                    self.older_ran_dry();
                    self.sync();
                    return;
                }
                if older {
                    self.paging.empty_streak.set(0);
                    self.paging.last_async.set(false);
                    self.merge(list);
                    self.sync();
                    return;
                }
                self.show_newest_page(gen, list);
            }
            Net::Image { key, pixels } => {
                let waiting = self.images.waiting.borrow_mut().remove(&key).unwrap_or_default();
                // a recycled row may show another picture by now
                let pics = waiting.into_iter().filter_map(|(w, failed)| w.upgrade().filter(|p| p.widget_name() == key).map(|p| (p, failed)));
                let Some(p) = pixels else {
                    pics.filter_map(|(_, failed)| failed).for_each(|f| f());
                    return;
                };
                let format = if p.alpha { gdk::MemoryFormat::R8g8b8a8 } else { gdk::MemoryFormat::R8g8b8 };
                let t = gdk::MemoryTexture::new(p.w, p.h, format, &p.bytes, p.stride).upcast::<gdk::Texture>();
                self.images.cache.borrow_mut().insert(key.clone(), t.clone(), p.bytes.len());
                for (p, _) in pics {
                    p.set_paintable(Some(&t));
                }
            }
        }
    }

    // Logged in (or the account is known from the database): the chats replace
    // the login page, loaded from what's stored while the core connects.
    fn show_chats(self: &Rc<Self>, me: String) {
        self.relogin.root.set_visible(false);
        if self.chats_shown() && *self.me.borrow() == me {
            return;
        }
        *self.me.borrow_mut() = me;
        self.stack.set_visible_child_name("chats");
        self.side.search.grab_focus();
        self.refresh_pin();
        self.load_lists();
        self.fetch(json!({"op": "threads"}), Net::Threads, Some(Net::Error("couldn't load the chats".into())));
    }

    fn chats_shown(&self) -> bool {
        self.stack.visible_child_name().is_some_and(|n| n == "chats")
    }

    // No session, or it ended. Chats already on screen stay readable, with
    // the login offered above the chat list; otherwise the login page shows.
    fn need_login(&self, params: serde_json::Value) {
        if self.chats_shown() {
            self.relogin.ask(params);
            self.relogin.root.set_visible(true);
        } else {
            self.stack.set_visible_child_name("login");
            self.login.ask(params);
            self.login.focus();
        }
    }

    // Where the login in progress reports back.
    fn login_view(&self) -> login::Page {
        if self.chats_shown() { self.relogin.clone() } else { self.login.clone() }
    }

    // The login button: the web view runs as its own process, so WebKit is
    // never part of this one. It leaves the session's cookies in a file only
    // we can read, written aside and renamed once complete.
    fn start_login(self: &Rc<Self>, params: serde_json::Value) {
        let view = self.login_view();
        let out = glib::user_runtime_dir().join(format!("courier-login-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&out);
        let _ = std::fs::remove_file(out.with_extension("part"));
        let helper = std::env::current_exe().map(|e| e.with_file_name("courier-login"));
        let proc = helper.map_err(|e| e.to_string()).and_then(|h| {
            let json = params.to_string();
            gio::Subprocess::newv(&[h.as_os_str(), json.as_ref(), out.as_os_str()], gio::SubprocessFlags::NONE).map_err(|e| e.to_string())
        });
        let proc = match proc {
            Ok(p) => p,
            Err(e) => return view.failed(&format!("can't open the login window: {e}"), true),
        };
        view.waiting(&proc);
        let app = self.clone();
        glib::spawn_future_local(async move {
            let _ = proc.wait_future().await;
            // nothing there if the window was closed first
            let cookies = std::fs::read(&out).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
            let _ = std::fs::remove_file(&out);
            match cookies {
                Some(c) if c.is_object() => {
                    view.busy("Checking the login…");
                    crate::mgccore::login(app.tx.clone(), c);
                }
                _ => view.failed("The login window was closed before the login finished.", true),
            }
        });
    }

    pub fn open_thread(self: &Rc<Self>, key: String) {
        if key == *self.current.borrow() {
            return;
        }
        self.set_header(self.thread(&key).as_ref());
        // each chat keeps its own draft
        let buf = self.compose.text.buffer();
        let draft = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
        let old = self.current.replace(key.clone());
        let tags = self.compose.tags.take();
        self.compose.drafts.borrow_mut().insert(old.clone(), (draft, tags));
        self.redraw_thread(&old);
        self.redraw_thread(&key);
        let (draft, tags) = self.compose.drafts.borrow().get(&key).cloned().unwrap_or_default();
        *self.compose.tags.borrow_mut() = tags;
        buf.set_text(&draft);
        self.set_reply(None);
        self.compose.picker.popdown();
        self.notice_bar.set_visible(false); // it was about the chat left
        self.compose.members.borrow_mut().remove(&key);
        self.load_members(&key); // for @mentions and who reacted
        // sends still waiting for their echo show right away, even if loading fails
        *self.messages.borrow_mut() = self.unconfirmed.borrow().get(&key).cloned().unwrap_or_default();
        self.paging.opening.set(true);
        // the divider goes above what you hadn't read yet
        self.view.new_from.set(self.thread(&key).filter(|t| t.last_activity > t.last_read).map(|t| t.last_read));
        self.view.flash.borrow_mut().clear();
        self.view.hold_read.set(false);
        self.view.cursor.replace(None); // a new chat starts at the bottom (a short one never scrolls)
        self.view.regrab_until.set(0);
        self.view.row_widgets.borrow_mut().retain(|_, w| w.upgrade().is_some());
        let k = key.clone();
        self.fetch(json!({"op": "effects", "thread": key}), move |list| Net::Effects { key: k, list }, None);
        self.show_attachments();
        self.update_send_button();
        self.update_jump();
        self.load_newest(); // first, so the render below says "Loading messages…" for this chat
        self.sync();
        // pick up whatever arrived while Courier wasn't running; it streams in as events
        call_bg(self.tx.clone(), json!({"op": "refresh", "thread": key, "seq": self.paging.gen.get()}), None);
        let text = self.compose.text.clone();
        glib::idle_add_local_once(move || {
            text.grab_focus();
        });
    }

    // Back to no chat open: nothing shown, nothing marked read. Its draft stays.
    pub fn close_thread(self: &Rc<Self>) {
        let old = self.current.borrow().clone();
        if old.is_empty() {
            return;
        }
        let buf = self.compose.text.buffer();
        let draft = buf.text(&buf.start_iter(), &buf.end_iter(), false).to_string();
        self.compose.drafts.borrow_mut().insert(old.clone(), (draft, self.compose.tags.take()));
        buf.set_text("");
        self.current.borrow_mut().clear();
        let gen = self.paging.gen.get() + 1;
        self.paging.gen.set(gen); // answers still on their way are dropped
        call_bg(self.tx.clone(), json!({"op": "refresh", "thread": "0", "seq": gen}), None);
        self.paging.loading.set(false);
        self.set_header(None);
        self.set_reply(None);
        self.compose.picker.popdown();
        self.messages.borrow_mut().clear();
        self.redraw_thread(&old);
        self.show_attachments();
        self.sync();
        self.update_jump();
        self.side.search.grab_focus();
    }

    // Merges messages into the open chat: same id replaces, an echo replaces
    // its pending bubble (matched by otid), and (ts, id) order is kept.
    fn merge(&self, list: Vec<Message>) {
        merge_into(&mut self.messages.borrow_mut(), list);
    }

    // A live message for the open chat. Reactions and edits re-send old
    // messages; ones older than what's loaded are left for scrolling back.
    fn on_message(&self, m: Message) {
        let loaded = self.messages.borrow().iter().any(|x| x.id == m.id || (!m.otid.is_empty() && x.otid == m.otid));
        let older = self.messages.borrow().iter().find(|x| x.state == Pending::No).is_some_and(|f| (m.ts, &m.id) < (f.ts, &f.id));
        if !loaded && older && !self.paging.no_more.get() {
            return;
        }
        let now = glib::real_time() / 1000;
        // effects play once, as a message arrives (not when history loads)
        if !m.effects.is_empty() && m.ts > now - 60_000 && self.fx.rained.borrow_mut().insert(m.id.clone()) {
            let mut emojis: Vec<String> = vec![];
            for e in &m.effects {
                if !emojis.contains(&e.emoji) {
                    emojis.push(e.emoji.clone());
                }
            }
            self.rain(&emojis);
        }
        // something you just sent (here or on another device) brings you down to it
        let mine_now = !loaded && m.sender == *self.me.borrow() && m.ts > now - 60_000;
        // a send's echo takes over its row under a new id: so does the cursor
        if let Some((cursor, _)) = self.view.cursor.borrow_mut().as_mut() {
            if !m.otid.is_empty() && cursor.strip_prefix("pending:") == Some(m.otid.as_str()) {
                *cursor = m.id.clone();
            }
        }
        self.merge(vec![m]);
        self.sync();
        // anything else stays where the cursor says
        if mine_now {
            self.scroll_to_end();
        }
        self.update_jump();
    }

    // The bar above the message box, for what an action did. An error stays
    // until closed or replaced; other news goes after a while.
    fn notice(&self, text: &str, error: bool) {
        if let Some(t) = self.notice_timer.take() {
            t.remove();
        }
        self.notice_label.set_text(text);
        if error {
            self.notice_bar.add_css_class("error");
        } else {
            self.notice_bar.remove_css_class("error");
            let app = APP.with(|a| a.borrow().clone());
            let id = glib::timeout_add_local_once(Duration::from_secs(8), move || {
                if let Some(app) = app {
                    app.notice_timer.take();
                    app.notice_bar.set_visible(false);
                }
            });
            *self.notice_timer.borrow_mut() = Some(id);
        }
        self.notice_bar.set_visible(true);
    }

    // The open chat's name over the conversation, with 🔒 for an encrypted one.
    fn set_header(&self, t: Option<&Thread>) {
        self.view.header.set_label(&t.map(|t| t.label()).unwrap_or_default());
        self.view.header_lock.set_visible(t.is_some_and(|t| t.is_e2ee()));
    }

    // "Alice, Bob +5": who reacted, as far as the chat's member list knows them.
    fn who_reacted(&self, ids: &[String]) -> String {
        let me = self.me.borrow().clone();
        let members = self.compose.members.borrow();
        let list = members.get(&*self.current.borrow());
        let mut names: Vec<String> = ids
            .iter()
            .filter_map(|id| if *id == me { Some("You".to_string()) } else { list?.iter().find(|m| m.id == *id).map(|m| m.name.clone()) })
            .collect();
        names.truncate(3);
        let more = ids.len() - names.len();
        match (names.is_empty(), more) {
            (true, 1) => "Someone".into(),
            (true, n) => format!("{n} people"),
            (false, 0) => names.join(", "),
            (false, n) => format!("{} +{n}", names.join(", ")),
        }
    }

    fn refresh_pin(&self) {
        self.fetch(json!({"op": "history"}), |v: serde_json::Value| Net::History(v["status"].as_str().unwrap_or_default().to_string()), None);
    }

    fn submit_pin(&self, pin: String) {
        // each wrong PIN uses up one of a few attempts: never twice the same one
        if self.pin.refused.borrow().as_deref() == Some(pin.as_str()) {
            self.pin.err.set_text("That PIN was refused; check it before trying again");
            return;
        }
        if let Some(row) = self.pin.entry.parent() {
            row.set_sensitive(false); // one check at a time
        }
        *self.pin.tried.borrow_mut() = pin.clone();
        self.pin.err.set_text("Checking…");
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let r = call::<serde_json::Value>(json!({"op": "pin", "pin": pin}));
            let _ = tx.send_blocking(Net::PinResult(r.err()));
        });
    }

    // Toggles your reaction: the same emoji again removes it.
    fn react(&self, m: &Message, emoji: &str) {
        let me = self.me.borrow().clone();
        let mine = m.reactions.iter().find(|r| r.actor == me).map(|r| r.emoji.as_str());
        let emoji = if mine == Some(emoji) { "" } else { emoji };
        call_bg(self.tx.clone(), json!({"op": "react", "msg": m.id, "emoji": emoji}), Some("Reaction failed"));
        self.compose.text.grab_focus();
    }

    // A minute after you leave the window, the cached message pictures are
    // freed, except the ones on screen: the window must look the same when
    // you return, even where a row was rebuilt meanwhile (one whose message
    // changed while the window was minimised rebinds on the first frame back).
    fn trim_when_away(self: &Rc<Self>) {
        if let Some(id) = self.images.trim_timer.take() {
            id.remove();
        }
        if self.win.is_active() {
            return;
        }
        let app = self.clone();
        let id = glib::timeout_add_local_once(Duration::from_secs(60), move || {
            app.images.trim_timer.take(); // fired; nothing left to cancel
            // the cache's own reference, plus a widget's or the last frame's
            app.images.cache.borrow_mut().drop_media(|t| t.ref_count() > 1);
        });
        *self.images.trim_timer.borrow_mut() = Some(id);
    }
}
