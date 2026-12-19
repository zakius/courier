// The open conversation's list: building its rows, scrolling, keyboard focus
// on messages, and when the chat counts as read.
use super::*;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

impl App {
    // Shows the single shared floating action bar over `log_area` for a sent
    // message row, building its 7 buttons lazily on first use.
    pub(super) fn show_hover_actions(self: &Rc<Self>, msg: Rc<Message>, anchor: glib::WeakRef<gtk::Widget>, row: glib::WeakRef<gtk::Box>, mine: bool) {
        self.view.hover_gen.set(self.view.hover_gen.get().wrapping_add(1));
        // nothing to reply or react to before it's sent
        if msg.state != Pending::No {
            self.hide_hover_actions();
            return;
        }
        widgets::ensure_action_buttons(self);
        *self.view.hover_target.borrow_mut() = Some(HoverTarget { msg, anchor, row, mine });
        if !self.view.actions_bar.is_visible() {
            self.view.actions_bar.set_visible(true);
        }
        self.view.log_area.queue_allocate();
    }

    pub(super) fn hide_hover_actions(&self) {
        self.view.hover_gen.set(self.view.hover_gen.get().wrapping_add(1));
        *self.view.hover_target.borrow_mut() = None;
        if self.view.actions_bar.is_visible() {
            self.view.actions_bar.set_visible(false);
        }
    }

    // Deferred hide on pointer leave so crossing from a row onto `actions_bar`
    // (or onto another row) keeps the bar visible without flicker.
    pub(super) fn maybe_hide_hover_actions(self: &Rc<Self>, row: glib::WeakRef<gtk::Box>) {
        let gen = self.view.hover_gen.get();
        let app = self.clone();
        glib::idle_add_local_once(move || {
            if app.view.hover_gen.get() != gen {
                return;
            }
            if app.view.actions_hover.contains_pointer() {
                return;
            }
            if row.upgrade().is_some_and(|r| r.has_focus()) {
                return;
            }
            app.hide_hover_actions();
        });
    }

    // Frees dynamic media/videos/reactions/seen widgets on currently bound slots
    // without splicing the ListStore down (avoiding slot teardown thrashing).
    fn clear_bound_slots(&self) {
        self.hide_hover_actions();
        let slots: Vec<Rc<widgets::MessageRowSlot>> = self.view.bound_slots.borrow().values().cloned().collect();
        for slot in slots {
            slot.unbind(self);
        }
        self.view.row_widgets.borrow_mut().clear();
        self.view.slots_dirty.set(true);
    }

