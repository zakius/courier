// The open conversation's list: building its rows, scrolling, keyboard focus
// on messages, and when the chat counts as read.
use super::*;

impl App {
    // Rebuilds the list view from `messages`, touching only rows that changed:
    // the common head and tail stay, so the scroll position and widgets do.
    pub(super) fn sync(&self) {
        let key = self.current.borrow().clone();
        let thread = self.thread(&key);
        let group = thread.as_ref().is_some_and(|t| t.is_group());
        let me = self.me.borrow().clone();
        let ms = self.messages.borrow();
        let mut rows = Vec::with_capacity(ms.len() + 8);
        self.compose.area.set_visible(!key.is_empty());
        self.view.chat_stack.set_visible_child_name(if key.is_empty() { "start" } else { "chat" });
        if !key.is_empty() {
            // the last real message at or before each member's read position
            let mut seen: HashMap<String, Vec<Reader>> = HashMap::new();
            for r in thread.as_ref().map(|t| t.readers.clone()).unwrap_or_default() {
                if let Some(m) = ms.iter().rev().find(|m| m.state == Pending::No && m.ts <= r.ts) {
                    seen.entry(m.id.clone()).or_default().push(r);
                }
            }
            // offline, Meta is never asked: what's stored is all there is
            let failed = self.paging.load_failed.get() && !self.paging.loading.get();
            let shown = self.paging.shown_gen.get() == self.paging.gen.get();
            let row = match () {
                _ if ms.is_empty() && self.paging.no_more.get() => RowKind::Empty("No messages".into()),
                _ if ms.is_empty() && failed && self.offline => RowKind::Empty("No messages saved here".into()),
                _ if ms.is_empty() && failed => RowKind::Failed("Couldn't load messages".into()),
                _ if ms.is_empty() => RowKind::Empty("Loading messages…".into()),
                _ if self.paging.loading.get() && shown => RowKind::Top("Loading older messages…".into()),
                _ if self.paging.no_more.get() => RowKind::Top("Beginning of conversation".into()),
                _ if failed && self.offline => RowKind::Top("No older messages saved here".into()),
                _ if failed => RowKind::Failed("Couldn't load older messages".into()),
                _ => RowKind::Top(String::new()),
            };
            let key = match &row {
                RowKind::Empty(t) => format!("empty {t}"),
                RowKind::Failed(t) => format!("failed {t}"),
                RowKind::Top(t) => format!("top {t}"),
                _ => unreachable!(),
            };
            rows.push(Row { key, kind: row });
            let (new_from, flash) = (self.view.new_from.get(), self.view.flash.borrow().clone());
            let mut divider = false;
            let mut last_day = String::new();
            for (i, m) in ms.iter().enumerate() {
                let day = day_of(m.ts);
                if day != last_day {
                    let label = day_label(m.ts); // "Today" turns into "Yesterday" at midnight
                    rows.push(Row { key: format!("day {day} {label}"), kind: RowKind::Day(label) });
                    last_day = day.clone();
                }
                if !divider && new_from.is_some_and(|nf| m.ts > nf && m.sender != me && m.state == Pending::No) {
                    divider = true;
                    rows.push(Row { key: "divider".into(), kind: RowKind::Divider });
                }
                // a run: one sender, one day, no pause of 10 minutes or more
                let same = |o: Option<&Message>| o.is_some_and(|o| o.sender == m.sender && day_of(o.ts) == day && (m.ts - o.ts).abs() < 10 * 60_000);
                let first = !same(i.checked_sub(1).and_then(|j| ms.get(j)));
                let last = !same(ms.get(i + 1));
                let mine = m.sender == me || m.state != Pending::No;
                let seen = seen.remove(&m.id).unwrap_or_default();
                let flash = flash == m.id;
                // everything the row shows (not media sources: CDN links are re-signed on refetch)
                let mut shown = m.clone();
                shown.sender_pic = (!shown.sender_pic.is_empty()).to_string();
                shown.media.iter_mut().for_each(|a| {
                    a.url = (!a.url.is_empty()).to_string();
                    a.wa = (!a.wa.is_empty()).to_string();
                });
                let seen_names: Vec<&str> = seen.iter().map(|r| r.name.as_str()).collect();
                let key = format!("{shown:?} {first} {last} {group} {mine} {seen_names:?} {flash}");
                rows.push(Row { key, kind: RowKind::Msg { m: m.clone(), first, last, group, seen, flash } });
            }
        }
        drop(ms);
        let n = self.view.msgs.n_items() as usize;
        let old: Vec<String> = (0..n)
            .map(|i| self.view.msgs.item(i as u32).and_downcast::<glib::BoxedAnyObject>().map(|o| o.borrow::<Row>().key.clone()).unwrap_or_default())
            .collect();
        let new: Vec<String> = rows.iter().map(|r| r.key.clone()).collect();
        let (head, tail) = common_ends(&old, &new);
        let (old_mid, new_mid) = (n - head - tail, rows.len() - head - tail);
        let refocus = self.view.log.focus_child().is_some().then(|| self.view.focused.borrow().clone()).filter(|id| !id.is_empty()).map(|id| {
            // a pending row becomes its echo: same otid, new id
            match id.strip_prefix("pending:") {
                Some(otid) => self.messages.borrow().iter().find(|m| m.otid == otid).map(|m| m.id.clone()).unwrap_or(id),
                None => id,
            }
        });
        let mut changed: Vec<glib::BoxedAnyObject> = rows.drain(head..rows.len() - tail).map(glib::BoxedAnyObject::new).collect();
        // grow or shrink first, then replace one for one: GTK keeps the row you
        // are reading by position, so a prepended page doesn't move the view
        if new_mid > old_mid {
            let extra: Vec<_> = changed.drain(..new_mid - old_mid).collect();
            self.view.msgs.splice(head as u32, 0, &extra);
        } else if old_mid > new_mid {
            self.view.msgs.splice(head as u32, (old_mid - new_mid) as u32, &[] as &[glib::BoxedAnyObject]);
        }
        let at = head as u32 + (new_mid.saturating_sub(old_mid)) as u32;
        if !changed.is_empty() {
            self.view.msgs.splice(at, changed.len() as u32, &changed);
        }
        // a rebuilt row loses keyboard focus; put it back on the same message
        if let Some(id) = refocus.filter(|_| self.view.log.focus_child().is_none()) {
            // the visible rows are rebuilt by the splice: focus the new one now, without scrolling
            match self.view.row_widgets.borrow().get(&id).and_then(|w| w.upgrade()) {
                Some(w) => {
                    w.grab_focus();
                }
                None => self.focus_row_later(&id),
            }
        }
    }

