// Loading the open chat's pages: the newest one from the database, older
// ones from the database and, when that runs out, from Meta.
use super::*;

impl App {
    // Enough messages to fill the viewport with a small scroll buffer above,
    // without making GtkListView materialize and layout 100 off-screen rows.
    pub(super) fn initial_page_limit(&self) -> i32 {
        let page_h = self.view.content_stack.height().max(700);
        ((page_h / 32) + 4).clamp(28, 48)
    }

    // The newest page: on open, or again after the PIN unlocked more history.
    // It's merged so history you scrolled back to stays, and sends still
    // waiting show.
    pub(super) fn show_newest_page(self: &Rc<Self>, gen: u64, mut list: Vec<Message>) {
        crate::perf::mark_data_ready(list.len());
        apply_pending_reactions(&self.pending_reactions.borrow(), &mut list, &self.me.borrow());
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
            self.view.opening_scroll.set(true);
        }
        let has_msgs = !self.messages.borrow().is_empty();
        // an unread chat opens at its first unread message; it's marked read
        // only once you scroll down to the end
        let is_divider = |i: u32| self.view.msgs.item(i).and_downcast::<glib::BoxedAnyObject>().is_some_and(|o| matches!(o.borrow::<Row>().kind, RowKind::Divider));
        let first_unread = if opening && has_msgs { (0..self.view.msgs.n_items()).find(|&i| is_divider(i)) } else { None };
        if let Some(pos) = first_unread {
            // opened at "New messages": nothing below it counts as seen until
            // you scroll, jump, walk the messages or send
            self.view.hold_read.set(true);
            self.view.regrab_until.set(glib::monotonic_time() + 300_000); // the cursor lands with it
            // not caught up until it lands at the bottom (when all of it fits)
            self.view.cursor.replace(Some((String::new(), 0.0)));
            let n = self.view.msgs.n_items();
            if n > 0 {
                if pos > 6 {
                    self.view.log.scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
                }
                self.view.log.scroll_to(pos, gtk::ListScrollFlags::NONE, None);
            }
        } else if opening {
            self.view.cursor.replace(None);
            self.view.regrab_until.set(0);
            if has_msgs {
                let n = self.view.msgs.n_items();
                if n > 0 {
                    self.view.log.scroll_to(n - 1, gtk::ListScrollFlags::NONE, None);
                }
            }
        } else if pinned && has_msgs {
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
        let tx = self.tx.clone();
        let limit = self.initial_page_limit();
        spawn_local(move || {
            let msg = match messages_sync(&key, 0, "", limit) {
                Ok(list) => Net::Messages { gen, older: false, list },
                Err(_) => Net::LoadFailed { gen },
            };
            let _ = tx.send_blocking(msg);
        });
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
        let tx = self.tx.clone();
        spawn_local(move || {
            let msg = match messages_sync(&key, ts, &id, 50) {
                Ok(list) => Net::Messages { gen, older: true, list },
                Err(_) => Net::LoadFailed { gen },
            };
            let _ = tx.send_blocking(msg);
        });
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

const PAGE_MAX: i32 = 360;

fn fit_height(w: i32, h: i32) -> i32 {
    if w <= 0 || h <= 0 {
        return 140;
    }
    let k = (PAGE_MAX as f64 / w as f64).min(PAGE_MAX as f64 / h as f64).min(1.0);
    ((h as f64 * k) as i32).max(1)
}

// Conservative rendered height of one message row (logical px), used to keep
// the initial viewport window tight without under-filling the viewport.
pub(super) fn estimate_msg_height(m: &Message) -> i32 {
    let mut h = 40;
    if m.reply.is_some() {
        h += 18;
    }
    if !m.reactions.is_empty() {
        h += 22;
    }
    if !m.text.is_empty() {
        let lines: i32 = m
            .text
            .split('\n')
            .map(|line| {
                let chars = line.chars().count() as i32;
                (chars.saturating_sub(1) / 52) + 1
            })
            .sum();
        h += (lines.max(1) - 1) * 19;
    }
    for a in &m.media {
        let kind = match (a.kind.as_str(), a.mime.starts_with("video/"), a.mime.starts_with("image/")) {
            ("image", true, _) => "gif",
            ("video", _, true) => "image",
            (k, _, _) => k,
        };
        h += match kind {
            "image" | "video" | "gif" => fit_height(a.w, a.h),
            "sticker" => 126,
            "audio" => 54,
            "link" => {
                if !a.url.is_empty() || !a.wa.is_empty() {
                    130
                } else {
                    80
                }
            }
            _ => 42,
        };
    }
    h
}

// Trims an initial local page to a viewport-sized suffix while preserving any
// in-page unread divider and enough height so load_older() does not fire on open.
pub(super) fn trim_initial_window(mut list: Vec<Message>, target_h: i32, new_from: Option<i64>, me: &str, group: bool) -> Vec<Message> {
    if list.is_empty() {
        return list;
    }
    let min_msgs = 8usize;
    let mut acc = 0i32;
    let mut count = 0usize;
    let mut suffix_start = list.len();
    for i in (0..list.len()).rev() {
        let cur = &list[i];
        acc += estimate_msg_height(cur);
        if group && cur.sender != me && cur.state == Pending::No {
            let first = i == 0 || {
                let prev = &list[i - 1];
                prev.sender != cur.sender || (cur.ts - prev.ts).abs() >= 10 * 60_000
            };
            if first {
                acc += 16;
            }
        }
        if i + 1 < list.len() {
            let next = &list[i + 1];
            if cur.sender != next.sender || (next.ts - cur.ts).abs() >= 10 * 60_000 {
                acc += 6;
            }
        }
        count += 1;
        suffix_start = i;
        if acc >= target_h && count >= min_msgs {
            break;
        }
    }

    let keep_from = if let Some(nf) = new_from {
        let first_unread = list.iter().position(|m| m.ts > nf && m.sender != me && m.state == Pending::No);
        match first_unread {
            Some(u) if u > 0 && list.len() - u <= 18 => u.saturating_sub(2).min(suffix_start),
            Some(u) => {
                if list[suffix_start..].iter().any(|m| m.ts > nf && m.sender != me && m.state == Pending::No) {
                    suffix_start
                } else {
                    u.saturating_sub(2).min(suffix_start)
                }
            }
            None => suffix_start,
        }
    } else {
        suffix_start
    };

    if keep_from > 0 {
        list.drain(..keep_from);
    }
    list
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_msg(id: &str, sender: &str, ts: i64, text: &str) -> Message {
        Message {
            id: id.into(),
            otid: String::new(),
            state: Pending::No,
            thread_key: "t".into(),
            sender: sender.into(),
            sender_name: String::new(),
            sender_pic: String::new(),
            ts,
            text: text.into(),
            media: vec![],
            reactions: vec![],
            mentions: vec![],
            effects: vec![],
            reply: None,
            files: vec![],
        }
    }

    #[test]
    fn estimate_height_covers_text_replies_reactions_and_media() {
        let short = mk_msg("1", "a", 1000, "hello");
        assert_eq!(estimate_msg_height(&short), 40);

        let multiline = mk_msg("2", "a", 1000, "line1\nline2\nline3");
        assert_eq!(estimate_msg_height(&multiline), 40 + 38);

        let wrapped = mk_msg("3", "a", 1000, &"x".repeat(120));
        assert_eq!(estimate_msg_height(&wrapped), 40 + 38);

        let mut rich = mk_msg("4", "a", 1000, "hi");
        rich.reply = Some(Reply { id: "0".into(), sender: "b".into(), sender_name: "B".into(), text: "orig".into() });
        rich.reactions.push(Reaction { actor: "b".into(), emoji: "👍".into() });
        assert_eq!(estimate_msg_height(&rich), 40 + 18 + 22);

        let mut img = mk_msg("5", "a", 1000, "");
        img.media.push(Media { kind: "image".into(), w: 720, h: 720, ..Default::default() });
        assert_eq!(estimate_msg_height(&img), 40 + 360);

        let mut img_unknown = mk_msg("6", "a", 1000, "");
        img_unknown.media.push(Media { kind: "image".into(), ..Default::default() });
        assert_eq!(estimate_msg_height(&img_unknown), 40 + 140);

        let mut sticker = mk_msg("7", "a", 1000, "");
        sticker.media.push(Media { kind: "sticker".into(), ..Default::default() });
        assert_eq!(estimate_msg_height(&sticker), 40 + 126);

        let mut audio = mk_msg("8", "a", 1000, "");
        audio.media.push(Media { kind: "audio".into(), ..Default::default() });
        assert_eq!(estimate_msg_height(&audio), 40 + 54);

        let mut link_img = mk_msg("9", "a", 1000, "");
        link_img.media.push(Media { kind: "link".into(), url: "https://x".into(), ..Default::default() });
        assert_eq!(estimate_msg_height(&link_img), 40 + 130);

        let mut link_plain = mk_msg("10", "a", 1000, "");
        link_plain.media.push(Media { kind: "link".into(), ..Default::default() });
        assert_eq!(estimate_msg_height(&link_plain), 40 + 80);
    }

    #[test]
    fn trim_window_shrinks_image_heavy_chats_to_min_msgs() {
        let list: Vec<Message> = (0..28)
            .map(|i| {
                let mut m = mk_msg(&format!("m{i}"), "other", i * 1000, "");
                m.media.push(Media { kind: "image".into(), w: 800, h: 600, ..Default::default() });
                m
            })
            .collect();
        let trimmed = trim_initial_window(list, 880, None, "me", false);
        assert_eq!(trimmed.len(), 8);
        assert_eq!(trimmed[0].id, "m20");
        assert_eq!(trimmed[7].id, "m27");
    }

    #[test]
    fn trim_window_accounts_for_group_sender_headers() {
        let list: Vec<Message> = (0..28)
            .map(|i| mk_msg(&format!("m{i}"), if i % 2 == 0 { "alice" } else { "bob" }, i * 1000, "hello"))
            .collect();
        let dm = trim_initial_window(list.clone(), 880, None, "me", false);
        let group = trim_initial_window(list, 880, None, "me", true);
        assert!(group.len() < dm.len());
        assert!(group.len() >= 12);
    }

    #[test]
    fn trim_window_keeps_enough_collapsed_link_messages_to_fill_viewport() {
        // Even if link previews collapse to ~90px each, keeping >=8 messages
        // guarantees >696px rendered height so load_older does not fire on open.
        let list: Vec<Message> = (0..20)
            .map(|i| {
                let mut m = mk_msg(&format!("m{i}"), "other", i * 1000, "https://example.com");
                m.media.push(Media { kind: "link".into(), url: "https://x".into(), ..Default::default() });
                m
            })
            .collect();
        let trimmed = trim_initial_window(list, 880, None, "me", false);
        assert!(trimmed.len() >= 8);
        assert_eq!(trimmed.last().unwrap().id, "m19");
    }

    #[test]
    fn trim_window_preserves_in_page_unread_divider_and_context() {
        let list: Vec<Message> = (0..28)
            .map(|i| mk_msg(&format!("m{i}"), if i % 2 == 0 { "other" } else { "me" }, (i + 1) * 1000, "a\nb\nc"))
            .collect();
        // Normal unread chat (<= 18 unread): first unread from "other" is at index 10 (ts = 11000 > 10500, 18 unread).
        let trimmed = trim_initial_window(list.clone(), 880, Some(10500), "me", false);
        // Should keep 2 messages of context before index 10 -> starts at index 8.
        assert_eq!(trimmed[0].id, "m8");
        assert_eq!(trimmed.last().unwrap().id, "m27");

        // Huge unread backlog (> 18 unread): first unread at index 6 (22 unread) caps to viewport suffix.
        let backlog = trim_initial_window(list.clone(), 880, Some(6500), "me", false);
        assert!(backlog.len() < 20);
        assert!(backlog.len() >= 8);
        assert_eq!(backlog.last().unwrap().id, "m27");

        // All messages unread (new_from = 0, first_unread = 0): trims to viewport suffix.
        let all_unread = trim_initial_window(list, 880, Some(0), "me", false);
        assert!(all_unread.len() < 20);
        assert!(all_unread.len() >= 8);
        assert_eq!(all_unread.last().unwrap().id, "m27");
    }

    #[test]
    fn trim_window_handles_empty_and_short_lists() {
        assert!(trim_initial_window(vec![], 880, None, "me", false).is_empty());
        let short: Vec<Message> = (0..4).map(|i| mk_msg(&format!("m{i}"), "a", i * 1000, "hi")).collect();
        assert_eq!(trim_initial_window(short, 880, None, "me", false).len(), 4);
    }
}