    // Rebuilds the list view from `messages`, touching only rows that changed:
    // the common head and tail stay, so the scroll position and widgets do.
    pub(super) fn sync(self: &Rc<Self>) {
        let t_sync = if crate::perf::enabled() { glib::monotonic_time() } else { 0 };
        let key = self.current.borrow().clone();
        self.compose.area.set_visible(!key.is_empty());
        self.view.chat_stack.set_visible_child_name(if key.is_empty() { "start" } else { "chat" });
        let ms = self.messages.borrow();
        if key.is_empty() {
            drop(ms);
            if !self.view.slots_dirty.get() {
                self.clear_bound_slots();
            }
            if t_sync != 0 {
                crate::perf::add_sync(glib::monotonic_time() - t_sync);
            }
            return;
        }
        if ms.is_empty() {
            // offline, Meta is never asked: what's stored is all there is
            let failed = self.paging.load_failed.get() && !self.paging.loading.get();
            let (text, show_retry) = match () {
                _ if self.paging.no_more.get() => ("No messages", false),
                _ if failed && self.offline => ("No messages saved here", false),
                _ if failed => ("Couldn't load messages ·", true),
                _ => ("Loading messages…", false),
            };
            self.view.empty_label.set_text(text);
            self.view.empty_retry.set_visible(show_retry);
            self.view.content_stack.set_visible_child_name("empty");
            drop(ms);
            if !self.view.slots_dirty.get() {
                self.clear_bound_slots();
            }
            if t_sync != 0 {
                crate::perf::add_sync(glib::monotonic_time() - t_sync);
            }
            return;
        }
        self.view.content_stack.set_visible_child_name("list");
        let thread = self.thread(&key);
        let group = thread.as_ref().is_some_and(|t| t.is_group());
        let me = self.me.borrow().clone();
        let mut days = DayContext::now();
        let mut rows = Vec::with_capacity(ms.len() + 8);
        // the last real message at or before each member's read position
        let mut seen: HashMap<String, Vec<Reader>> = HashMap::new();
        if let Some(t) = thread {
            for r in t.readers {
                if let Some(m) = ms.iter().rev().find(|m| m.state == Pending::No && m.ts <= r.ts) {
                    seen.entry(m.id.clone()).or_default().push(r);
                }
            }
        }
        // offline, Meta is never asked: what's stored is all there is
        let failed = self.paging.load_failed.get() && !self.paging.loading.get();
        let shown = self.paging.shown_gen.get() == self.paging.gen.get();
        let row = match () {
            _ if self.paging.loading.get() && shown => RowKind::Top("Loading older messages…".into()),
            _ if self.paging.no_more.get() => RowKind::Top("Beginning of conversation".into()),
            _ if failed && self.offline => RowKind::Top("No older messages saved here".into()),
            _ if failed => RowKind::Failed("Couldn't load older messages".into()),
            _ => RowKind::Top(String::new()),
        };
        let key = match &row {
            RowKind::Failed(t) => hash_simple(1, t),
            RowKind::Top(t) => hash_simple(2, t),
            _ => unreachable!(),
        };
        rows.push(Row { key, kind: row });
        let (new_from, flash) = (self.view.new_from.get(), self.view.flash.borrow().clone());
        let msg_days: Vec<i32> = ms.iter().map(|m| days.day_of(m.ts)).collect();
        let mut divider = false;
        let mut last_day = 0;
        for (i, m) in ms.iter().enumerate() {
            let day = msg_days[i];
            if day != last_day {
                let label = days.day_label(m.ts); // "Today" turns into "Yesterday" at midnight
                rows.push(Row { key: hash_day(day, &label), kind: RowKind::Day(label) });
                last_day = day;
            }
            if !divider && new_from.is_some_and(|nf| m.ts > nf && m.sender != me && m.state == Pending::No) {
                divider = true;
                rows.push(Row { key: hash_divider(), kind: RowKind::Divider });
            }
            // a run: one sender, one day, no pause of 10 minutes or more
            let same = |j: usize| {
                let o = &ms[j];
                o.sender == m.sender && msg_days[j] == day && (m.ts - o.ts).abs() < 10 * 60_000
            };
            let first = i == 0 || !same(i - 1);
            let last = i + 1 == ms.len() || !same(i + 1);
            let mine = m.sender == me || m.state != Pending::No;
            let seen = seen.remove(&m.id).unwrap_or_default();
            let flash = flash == m.id;
            let newest = i + 1 == ms.len();
            let key = hash_msg(m, first, last, group, mine, &seen, flash, newest);
            rows.push(Row { key, kind: RowKind::Msg { m: Rc::clone(m), first, last, group, seen, flash, newest } });
        }
        drop(ms);
        let hidden_key = hash_hidden();
        let n = self.view.msgs.n_items() as usize;
        let dirty = self.view.slots_dirty.replace(false);
        let old: Vec<u64> = (0..n)
            .map(|i| self.view.msgs.item(i as u32).and_downcast::<glib::BoxedAnyObject>().map(|o| o.borrow::<Row>().key).unwrap_or_default())
            .collect();
        let new_real: Vec<u64> = rows.iter().map(|r| r.key).collect();
        let plan = plan_sync(&old, &new_real, hidden_key, SLOT_POOL_CAP, dirty);
        let n = if plan.trim_tail_hidden > 0 {
            let keep = n - plan.trim_tail_hidden;
            self.view.msgs.splice(keep as u32, plan.trim_tail_hidden as u32, &[] as &[glib::BoxedAnyObject]);
            keep
        } else {
            n
        };
        if plan.pad_hidden > 0 {
            rows.resize_with(rows.len() + plan.pad_hidden, || Row { key: hidden_key, kind: RowKind::Hidden });
        }
        let (head, tail) = (plan.head, plan.tail);
        let (old_mid, new_mid) = (n - head - tail, rows.len() - head - tail);
        let refocus = self.view.log.focus_child().is_some().then(|| self.view.focused.borrow().clone()).filter(|id| !id.is_empty()).map(|id| {
            // a pending row becomes its echo: same otid, new id
            match id.strip_prefix("pending:") {
                Some(otid) => self.messages.borrow().iter().find(|m| m.otid == otid).map(|m| m.id.clone()).unwrap_or(id),
                None => id,
            }
        });
        let mut changed = rows.drain(head..rows.len() - tail);
        // grow or shrink first, then update overlapping rows in place: GTK keeps
        // the row you are reading by position (so a prepended page doesn't move
        // the view), and mutating existing BoxedAnyObject items avoids GtkListView
        // tearing down and re-creating GtkListItem widget trees across switches.
        if new_mid > old_mid {
            let extra: Vec<glib::BoxedAnyObject> = changed.by_ref().take(new_mid - old_mid).map(glib::BoxedAnyObject::new).collect();
            self.view.msgs.splice(head as u32, 0, &extra);
        } else if old_mid > new_mid {
            self.view.msgs.splice(head as u32, (old_mid - new_mid) as u32, &[] as &[glib::BoxedAnyObject]);
        }
        let at = head as u32 + (new_mid.saturating_sub(old_mid)) as u32;
        for (idx, new_row) in changed.enumerate() {
            if let Some(obj) = self.view.msgs.item(at + idx as u32).and_downcast::<glib::BoxedAnyObject>() {
                *obj.borrow_mut::<Row>() = new_row;
                let slot = self.view.bound_slots.borrow().get(&(obj.as_ptr() as usize)).cloned();
                if let Some(slot) = slot {
                    slot.bind(self, &obj.borrow::<Row>().kind, Some(&mut days));
                }
            }
        }
        // a rebuilt or shifted row loses keyboard focus; put it back on the same message
        if let Some(id) = refocus {
            let lost = self.view.log.focus_child().is_none();
            let shifted = !lost && *self.view.focused.borrow() != id && self.messages.borrow().iter().any(|m| m.id == id);
            if lost || shifted {
                match self.view.row_widgets.borrow().get(&id).and_then(|w| w.upgrade()) {
                    Some(w) => {
                        w.grab_focus();
                    }
                    None if lost => self.focus_row_later(&id),
                    None => {}
                }
            }
        }
        if t_sync != 0 {
            crate::perf::add_sync(glib::monotonic_time() - t_sync);
        }
    }

