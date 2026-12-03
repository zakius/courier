// Loading the open chat's pages: the newest one from the database, older
// ones from the database and, when that runs out, from Meta.
use super::*;

impl App {
    // The newest page: on open, or again after the PIN unlocked more history.
    // It's merged so history you scrolled back to stays, and sends still
    // waiting show.
    pub(super) fn show_newest_page(self: &Rc<Self>, gen: u64, list: Vec<Message>) {
        let opening = self.paging.opening.replace(false);
        let pinned = self.pinned();
        let key = self.current.borrow().clone();
        // echoes that came before the page: those sends aren't waiting any more
        if let Some(w) = self.unconfirmed.borrow_mut().get_mut(&key) {
            confirm(w, |x| list.iter().any(|m| m.otid == x.otid));
        }
        let waiting: Vec<Message> = self.unconfirmed.borrow().get(&key).cloned().unwrap_or_default();
        {
            let mut ms = self.messages.borrow_mut();
            let page_start = list.first().map(|f| (f.ts, f.id.clone()));
            // on open, events that came in before this page (reactions to old
            // messages) would sit before it and hide everything in between
            if opening {
                ms.retain(|m| m.state != Pending::No || page_start.as_ref().is_none_or(|p| (m.ts, &m.id) >= (p.0, &p.1)));
            }
        }
        self.merge(list.into_iter().chain(waiting).collect());
        self.paging.shown_gen.set(gen);
        self.sync();
        if self.messages.borrow().is_empty() {
            self.load_older(); // nothing stored: ask Meta
        }
        if opening {
            self.view.shown_at.set(glib::monotonic_time());
        }
        // an unread chat opens at its first unread message; it's marked read
        // only once you scroll down to the end
        let is_divider = |i: u32| self.view.msgs.item(i).and_downcast::<glib::BoxedAnyObject>().is_some_and(|o| matches!(o.borrow::<Row>().kind, RowKind::Divider));
        let first_unread = if opening { (0..self.view.msgs.n_items()).find(|&i| is_divider(i)) } else { None };
        if let Some(pos) = first_unread {
            // opened at "New messages": nothing below it counts as seen until
            // you scroll, jump, walk the messages or send
            self.view.hold_read.set(true);
            self.view.regrab_until.set(glib::monotonic_time() + 600_000); // the cursor lands with it
            // not caught up until it lands at the bottom (when all of it fits)
            self.view.cursor.replace(Some((String::new(), 0.0)));
            let log = self.view.log.clone();
            let last = self.view.msgs.n_items().saturating_sub(1);
            glib::idle_add_local_once(move || {
                log.scroll_to(last, gtk::ListScrollFlags::NONE, None);
                log.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
            });
        } else if opening || pinned {
            self.scroll_to_end();
        }
        self.maybe_mark_read();
    }

    pub(super) fn load_newest(self: &Rc<Self>) {
        let gen = self.paging.gen.get() + 1;
        self.paging.gen.set(gen);
        self.paging.no_more.set(false);
        self.paging.load_failed.set(false);
        self.paging.meta_done.set(false);
        self.paging.empty_streak.set(0);
        self.paging.last_async.set(false);
        self.fetch_newest(gen);
    }

    // The open chat's newest page, as load generation `gen`.
    pub(super) fn fetch_newest(&self, gen: u64) {
        let key = self.current.borrow().clone();
        self.paging.loading.set(true);
        self.fetch(json!({"op": "messages", "thread": key}), move |list| Net::Messages { gen, older: false, list }, Some(Net::LoadFailed { gen }));
    }

    // Local history ran out: ask Meta. Lightspeed never says "done" for some
    // chats, so give up after a few empty async answers in a row; archive pages
    // are definitive and can legitimately add nothing new when they overlap
    // messages that came in live.
    pub(super) fn older_ran_dry(&self) {
        if self.paging.last_async.get() {
            self.paging.empty_streak.set(self.paging.empty_streak.get() + 1);
        }
        if self.paging.meta_done.get() || self.paging.empty_streak.get() >= 3 {
            self.paging.no_more.set(true);
        } else {
            self.ask_meta_for_older();
        }
    }

    pub(super) fn ask_meta_for_older(&self) {
        let (tx, gen) = (self.tx.clone(), self.paging.gen.get());
        let key = self.current.borrow().clone();
        let first = self.messages.borrow().iter().find(|m| m.state == Pending::No).map(|m| (m.ts, m.id.clone()));
        self.paging.loading.set(true);
        // at most one request a second: archive pages that add nothing new
        // would otherwise chain without pause
        let now = glib::monotonic_time() / 1000;
        let wait = (1000 - (now - self.paging.last_meta.replace(now))).clamp(0, 1000) as u64;
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(wait));
            let req = match first {
                Some((ts, id)) => json!({"op": "older", "thread": key, "before": ts, "beforeId": id}),
                None => json!({"op": "older", "thread": key}),
            };
            let v = call::<serde_json::Value>(req).ok();
            let answer = v.map(|v| (v["more"].as_bool().unwrap_or(true), v["async"].as_bool().unwrap_or(false)));
            if answer.is_some_and(|(_, is_async)| is_async) {
                // Lightspeed pages arrive as events shortly after
                std::thread::sleep(Duration::from_millis(1500));
            }
            let _ = tx.send_blocking(Net::OlderFromMeta { gen, answer });
        });
    }

    pub(super) fn load_older(self: &Rc<Self>) {
        let key = self.current.borrow().clone();
        if key.is_empty() || self.paging.loading.get() || self.paging.no_more.get() || self.paging.load_failed.get() {
            return;
        }
        let first = self.messages.borrow().iter().find(|m| m.state == Pending::No).map(|m| (m.ts, m.id.clone()));
        let Some((ts, id)) = first else {
            // nothing stored at all (common for encrypted chats): ask Meta, once the
            // newest page has come back empty, until it's done or stays empty
            if self.paging.shown_gen.get() == self.paging.gen.get() && !self.paging.no_more.get() {
                self.older_ran_dry();
            }
            self.sync();
            return;
        };
        self.paging.loading.set(true);
        self.sync();
        let gen = self.paging.gen.get();
        let request = json!({"op": "messages", "thread": key, "before": ts, "beforeId": id});
        self.fetch(request, move |list| Net::Messages { gen, older: true, list }, Some(Net::LoadFailed { gen }));
    }

    // "Retry" on a page that didn't load.
    pub(super) fn retry_load(self: &Rc<Self>) {
        self.paging.load_failed.set(false);
        if self.paging.shown_gen.get() != self.paging.gen.get() {
            self.fetch_newest(self.paging.gen.get());
            self.sync();
        } else {
            self.load_older();
        }
    }
}
