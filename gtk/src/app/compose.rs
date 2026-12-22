// The message box: sending, attachments, replies and the @mention list.
use super::*;

impl App {
    // With an empty box, Send sends the chat's quick reaction emoji.
    pub(super) fn quick_emoji(&self) -> String {
        self.thread(&self.current.borrow()).map(|t| t.emoji).filter(|e| !e.is_empty()).unwrap_or_else(|| "👍".into())
    }

    pub(super) fn update_send_button(&self) {
        let b = self.compose.text.buffer();
        let empty = b.text(&b.start_iter(), &b.end_iter(), false).trim().is_empty() && !self.has_attachments();
        let e = self.quick_emoji();
        self.compose.send_button.set_label(if empty { &e } else { "Send" });
        self.compose.send_button.set_tooltip_text(Some(&if empty { format!("Send {e}") } else { "Send (Enter)".into() }));
    }

    pub(super) fn new_otid(&self) -> String {
        let now = glib::real_time() / 1000;
        let c = if now == self.compose.otid_last.get() { self.compose.otid_counter.get() + 1 } else { 0 };
        self.compose.otid_last.set(now);
        self.compose.otid_counter.set(c);
        ((now << 22) | (c << 12) | 42).to_string()
    }

    pub(super) fn send(self: &Rc<Self>, text: String) {
        let key = self.current.borrow().clone();
        if key.is_empty() || (text.trim().is_empty() && !self.has_attachments()) {
            return;
        }
        let files = self.compose.attachments.borrow_mut().remove(&key).unwrap_or_default();
        self.show_attachments();
        self.update_send_button();
        let otid = self.new_otid();
        let text = text.trim().to_string();
        let mentions = tags_in(&text, &self.compose.tags.take());
        let effects = effects_in(&text, self.fx.words.borrow().get(&key).map_or(&[][..], |w| w));
        let reply = self.compose.reply_to.borrow().as_ref().map(|r| Reply { id: r.id.clone(), sender: r.sender.clone(), sender_name: r.sender_name.clone(), text: snippet(r) });
        self.set_reply(None);
        let pending = Message {
            id: format!("pending:{otid}"),
            otid: otid.clone(),
            state: Pending::Sending,
            thread_key: key.clone(),
            sender: self.me.borrow().clone(),
            sender_name: String::new(),
            sender_pic: String::new(),
            ts: glib::real_time() / 1000,
            text: text.clone(),
            media: files.iter().map(|f| local_media(f)).collect(),
            reactions: vec![],
            mentions,
            effects,
            reply,
            files,
        };
        // kept until the echo arrives, so it survives switching chats
        self.unconfirmed.borrow_mut().entry(key.clone()).or_default().push(pending.clone());
        self.merge(vec![pending.clone()]);
        self.sync();
        self.scroll_to_end();
        self.post_send(&pending);
    }

    pub(super) fn post_send(&self, m: &Message) {
        let tx = self.tx.clone();
        let reply_to = m.reply.as_ref().map(|r| r.id.clone()).unwrap_or_default();
        // the core reads the attachments from their files itself
        let send = json!({"thread": m.thread_key, "text": m.text, "replyTo": reply_to, "otid": m.otid, "mentions": m.mentions, "effects": m.effects, "files": m.files});
        let otid = m.otid.clone();
        std::thread::spawn(move || {
            let answer = match call::<serde_json::Value>(json!({"op": "send", "send": send})) {
                Ok(_) => Net::Sent { otid },
                Err(why) => Net::SendFailed { otid, why },
            };
            let _ = tx.send_blocking(answer);
        });
    }

    // Shows how a send ended. One whose echo came first is no longer pending,
    // so nothing changes.
    pub(super) fn finish_send(self: &Rc<Self>, otid: &str, state: Pending) {
        let sending = |m: &Message| m.otid == otid && m.state == Pending::Sending;
        for m in self.unconfirmed.borrow_mut().values_mut().flatten().filter(|m| sending(m)) {
            m.state = state;
        }
        for m in self.messages.borrow_mut().iter_mut().filter(|m| sending(m)) {
            Rc::make_mut(m).state = state;
        }
        self.sync();
    }

    pub(super) fn has_attachments(&self) -> bool {
        self.compose.attachments.borrow().get(&*self.current.borrow()).is_some_and(|l| !l.is_empty())
    }