    // "↓" when scrolled far up, "↓ 3 new" while unread messages are below the
    // view. Judged after the next layout: while the view moves, rows still
    // have their old positions.
    pub(super) fn update_jump(&self) {
        self.view.jump_dirty.set(true);
        if !self.view.jump_idle.replace(true) {
            glib::idle_add_local_once(|| {
                if let Some(app) = APP.with(|a| a.borrow().clone()) {
                    app.view.jump_idle.set(false);
                    app.show_jump();
                }
            });
        }
    }

    pub(super) fn show_jump(&self) {
        if self.current.borrow().is_empty() || self.messages.borrow().is_empty() {
            if self.view.jump.is_visible() {
                self.view.jump.set_visible(false);
            }
            return;
        }
        let a = self.view.scroller.vadjustment();
        let far = a.upper() - a.value() - a.page_size() > 300.0;
        let n = self.unread_below();
        let vis = far || n > 0;
        if self.view.jump.is_visible() != vis {
            self.view.jump.set_visible(vis);
        }
        if vis {
            let label = if n > 0 { format!("↓ {n} new") } else { "↓".into() };
            if self.view.jump.label().as_deref() != Some(label.as_str()) {
                self.view.jump.set_label(&label);
            }
        }
    }

    // Unread messages from others below the last one on screen.
    pub(super) fn unread_below(&self) -> usize {
        let Some(t) = self.thread(&self.current.borrow()) else { return 0 };
        let me = self.me.borrow().clone();
        let ms = self.messages.borrow();
        let unread = |m: &&Rc<Message>| m.sender != me && m.state == Pending::No && m.ts > t.last_read;
        match ms.iter().rposition(|m| self.on_screen(&m.id)) {
            Some(i) => ms[i + 1..].iter().filter(unread).count(),
            None => 0, // nothing measured yet
        }
    }