    // "↓" when scrolled far up, "↓ 3 new" while unread messages are below the
    // view. Judged after the next layout: while the view moves, rows still
    // have their old positions.
    pub(super) fn update_jump(&self) {
        glib::idle_add_local_once(|| {
            if let Some(app) = APP.with(|a| a.borrow().clone()) {
                app.show_jump();
            }
        });
    }

    pub(super) fn show_jump(&self) {
        let a = self.view.scroller.vadjustment();
        let far = a.upper() - a.value() - a.page_size() > 300.0;
        let n = self.unread_below();
        self.view.jump.set_visible(!self.current.borrow().is_empty() && (far || n > 0));
        self.view.jump.set_label(&if n > 0 { format!("↓ {n} new") } else { "↓".into() });
    }

    // Unread messages from others below the last one on screen.
    pub(super) fn unread_below(&self) -> usize {
        let Some(t) = self.thread(&self.current.borrow()) else { return 0 };
        let me = self.me.borrow().clone();
        let ms = self.messages.borrow();
        let unread = |m: &&Message| m.sender != me && m.state == Pending::No && m.ts > t.last_read;
        match ms.iter().rposition(|m| self.on_screen(&m.id)) {
            Some(i) => ms[i + 1..].iter().filter(unread).count(),
            None => 0, // nothing measured yet
        }
    }

