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
        let pins = self.side.pins.borrow().clone().unwrap_or_default();
        let rank = list_rank(&pins, &t);
        let to = objs.iter().position(|o| rank < list_rank(&pins, &o.borrow::<Thread>())).unwrap_or(objs.len());
        *obj.borrow_mut::<Thread>() = t;
        self.side.by_key.borrow_mut().insert(key.clone(), obj.clone());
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
    pub(super) fn set_threads(&self, mut list: Vec<Thread>) {
        let pins = self.side.pins.borrow().clone().unwrap_or_default();
        list.sort_by_key(|t| list_rank(&pins, t));
        let mut old = self.side.by_key.take();
        let mut by_key = HashMap::with_capacity(list.len());
        let mut objs = Vec::with_capacity(list.len());
        for t in list {
            let key = t.key.clone();
            let o = match old.remove(&key) {
                Some(o) => {
                    *o.borrow_mut::<Thread>() = t;
                    o
                }
                None => glib::BoxedAnyObject::new(t),
            };
            by_key.insert(key, o.clone());
            objs.push(o);
        }
        *self.side.by_key.borrow_mut() = by_key;
        let at_top = self.side_at_top();
        self.side.threads.splice(0, self.side.threads.n_items(), &objs);
        let keys: Vec<String> = self.side.rows.borrow().keys().cloned().collect();
        for k in keys {
            self.redraw_thread(&k);
        }
        self.keep_top(at_top);
    }

    // New pins: the list re-sorts.
    fn set_pins(&self, pins: Vec<String>) {
        *self.side.pins.borrow_mut() = Some(pins);
        let list: Vec<Thread> = (0..self.side.threads.n_items())
            .filter_map(|i| self.side.threads.item(i).and_downcast::<glib::BoxedAnyObject>())
            .map(|o| o.borrow::<Thread>().clone())
            .collect();
        self.set_threads(list);
    }

    // Loads or saves the pins (pins) or the history setting, after the ones before it.
    fn list_call(&self, request: serde_json::Value, pins: bool, saved: bool) {
        let _ = self.side.lists.send(ListCall { request, pins, saved });
    }

    // At start, and when a chat in them moved to a new key.
    pub(super) fn load_lists(&self) {
        self.list_call(json!({"op": "pins"}), true, false);
        self.list_call(json!({"op": "noBackfill"}), false, false);
    }

    fn saving(&self, pins: bool) -> &Cell<u32> {
        if pins {
            &self.side.pins_saving
        } else {
            &self.side.fill_saving
        }
    }

    // A chat list changed in the menu: shown at once, then saved.
    fn save_list(&self, pins: bool, list: Vec<String>) {
        let saving = self.saving(pins);
        saving.set(saving.get() + 1);
        let op = if pins { "setPins" } else { "setNoBackfill" };
        self.list_call(json!({"op": op, "keys": list}), pins, true);
        if pins {
            self.set_pins(list);
        } else {
            *self.side.no_backfill.borrow_mut() = Some(list);
        }
    }

    // A chat list as the core has it. While a save of it is on its way the
    // answer is dropped: it would undo the changes made after it, and the
    // newest save's answer comes last.
    pub(super) fn got_list(&self, pins: bool, saved: bool, list: Result<Vec<String>, String>) {
        let saving = self.saving(pins);
        if saved {
            saving.set(saving.get() - 1);
        }
        let what = if pins { "the pinned chats" } else { "the history setting" };
        match list {
            Err(e) => {
                self.notice(&format!("Couldn't {} {what}: {e}", if saved { "save" } else { "load" }), true);
                // the list on screen has a change the core doesn't
                if saved && saving.get() == 0 {
                    self.list_call(json!({"op": if pins { "pins" } else { "noBackfill" }}), pins, false);
                }
            }
            Ok(_) if saving.get() > 0 => {}
            // replacing every row makes the list jump, so only when it differs
            Ok(l) if pins && self.side.pins.borrow().as_ref() == Some(&l) => {}
            Ok(l) if pins => self.set_pins(l),
            Ok(l) => *self.side.no_backfill.borrow_mut() = Some(l),
        }
    }

    // A right click on a chat: pin or unpin it, move a pinned one, or turn
    // automatic history filling off or on for it. A list's items show only
    // once it has loaded. Each item edits the list as it is when chosen.
    pub(super) fn chat_menu(self: &Rc<Self>, w: &gtk::Widget, x: f64, y: f64, key: String) {
        type Edit = Box<dyn Fn(&App, &[String]) -> Option<Vec<String>>>;
        let actions = gio::SimpleActionGroup::new();
        let menu = gio::Menu::new();
        let add = |name: &str, label: &str, pins: bool, edit: Edit| {
            let a = gio::SimpleAction::new(name, None);
            let app = self.clone();
            a.connect_activate(move |_, _| {
                let list = if pins { app.side.pins.borrow().clone() } else { app.side.no_backfill.borrow().clone() };
                if let Some(new) = list.and_then(|l| edit(&app, &l)) {
                    app.save_list(pins, new);
                }
            });
            actions.add_action(&a);
            menu.append(Some(label), Some(&format!("chat.{name}")));
        };
        let with = |k: String| -> Edit { Box::new(move |_, l| Some(l.iter().filter(|x| **x != k).cloned().chain([k.clone()]).collect())) };
        let without = |k: String| -> Edit { Box::new(move |_, l| Some(l.iter().filter(|x| **x != k).cloned().collect())) };
        let moved = |k: String, step: isize| -> Edit { Box::new(move |app, l| move_pin(l, &k, step, |x| app.side.by_key.borrow().contains_key(x))) };
        let listed = |k: &str| self.side.by_key.borrow().contains_key(k);
        if let Some(pins) = self.side.pins.borrow().clone() {
            if pins.contains(&key) {
                if move_pin(&pins, &key, -1, listed).is_some() {
                    add("up", "Move up", true, moved(key.clone(), -1));
                }
                if move_pin(&pins, &key, 1, listed).is_some() {
                    add("down", "Move down", true, moved(key.clone(), 1));
                }
                add("unpin", "Unpin", true, without(key.clone()));
            } else {
                add("pin", "Pin", true, with(key.clone()));
            }
        }
        if let Some(skipped) = self.side.no_backfill.borrow().clone() {
            if skipped.contains(&key) {
                add("fill", "Fill history", false, without(key.clone()));
            } else {
                add("fill", "Don't fill history", false, with(key.clone()));
            }
        }
        if menu.n_items() > 0 {
            popup_menu(w, x, y, &menu, "chat", &actions);
        }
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
        crate::perf::add_thread_redraw();
        fill_thread_row(self, &holder, &t);
    }

    // Toggles the open-chat highlight on a sidebar row in place, without rebuilding it.
    pub(super) fn set_thread_current(&self, key: &str, active: bool) {
        let Some(row) = self.side.rows.borrow().get(key).and_then(|w| w.upgrade()).and_then(|h| h.first_child()) else { return };
        if active {
            row.add_css_class("current");
        } else {
            row.remove_css_class("current");
        }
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
        self.side.by_key.borrow().get(key).map(|o| o.borrow::<Thread>().clone())
    }

    // The status line under the chat list: the connection's state.
    pub(super) fn set_status(&self, text: &str) {
        self.side.status.set_text(text);
    }
}