    pub(super) fn scroll_to_latest(self: &Rc<Self>) {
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
        self.view.regrab_until.set(glib::monotonic_time() + 400_000); // the cursor lands with it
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
            self.view.regrab_until.set(glib::monotonic_time() + 400_000); // the cursor lands with it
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
        if self.messages.borrow().is_empty() {
            return true;
        }
        let a = self.view.scroller.vadjustment();
        a.value() + a.page_size() >= a.upper() - 8.0 // as grab_cursor judges it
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
            if !unread_visible(&app.messages.borrow(), &me, t.last_read, |id| app.on_screen(id)) {
                return;
            }
            call_bg(app.tx.clone(), json!({"op": "read", "thread": key, "through": t.last_activity}), None);
        });
        *self.view.read_timer.borrow_mut() = Some(id);
    }

    // Count of visible (non-Hidden) rows in the message ListStore.
    pub(super) fn active_row_count(&self) -> u32 {
        let mut n = self.view.msgs.n_items();
        while n > 0 {
            let is_hidden = self.view.msgs
                .item(n - 1)
                .and_downcast::<glib::BoxedAnyObject>()
                .is_some_and(|o| matches!(o.borrow::<Row>().kind, RowKind::Hidden));
            if !is_hidden {
                break;
            }
            n -= 1;
        }
        n
    }

    // To the newest message, and the cursor to the very bottom: caught up.
    pub(super) fn scroll_to_end(&self) {
        self.view.cursor.replace(None);
        self.view.regrab_until.set(0);
        if self.messages.borrow().is_empty() {
            return;
        }
        self.keep_cursor();
        let n = self.view.msgs.n_items();
        if n > 0 {
            self.view.log.scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
        }
    }

    // Takes the cursor from where the view is now: the very bottom when it's
    // there, else under the lowest message row that's fully on screen.
    pub(super) fn grab_cursor(&self) {
        if self.messages.borrow().is_empty() {
            return;
        }
        let a = self.view.scroller.vadjustment();
        if a.value() + a.page_size() >= a.upper() - 8.0 {
            if self.view.cursor.replace(None).is_none() {
                return;
            }
            // the list then keeps its own anchor at the bottom (it aligns it
            // by the scroll position as of a value change): growth there
            // pushes up in the same frame, before keep_cursor would
            let v = a.value();
            self.view.scrolling_self.set(true);
            a.set_value(v - 1.0);
            a.set_value(v);
            self.view.scrolling_self.set(false);
            return;
        }
        let page = a.page_size();
        let mut best: Option<(String, f64)> = None; // id, bottom
        for (id, w) in self.view.row_widgets.borrow().iter() {
            let Some((top, bottom)) = w.upgrade().and_then(|w| self.row_span(&w)) else { continue };
            if top >= -1.0 && bottom <= page + 1.0 && best.as_ref().is_none_or(|b| bottom > b.1) {
                best = Some((id.clone(), bottom));
            }
        }
        // none fully on screen (one taller than the view): the lowest one showing
        if best.is_none() {
            for (id, w) in self.view.row_widgets.borrow().iter() {
                let Some((top, bottom)) = w.upgrade().and_then(|w| self.row_span(&w)) else { continue };
                if top < page && bottom > 0.0 && best.as_ref().is_none_or(|b| bottom > b.1) {
                    best = Some((id.clone(), bottom));
                }
            }
        }
        // nothing measured yet: keep the cursor there was
        let Some((id, bottom)) = best else { return };
        self.view.cursor.replace(Some((id, page - bottom)));
        // the list's own anchor on that row too, once scrolling stops (during
        // it, the anchor would pull the next wheel step back): the list keeps
        // the rows around its anchor built, and a row with no widget can't be
        // put back after the view shrinks
        if let Some(t) = self.view.anchor_timer.take() {
            t.remove();
        }
        let t = glib::timeout_add_local_once(Duration::from_millis(200), || {
            let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
            app.view.anchor_timer.take();
            let cursor = app.view.cursor.borrow().clone();
            let Some((id, _)) = cursor else { return };
            // only while it's fully on screen, where scroll_to moves nothing
            let page = app.view.scroller.vadjustment().page_size();
            let row = app.view.row_widgets.borrow().get(&id).and_then(|w| w.upgrade());
            let shown = row.and_then(|w| app.row_span(&w)).is_some_and(|(top, bottom)| top >= 0.0 && bottom <= page);
            if let Some(pos) = app.row_of(&id).filter(|_| shown) {
                app.view.log.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
            }
        });
        *self.view.anchor_timer.borrow_mut() = Some(t);
    }

    // Puts the cursor back where it was after rows or the view changed size:
    // what's above it moves, it doesn't.
    pub(super) fn keep_cursor(&self) {
        if self.messages.borrow().is_empty() {
            return;
        }
        let a = self.view.scroller.vadjustment();
        let cursor = self.view.cursor.borrow().clone();
        let target = match cursor {
            None => a.upper() - a.page_size(),
            Some((id, gap)) => {
                let row = self.view.row_widgets.borrow().get(&id).and_then(|w| w.upgrade());
                let Some((_, bottom)) = row.and_then(|w| self.row_span(&w)) else {
                    // a message that's gone (a send's echo has a new id) or the
                    // placeholder of an open at "New messages": from what's there now.
                    // One just not built yet is kept until it is.
                    if !self.messages.borrow().iter().any(|m| m.id == id) {
                        self.grab_cursor();
                    }
                    return;
                };
                a.value() + bottom - (a.page_size() - gap)
            }
        };
        let target = target.clamp(0.0, (a.upper() - a.page_size()).max(0.0));
        if (target - a.value()).abs() >= 1.0 {
            self.view.scrolling_self.set(true);
            a.set_value(target);
            self.view.scrolling_self.set(false);
        }
    }

    // Where a message's whole list row (with its reactions and seen-by) is in
    // the view, while it's on screen or kept near it.
    fn row_span(&self, w: &gtk::Box) -> Option<(f64, f64)> {
        if !w.is_mapped() {
            return None;
        }
        let mut item: gtk::Widget = w.clone().upcast();
        while let Some(p) = item.parent() {
            if p == self.view.log.clone().upcast::<gtk::Widget>() {
                break;
            }
            item = p;
        }
        let b = item.compute_bounds(&self.view.scroller)?;
        Some((b.y() as f64, (b.y() + b.height()) as f64))
    }
}

