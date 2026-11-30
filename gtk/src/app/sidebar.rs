// The chat list: keeping its rows in step with the chats, and moving between chats.
use super::*;

impl App {
    // The sidebar keeps one object per chat for as long as the chat is listed:
    // GTK anchors the scroll position to those objects, so replacing them
    // (or removing and re-adding one) makes the list jump. Changes update the
    // object and its row in place, and a move is one splice of the same objects.
    pub(super) fn upsert_thread(&self, t: Thread) {
        if t.key == *self.current.borrow() {
            self.set_header(Some(&t));
        }
        let mut objs: Vec<glib::BoxedAnyObject> = (0..self.side.threads.n_items()).filter_map(|i| self.side.threads.item(i).and_downcast()).collect();
        let key = t.key.clone();
        let from = objs.iter().position(|o| o.borrow::<Thread>().key == key);
        let obj = match from {
            Some(i) => objs.remove(i),
            None => glib::BoxedAnyObject::new(t.clone()),
        };
        let to = objs.iter().position(|o| o.borrow::<Thread>().last_activity < t.last_activity).unwrap_or(objs.len());
        *obj.borrow_mut::<Thread>() = t;
        objs.insert(to, obj);
        let at_top = self.side_at_top();
        match from {
            None => self.side.threads.insert(to as u32, &objs[to]),
            Some(i) if i != to => {
                let (lo, hi) = (i.min(to), i.max(to));
                self.side.threads.splice(lo as u32, (hi - lo + 1) as u32, &objs[lo..=hi]);
            }
            // same place: still tell the list, so a search re-checks the new name
            Some(i) => self.side.threads.items_changed(i as u32, 1, 1),
        }
        self.redraw_thread(&key);
        self.keep_top(at_top);
    }

    // A full chat list from the core: chats already listed keep their objects.
    pub(super) fn set_threads(&self, list: Vec<Thread>) {
        let mut old: HashMap<String, glib::BoxedAnyObject> = HashMap::new();
        for i in 0..self.side.threads.n_items() {
            if let Some(o) = self.side.threads.item(i).and_downcast::<glib::BoxedAnyObject>() {
                let key = o.borrow::<Thread>().key.clone();
                old.insert(key, o);
            }
        }
        let mut objs = Vec::new();
        for t in list {
            match old.remove(&t.key) {
                Some(o) => {
                    *o.borrow_mut::<Thread>() = t;
                    objs.push(o);
                }
                None => objs.push(glib::BoxedAnyObject::new(t)),
            }
        }
        let at_top = self.side_at_top();
        self.side.threads.splice(0, self.side.threads.n_items(), &objs);
        let keys: Vec<String> = self.side.rows.borrow().keys().cloned().collect();
        for k in keys {
            self.redraw_thread(&k);
        }
        self.keep_top(at_top);
    }

    pub(super) fn side_at_top(&self) -> bool {
        self.side.scroller.vadjustment().value() < 1.0
    }

    // A list scrolled to the top stays there when a chat moves in above the
    // first row, instead of keeping that row in place and sliding down.
    pub(super) fn keep_top(&self, at_top: bool) {
        // setting the adjustment isn't enough: GTK re-applies its anchor row at the next layout
        let list = self.side.scroller.child().and_downcast::<gtk::ListView>();
        if let (true, Some(list)) = (at_top, list) {
            // the shown list, which a search can leave empty
            if list.model().is_some_and(|m| m.n_items() > 0) {
                list.scroll_to(0, gtk::ListScrollFlags::NONE, None);
            }
        }
    }

    // Rebuilds one chat's sidebar row, if it's shown, from its object.
    pub(super) fn redraw_thread(&self, key: &str) {
        let Some(holder) = self.side.rows.borrow().get(key).and_then(|w| w.upgrade()) else { return };
        let Some(t) = self.thread(key) else { return };
        fill_thread_row(self, &holder, &t);
    }

    // Alt+↑/↓: the chat above or below the open one in the (filtered) list.
    pub(super) fn switch_chat(self: &Rc<Self>, step: i32) {
        let Some(model) = self.side.selection.model() else { return };
        let n = model.n_items() as i32;
        let key = self.current.borrow().clone();
        let at = (0..n).find(|&i| model.item(i as u32).and_downcast::<glib::BoxedAnyObject>().is_some_and(|o| o.borrow::<Thread>().key == key));
        let next = at.map_or(0, |i| (i + step).clamp(0, n - 1));
        if let Some(o) = model.item(next as u32).and_downcast::<glib::BoxedAnyObject>() {
            let k = o.borrow::<Thread>().key.clone();
            self.open_thread(k);
        }
    }

    pub(super) fn thread(&self, key: &str) -> Option<Thread> {
        let i = self.thread_pos(key)?;
        let o = self.side.threads.item(i).and_downcast::<glib::BoxedAnyObject>()?;
        let t = o.borrow::<Thread>().clone();
        Some(t)
    }

    // Where a chat is in the (unfiltered) chat list.
    pub(super) fn thread_pos(&self, key: &str) -> Option<u32> {
        (0..self.side.threads.n_items()).find(|&i| self.side.threads.item(i).and_downcast::<glib::BoxedAnyObject>().is_some_and(|o| o.borrow::<Thread>().key == key))
    }

    // The status line under the chat list: the connection's state.
    pub(super) fn set_status(&self, text: &str) {
        self.side.status.set_text(text);
    }
}