    // Adds files to chat `key`'s next message: the chat that was open when
    // the paste or drop began. What Messenger would refuse is refused here,
    // before anything is sent.
    pub(super) fn attach(self: &Rc<Self>, key: &str, paths: Vec<PathBuf>) {
        if key.is_empty() {
            return self.notice("Open a chat first", true);
        }
        let mut problem = None;
        {
            let mut all = self.compose.attachments.borrow_mut();
            let list = all.entry(key.to_string()).or_default();
            for p in paths {
                let name = file_name(&p);
                let refused = match std::fs::metadata(&p) {
                    Err(e) => Some(format!("can't attach {name}: {e}")),
                    Ok(m) if !m.is_file() => Some(format!("{name} isn't a file")),
                    Ok(m) if m.len() == 0 => Some(format!("{name} is empty")),
                    Ok(m) if m.len() > MAX_ATTACHMENT => Some(format!("{name} is over {} MB, Messenger's limit", MAX_ATTACHMENT >> 20)),
                    Ok(_) if list.contains(&p) => None,
                    Ok(_) if list.len() >= MAX_ATTACHMENTS => Some(format!("at most {MAX_ATTACHMENTS} files in one message")),
                    Ok(_) => {
                        list.push(p.clone());
                        None
                    }
                };
                if refused.is_some() {
                    forget_pasted(&p);
                    problem = refused;
                }
            }
        }
        if let Some(p) = problem {
            self.notice(&p, true);
        }
        self.show_attachments();
        self.update_send_button();
        self.compose.text.grab_focus();
    }

    // A picture from the clipboard, written out as a PNG to be sent like a file.
    pub(super) fn attach_picture(self: &Rc<Self>, key: &str, t: &gdk::Texture) {
        let dir = paste_dir();
        let path = dir.join(format!("pasted-{}.png", glib::real_time()));
        match std::fs::create_dir_all(&dir).and_then(|_| std::fs::write(&path, t.save_to_png_bytes())) {
            Ok(()) => self.attach(key, vec![path]),
            Err(e) => self.notice(&format!("Couldn't keep the pasted picture: {e}"), true),
        }
    }

    pub(super) fn remove_attachment(self: &Rc<Self>, path: &Path) {
        if let Some(list) = self.compose.attachments.borrow_mut().get_mut(&*self.current.borrow()) {
            list.retain(|p| p != path);
        }
        forget_pasted(path);
        self.show_attachments();
        self.update_send_button();
        self.compose.text.grab_focus(); // the ✕ that had focus is gone
    }

    // The strip above the message box: each file to send, with a ✕.
    pub(super) fn show_attachments(self: &Rc<Self>) {
        while let Some(c) = self.compose.attach_strip.first_child() {
            self.compose.attach_strip.remove(&c);
        }
        let list = self.compose.attachments.borrow().get(&*self.current.borrow()).cloned().unwrap_or_default();
        for p in &list {
            let item = gtk::Box::new(gtk::Orientation::Horizontal, 4);
            item.add_css_class("attachment");
            let m = local_media(p);
            item.set_tooltip_text(Some(&m.name));
            if m.kind == "image" {
                let pic = gtk::Picture::new();
                pic.set_size_request(48, 48);
                pic.set_content_fit(gtk::ContentFit::Cover);
                self.image(&pic, Source::File(p.clone()), 48, 48);
                item.append(&pic);
            } else {
                let l = gtk::Label::new(Some(&format!("📎 {}", m.name)));
                l.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
                l.set_max_width_chars(24);
                item.append(&l);
            }
            let x = gtk::Button::with_label("✕");
            x.add_css_class("flat");
            x.set_valign(gtk::Align::Center);
            x.set_tooltip_text(Some("Remove"));
            let (app, p) = (self.clone(), p.clone());
            x.connect_clicked(move |_| app.remove_attachment(&p));
            item.append(&x);
            self.compose.attach_strip.append(&item);
        }
        // the height it takes from the conversation comes off above the cursor
        self.compose.attach_strip.set_visible(!list.is_empty());
    }

    // "Not sent · Retry": the same message again, same otid, so its echo still matches.
    pub(super) fn retry(self: &Rc<Self>, otid: &str) {
        let mut again = None;
        for m in self.messages.borrow_mut().iter_mut() {
            if m.otid == otid && m.state == Pending::Failed {
                let m = Rc::make_mut(m);
                m.state = Pending::Sending;
                again = Some(m.clone());
            }
        }
        for m in self.unconfirmed.borrow_mut().values_mut().flatten() {
            if m.otid == otid && m.state == Pending::Failed {
                m.state = Pending::Sending;
                again = Some(m.clone());
            }
        }
        self.sync();
        if let Some(m) = again {
            self.post_send(&m);
        }
    }

    // "✕" beside a send that failed: it goes, and its text back into the
    // message box if that's empty.
    pub(super) fn discard(self: &Rc<Self>, otid: &str) {
        let failed = |m: &Message| m.otid == otid && m.state == Pending::Failed;
        let Some(m) = self.messages.borrow().iter().find(|m| failed(m)).cloned() else { return };
        self.messages.borrow_mut().retain(|m| !failed(m));
        for list in self.unconfirmed.borrow_mut().values_mut() {
            confirm(list, failed);
        }
        let buf = self.compose.text.buffer();
        if buf.char_count() == 0 {
            buf.set_text(&m.text);
        }
        self.sync();
        self.compose.text.grab_focus(); // the ✕ that had focus is gone
    }