fn unread_visible(messages: &[Rc<Message>], me: &str, last_read: i64, visible: impl Fn(&str) -> bool) -> bool {
    if messages.is_empty() {
        return false;
    }
    // Activity can also be an edit, reaction or our own message.
    messages.iter().rev().find(|m| m.sender != me && m.ts > last_read).is_none_or(|m| visible(&m.id))
}

fn hash_simple(tag: u8, text: &str) -> u64 {
    let mut h = DefaultHasher::new();
    tag.hash(&mut h);
    text.hash(&mut h);
    h.finish()
}

fn hash_day(day: i32, label: &str) -> u64 {
    let mut h = DefaultHasher::new();
    3u8.hash(&mut h);
    day.hash(&mut h);
    label.hash(&mut h);
    h.finish()
}

// Maximum number of ListView row shells kept alive across chat switches via
// trailing RowKind::Hidden placeholders (zero cached data; avoids teardown/setup
// churn and double layout passes when switching between chats of varying lengths).
const SLOT_POOL_CAP: usize = 24;

fn hash_divider() -> u64 {
    let mut h = DefaultHasher::new();
    4u8.hash(&mut h);
    h.finish()
}

fn hash_hidden() -> u64 {
    let mut h = DefaultHasher::new();
    6u8.hash(&mut h);
    h.finish()
}