    pub(super) fn scroll_to_latest(self: &Rc<Self>) {
        self.view.hold_read.set(false);
        self.scroll_to_end();
        self.update_jump();
        self.maybe_mark_read();
    }

    // Whether a message's row is built and its bottom inside the visible part of the chat.
    pub(super) fn on_screen(&self, id: &str) -> bool {
        // a row the list keeps off screen keeps its old position, but isn't mapped
        let row = self.view.row_widgets.borrow().get(id).and_then(|w| w.upgrade()).filter(|w| w.is_mapped());
        let Some(b) = row.and_then(|w| w.compute_bounds(&self.view.scroller)) else { return false };
        let page = self.view.scroller.height() as f32;
        b.height() > 0.0 && b.y() + b.height() > 0.0 && b.y() + b.height() <= page + 1.0
    }

    // Scrolls a message into view and gives its row keyboard focus (once it's built).
    pub(super) fn focus_row(&self, id: &str) {
        let Some(pos) = self.row_of(id) else { return };
        self.view.at_end.set(false); // going elsewhere: growing rows mustn't pull it back down
        self.view.log.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
        self.focus_row_later(id);
    }

    // Focuses a message's row after the next layout builds it, unless focus has
    // moved on meanwhile (Escape, typing, a click) — then it's left alone.
    pub(super) fn focus_row_later(&self, id: &str) {
        if let Some(t) = self.view.focus_timer.take() {
            t.remove();
        }
        let id = id.to_string();
        let app = APP.with(|a| a.borrow().clone());
        let asked_from = GtkWindowExt::focus(&self.win); // the message box, for ↑ from there
        let t = glib::timeout_add_local_once(Duration::from_millis(40), move || {
            let Some(app) = app else { return };
            app.view.focus_timer.take();
            let now = GtkWindowExt::focus(&app.win);
            let free = now.is_none() || now == asked_from || now.is_some_and(|f| f.is_ancestor(&app.view.log));
            let row = app.view.row_widgets.borrow().get(&id).and_then(|w| w.upgrade());
            if let Some(w) = row.filter(|_| free) {
                w.grab_focus();
            }
        });
        *self.view.focus_timer.borrow_mut() = Some(t);
    }

    // Moves keyboard focus to the message before/after `id`; past the last one, to the composer.
    pub(super) fn focus_message(&self, id: &str, step: i32) {
        self.view.hold_read.set(false);
        let n = self.view.msgs.n_items();
        let Some(at) = self.row_of(id) else { return };
        let next = if step < 0 { (0..at).rev().find_map(|i| self.msg_id_at(i)) } else { (at + 1..n).find_map(|i| self.msg_id_at(i)) };
        match next {
            Some(id) => self.focus_row(&id),
            None if step > 0 => {
                self.compose.text.grab_focus();
            }
            None => {}
        }
    }

    // A reply quote's original: scroll to it and flash it briefly.
    pub(super) fn jump_to(self: &Rc<Self>, id: &str) {
        if !self.messages.borrow().iter().any(|m| m.id == id) {
            return self.notice("The quoted message isn't loaded; scroll up to find it", true);
        }
        *self.view.flash.borrow_mut() = id.to_string();
        self.sync();
        if let Some(pos) = self.row_of(id) {
            self.view.at_end.set(false); // going elsewhere: growing rows mustn't pull it back down
            self.view.log.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
        }
        if let Some(t) = self.view.flash_timer.take() {
            t.remove();
        }
        let app = self.clone();
        let t = glib::timeout_add_local_once(Duration::from_millis(1500), move || {
            app.view.flash_timer.take();
            app.view.flash.borrow_mut().clear();
            app.sync();
        });
        *self.view.flash_timer.borrow_mut() = Some(t);
    }