    pub(super) fn set_reply(&self, m: Option<Message>) {
        if let Some(m) = &m {
            let who = match () {
                _ if m.sender == *self.me.borrow() => "yourself".to_string(),
                _ if m.sender_name.is_empty() => "message".to_string(),
                _ => m.sender_name.clone(),
            };
            self.compose.reply_label.set_text(&format!("Replying to {who}: {}", snippet(m)));
        }
        self.compose.reply_bar.set_visible(m.is_some());
        *self.compose.reply_to.borrow_mut() = m;
        self.compose.text.grab_focus(); // also after ✕: focus must not stay on a hidden button
    }

    // The members of a chat, for @mentions and who reacted; loaded if not cached yet.
    pub(super) fn load_members(&self, key: &str) {
        if !self.compose.members.borrow().contains_key(key) {
            self.refresh_members(key);
        }
    }

    // Refreshes the chat's member list in the background without clearing any
    // previously fetched list first, so reaction tooltips keep working while it loads.
    pub(super) fn refresh_members(&self, key: &str) {
        if self.compose.members_loading.borrow_mut().insert(key.to_string()) {
            let k = key.to_string();
            self.fetch(json!({"op": "members", "thread": key}), move |list| Net::Members { key: k, list }, None);
        }
    }

    // "@" + a few letters before the cursor opens a list of the chat's members.
    pub(super) fn update_picker(&self) {
        let buf = self.compose.text.buffer();
        let cursor = buf.iter_at_mark(&buf.get_insert());
        let mut line = cursor;
        line.set_line_offset(0);
        let before = buf.text(&line, &cursor, false).to_string();
        let query = before.rfind('@').and_then(|at| {
            let q = &before[at + 1..];
            let starts_word = before[..at].chars().last().is_none_or(char::is_whitespace);
            (starts_word && q.chars().count() <= 30 && !q.contains(char::is_whitespace)).then(|| (at, q.to_lowercase()))
        });
        let Some((at, q)) = query else { return self.compose.picker.popdown() };
        let key = self.current.borrow().clone();
        let Some(all) = self.compose.members.borrow().get(&key).cloned() else { return self.load_members(&key) };
        // the start of any word of the nickname or the full name
        let list: Vec<Member> = all
            .into_iter()
            .filter(|m| q.is_empty() || format!("{} {}", m.name, m.full_name).to_lowercase().split_whitespace().any(|w| w.starts_with(&q)))
            .take(6)
            .collect();
        if list.is_empty() {
            return self.compose.picker.popdown();
        }
        self.compose.picker_at.set(line.offset() + before[..at].chars().count() as i32);
        self.compose.picker_list.remove_all();
        for m in &list {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            row.append(&avatar(self, &m.picture, &m.name, 24));
            row.append(&gtk::Label::new(Some(&m.name)));
            if m.full_name != m.name {
                let f = gtk::Label::new(Some(&m.full_name));
                f.add_css_class("muted");
                row.append(&f);
            }
            self.compose.picker_list.append(&row);
        }
        self.compose.picker_list.select_row(self.compose.picker_list.row_at_index(0).as_ref());
        *self.compose.picked.borrow_mut() = list;
        self.compose.picker.popup();
    }

    pub(super) fn pick(&self, i: usize) {
        let Some(m) = self.compose.picked.borrow().get(i).cloned() else { return };
        let buf = self.compose.text.buffer();
        let mut start = buf.iter_at_offset(self.compose.picker_at.get());
        let mut cursor = buf.iter_at_mark(&buf.get_insert());
        buf.delete(&mut start, &mut cursor);
        buf.insert(&mut start, &format!("@{} ", m.name));
        self.compose.tags.borrow_mut().push((m.id, m.name));
        self.compose.picker.popdown();
        // after the popover has closed, or it keeps the focus a mouse pick gave it
        let text = self.compose.text.clone();
        glib::idle_add_local_once(move || {
            text.grab_focus();
        });
    }
}

// Where pasted pictures wait to be sent: deleted once the message is
// confirmed or the picture removed, and all of them at startup.
pub(super) fn paste_dir() -> PathBuf {
    glib::user_cache_dir().join("mgc").join("pasted")
}

fn forget_pasted(path: &Path) {
    if path.starts_with(paste_dir()) {
        let _ = std::fs::remove_file(path);
    }
}

// Drops the sends that `confirmed` says have arrived, and their pasted pictures.
pub(super) fn confirm(list: &mut Vec<Message>, confirmed: impl Fn(&Message) -> bool) {
    for m in list.iter().filter(|m| confirmed(m)) {
        m.files.iter().for_each(|f| forget_pasted(f));
    }
    list.retain(|m| !confirmed(m));
}