// Hashes every field that affects how a message row renders (skipping CDN URL
// strings which are re-signed on refetch, hashing only whether a source exists).
#[allow(clippy::too_many_arguments)]
fn hash_msg(m: &Message, first: bool, last: bool, group: bool, mine: bool, seen: &[Reader], flash: bool, newest: bool) -> u64 {
    let mut h = DefaultHasher::new();
    5u8.hash(&mut h);
    m.id.hash(&mut h);
    m.otid.hash(&mut h);
    m.state.hash(&mut h);
    m.thread_key.hash(&mut h);
    m.sender.hash(&mut h);
    m.sender_name.hash(&mut h);
    (!m.sender_pic.is_empty()).hash(&mut h);
    m.ts.hash(&mut h);
    m.text.hash(&mut h);
    m.media.len().hash(&mut h);
    for a in &m.media {
        a.kind.hash(&mut h);
        a.mime.hash(&mut h);
        a.w.hash(&mut h);
        a.h.hash(&mut h);
        a.title.hash(&mut h);
        a.href.hash(&mut h);
        a.name.hash(&mut h);
        a.desc.hash(&mut h);
        (!a.url.is_empty()).hash(&mut h);
        (!a.wa.is_empty()).hash(&mut h);
    }
    m.reactions.len().hash(&mut h);
    for r in &m.reactions {
        r.actor.hash(&mut h);
        r.emoji.hash(&mut h);
    }
    m.mentions.len().hash(&mut h);
    for mn in &m.mentions {
        mn.id.hash(&mut h);
        mn.o.hash(&mut h);
        mn.l.hash(&mut h);
    }
    m.effects.len().hash(&mut h);
    for ef in &m.effects {
        ef.o.hash(&mut h);
        ef.l.hash(&mut h);
        ef.emoji.hash(&mut h);
    }
    m.reply.is_some().hash(&mut h);
    if let Some(r) = &m.reply {
        r.id.hash(&mut h);
        r.sender.hash(&mut h);
        r.sender_name.hash(&mut h);
        r.text.hash(&mut h);
    }
    m.files.len().hash(&mut h);
    for f in &m.files {
        f.hash(&mut h);
    }
    first.hash(&mut h);
    last.hash(&mut h);
    group.hash(&mut h);
    mine.hash(&mut h);
    seen.len().hash(&mut h);
    for r in seen {
        r.name.hash(&mut h);
        r.picture.hash(&mut h);
    }
    flash.hash(&mut h);
    newest.hash(&mut h);
    h.finish()
}

// Lengths of the shared head and tail of two key lists, not overlapping.
fn common_ends<T: PartialEq>(old: &[T], new: &[T]) -> (usize, usize) {
    let head = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[head..].iter().rev().zip(new[head..].iter().rev()).take_while(|(a, b)| a == b).count();
    (head, tail)
}

#[derive(Debug, PartialEq, Eq)]
struct SyncPlan {
    trim_tail_hidden: usize,
    pad_hidden: usize,
    head: usize,
    tail: usize,
}