    // The id of the message shown in list row i, if that row is a message.
    pub(super) fn msg_id_at(&self, i: u32) -> Option<String> {
        let o = self.view.msgs.item(i).and_downcast::<glib::BoxedAnyObject>()?;
        let id = match &o.borrow::<Row>().kind {
            RowKind::Msg { m, .. } => Some(m.id.clone()),
            _ => None,
        };
        id
    }

    // The list row showing a message.
    pub(super) fn row_of(&self, id: &str) -> Option<u32> {
        (0..self.view.msgs.n_items()).find(|&i| self.msg_id_at(i).is_some_and(|m| m == id))
    }

    pub(super) fn pinned(&self) -> bool {
        let a = self.view.scroller.vadjustment();
        a.value() + a.page_size() >= a.upper() - 40.0
    }

    // Read receipts go out only while you can see the chat: the window
    // focused, and nothing new from others scrolled out of view.
    pub(super) fn maybe_mark_read(self: &Rc<Self>) {
        if let Some(id) = self.view.read_timer.take() {
            id.remove();
        }
        let app = self.clone();
        // a freshly opened chat's rows are first laid out at estimated heights, so
        // what looks on screen isn't settled yet: judge only once it has
        let since_shown = (glib::monotonic_time() - self.view.shown_at.get()) / 1000;
        let wait = (1500 - since_shown).max(600) as u64;
        let id = glib::timeout_add_local_once(Duration::from_millis(wait), move || {
            app.view.read_timer.take(); // fired; nothing left to cancel
            if app.view.hold_read.get() {
                return;
            }
            let key = app.current.borrow().clone();
            let Some(t) = app.thread(&key) else { return };
            // not before the chat's messages are actually on screen
            if app.paging.shown_gen.get() != app.paging.gen.get() {
                return;
            }
            if t.last_activity <= t.last_read || !app.win.is_active() || app.win.is_suspended() {
                return;
            }
            // the newest unread message from others must actually be on screen;
            // "scrolled to the bottom" alone can be briefly true while rows are measured
            let me = app.me.borrow().clone();
            let newest_unseen = app.messages.borrow().iter().rev().find(|m| m.sender != me && m.ts > t.last_read).map(|m| m.id.clone());
            if newest_unseen.is_some_and(|id| !app.on_screen(&id)) {
                return;
            }
            call_bg(app.tx.clone(), json!({"op": "read", "thread": key}), None);
        });
        *self.view.read_timer.borrow_mut() = Some(id);
    }

    // To the newest message, and kept there for a moment: new rows are laid
    // out at estimated heights first, and grow once measured.
    pub(super) fn scroll_to_end(&self) {
        self.view.follow_until.set(glib::monotonic_time() + 500_000);
        let log = self.view.log.clone();
        glib::idle_add_local_once(move || {
            let n = log.model().map_or(0, |m| m.n_items());
            if n > 0 {
                log.scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
            }
        });
    }
}

// Lengths of the shared head and tail of two key lists, not overlapping.
fn common_ends(old: &[String], new: &[String]) -> (usize, usize) {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    (head, tail)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn common_ends_finds_the_changed_middle() {
        let k = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(common_ends(&k(&["a", "b", "c"]), &k(&["a", "b", "c"])), (3, 0));
        assert_eq!(common_ends(&k(&["a", "b"]), &k(&["a", "b", "c"])), (2, 0)); // append
        assert_eq!(common_ends(&k(&["b", "c"]), &k(&["a", "b", "c"])), (0, 2)); // prepend a page
        assert_eq!(common_ends(&k(&["a", "x", "c"]), &k(&["a", "y", "c"])), (1, 1)); // one row changed
        assert_eq!(common_ends(&k(&["a", "a"]), &k(&["a"])), (1, 0)); // never overlaps
        assert_eq!(common_ends(&k(&[]), &k(&["a"])), (0, 0));
    }
}