// Plans how to update the ListStore while keeping up to `pool_cap` row shells
// alive via trailing Hidden placeholders across chat switches, without breaking
// tail-anchoring on same-chat prepends (`load_older`).
fn plan_sync(old: &[u64], new_real: &[u64], hidden_key: u64, pool_cap: usize, dirty: bool) -> SyncPlan {
    let old_len = old.len();
    let old_real_len = old.iter().rposition(|&k| k != hidden_key).map_or(0, |i| i + 1);
    let old_hidden = old_len - old_real_len;
    let pool_target = old_len.min(pool_cap);
    let pad_hidden = pool_target.saturating_sub(new_real.len());

    let same_tail_prepend = !dirty
        && old_hidden > pad_hidden
        && old_real_len > 0
        && new_real.len() > old_real_len
        && old[old_real_len - 1] == new_real[new_real.len() - 1];
    let trim_tail_hidden = if same_tail_prepend { old_hidden - pad_hidden } else { 0 };

    if dirty {
        return SyncPlan { trim_tail_hidden: 0, pad_hidden, head: 0, tail: 0 };
    }

    let eff_old = &old[..old_len - trim_tail_hidden];
    let (head, tail) = if pad_hidden == 0 {
        common_ends(eff_old, new_real)
    } else {
        let mut new_keys = Vec::with_capacity(new_real.len() + pad_hidden);
        new_keys.extend_from_slice(new_real);
        new_keys.resize(new_real.len() + pad_hidden, hidden_key);
        common_ends(eff_old, &new_keys)
    };
    SyncPlan { trim_tail_hidden, pad_hidden, head, tail }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_depends_on_the_last_incoming_row_even_without_scrolling() {
        let msg = |id: &str, sender: &str, ts: i64| {
            Rc::new(serde_json::from_value::<Message>(json!({"id": id, "threadKey": "7", "sender": sender, "ts": ts})).unwrap())
        };
        let rows = [msg("first", "2", 10), msg("last", "2", 20), msg("mine", "1", 30)];
        assert!(unread_visible(&rows, "1", 0, |id| id == "last"));
        assert!(!unread_visible(&rows, "1", 0, |id| id == "first"));
        assert!(unread_visible(&rows, "1", 20, |_| false));
        assert!(!unread_visible(&[], "1", 0, |_| true));
    }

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

    #[test]
    fn plan_sync_keeps_stable_pool_across_switches_without_splicing() {
        let h = hash_hidden();
        // Initial open: 0 -> 14 rows (no padding)
        let chat_a: Vec<u64> = (1..=14).collect();
        let p = plan_sync(&[], &chat_a, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 0, head: 0, tail: 0 });

        // Switch from 14 -> 8 rows: pads 6 Hidden so old_mid == new_mid (zero splice!)
        let chat_b: Vec<u64> = (101..=108).collect();
        let p = plan_sync(&chat_a, &chat_b, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 6, head: 0, tail: 0 });
        assert_eq!(chat_a.len() - p.head - p.tail, chat_b.len() + p.pad_hidden - p.head - p.tail);

        // Switch from 8+6H -> 12+2H: reuses trailing 2H in tail, zero splice!
        let mut old_b = chat_b.clone();
        old_b.resize(14, h);
        let chat_c: Vec<u64> = (201..=212).collect();
        let p = plan_sync(&old_b, &chat_c, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 2, head: 0, tail: 2 });
        assert_eq!(old_b.len() - p.head - p.tail, chat_c.len() + p.pad_hidden - p.head - p.tail);

        // Switch from 50 real rows (scrolled deep) -> 10 rows: trims down to pool_cap (24)
        let deep: Vec<u64> = (1..=50).collect();
        let small: Vec<u64> = (301..=310).collect();
        let p = plan_sync(&deep, &small, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 14, head: 0, tail: 0 });
        assert_eq!(small.len() + p.pad_hidden, 24);
    }

    #[test]
    fn plan_sync_preserves_tail_on_prepend_and_reuses_hidden_on_append() {
        let h = hash_hidden();
        // Currently 4 real rows + 6 Hidden = 10 slots
        let old = vec![1, 2, 3, 4, h, h, h, h, h, h];

        // load_older prepends 10 older rows (exceeds pool -> trim all 6H so rows 2..=4 stay in tail)
        let mut prepended_big: Vec<u64> = vec![99]; // updated Top
        prepended_big.extend(50..60);
        prepended_big.extend([2, 3, 4]);
        let p = plan_sync(&old, &prepended_big, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 6, pad_hidden: 0, head: 0, tail: 3 });

        // load_older prepends 2 older rows (still fits in pool -> trim 2H, keep 4H + rows 2..=4 in tail)
        let prepended_small = vec![99, 50, 51, 2, 3, 4];
        let p = plan_sync(&old, &prepended_small, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 2, pad_hidden: 4, head: 0, tail: 7 });

        // Live message arrives at end: overwrites first Hidden slot in place (zero splice!)
        let appended = vec![1, 2, 3, 40, 5]; // 4 became 40 (newest changed), 5 appended
        let p = plan_sync(&old, &appended, h, 24, false);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 5, head: 3, tail: 5 });
        assert_eq!(old.len() - p.head - p.tail, appended.len() + p.pad_hidden - p.head - p.tail);

        // Dirty slots after close_thread: rebinds all slots in place without splicing
        let p = plan_sync(&old, &appended, h, 24, true);
        assert_eq!(p, SyncPlan { trim_tail_hidden: 0, pad_hidden: 5, head: 0, tail: 0 });
    }
}
