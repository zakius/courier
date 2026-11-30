// The widgets of the chat list and the conversation: avatars, chat rows,
// message rows with their media, and the image lightbox.
use super::{App, APP};
use crate::model::*;
use crate::mgccore::{in_background, media_path, save_file, Source};
use crate::text::*;
use gtk::{gdk, gio, glib, prelude::*};
use std::rc::Rc;

const PAGE_MAX: i32 = 360; // largest media box, in logical pixels
const QUICK: [&str; 6] = ["👍", "❤️", "😆", "😮", "😢", "😡"];

// Round avatar: the initial shows until the picture arrives.
pub fn avatar(app: &App, url: &str, name: &str, size: i32) -> gtk::Overlay {
    let fallback = gtk::Label::new(Some(&initial(name)));
    fallback.add_css_class("avatar");
    fallback.set_size_request(size, size);
    // the letter scales with the circle: a taller line would stretch a small one into an oval
    let attrs = gtk::pango::AttrList::new();
    attrs.insert(gtk::pango::AttrSize::new_size_absolute(size * gtk::pango::SCALE * 45 / 100));
    fallback.set_attributes(Some(&attrs));
    let pic = gtk::Picture::new();
    pic.set_content_fit(gtk::ContentFit::Cover);
    pic.set_size_request(size, size);
    // transparent until the picture arrives, so the initial shows through
    let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    clip.add_css_class("avatar-clip");
    clip.set_overflow(gtk::Overflow::Hidden);
    clip.append(&pic);
    let o = gtk::Overlay::new();
    o.set_child(Some(&fallback));
    o.add_overlay(&clip);
    o.set_valign(gtk::Align::Center);
    app.image(&pic, Source::Picture(url.to_string()), size, size);
    o
}

// Fills a sidebar row's holder with the chat's avatar, name, time and unread dot.
pub fn fill_thread_row(app: &App, holder: &gtk::Box, t: &Thread) {
    while let Some(c) = holder.first_child() {
        holder.remove(&c);
    }
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
    row.set_hexpand(true);
    row.add_css_class("thread");
    // the open chat too, until it's actually marked read
    let open = t.key == *app.current.borrow();
    let unread = t.last_activity > t.last_read;
    if unread {
        row.add_css_class("unread");
    }
    if open {
        row.add_css_class("current");
    }
    let pics = t.member_pics.clone().unwrap_or_default();
    let av = if t.picture.is_empty() && pics.len() > 1 {
        // an unnamed group: two members' pictures, overlapping
        let duo = gtk::Overlay::new();
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_size_request(40, 40);
        duo.set_child(Some(&spacer));
        for (i, p) in pics.iter().take(2).enumerate() {
            let a = avatar(app, p, &t.label(), 28);
            a.set_halign(if i == 0 { gtk::Align::Start } else { gtk::Align::End });
            a.set_valign(if i == 0 { gtk::Align::Start } else { gtk::Align::End });
            a.add_css_class("duo");
            duo.add_overlay(&a);
        }
        duo
    } else {
        avatar(app, &t.pic(), &t.label(), 40)
    };
    row.append(&av);
    let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
    text.set_hexpand(true);
    text.set_valign(gtk::Align::Center);
    // a long name shortens, the 🔒 after it stays
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 4);
    let l = gtk::Label::new(Some(&t.label()));
    l.set_xalign(0.0);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l.set_single_line_mode(true);
    l.add_css_class("name");
    line.append(&l);
    if t.is_e2ee() {
        let lock = gtk::Label::new(Some("🔒"));
        lock.set_tooltip_text(Some("End-to-end encrypted"));
        line.append(&lock);
    }
    text.append(&line);
    row.append(&text);
    let when = gtk::Label::new(Some(&short_when(t.last_activity)));
    when.add_css_class("muted");
    when.add_css_class("small");
    // the time on top, the unread dot under it, both at the row's right edge
    let side = gtk::Box::new(gtk::Orientation::Vertical, 4);
    side.set_valign(gtk::Align::Center);
    when.set_halign(gtk::Align::End);
    side.append(&when);
    let dot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    dot.add_css_class("dot");
    dot.set_halign(gtk::Align::End);
    dot.set_opacity(if unread { 1.0 } else { 0.0 }); // keeps its space, so the time doesn't move
    side.append(&dot);
    row.append(&side);
    holder.append(&row);
}

// A GIF, video or voice clip: a play button until clicked. The player exists
// only while playing; stopping or scrolling the row away drops it, freeing
// the decoder.
fn player(src: Source, w: i32, h: i32, looping: bool, voice: bool) -> gtk::Widget {
    let o = gtk::Overlay::new();
    let base = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    o.set_child(Some(&base));
    let play = gtk::Button::with_label(if voice { "▶ Voice message" } else { "▶" });
    o.add_overlay(&play);
    if voice {
        play.add_css_class("voice");
        o.set_measure_overlay(&play, true); // only as wide as the button until it plays
    } else {
        base.set_size_request(w, h);
        base.add_css_class("media");
        play.add_css_class("play");
        play.set_halign(gtk::Align::Center);
        play.set_valign(gtk::Align::Center);
    }
    // weak references only: a row that scrolls away must free its player
    let ow = o.downgrade();
    play.connect_clicked(move |play| {
        // the core may have to download it first
        play.set_sensitive(false);
        let (ow, pw, src) = (ow.clone(), play.downgrade(), src.clone());
        in_background(move || media_path(&src), move |path| {
            let (Some(o), Some(play)) = (ow.upgrade(), pw.upgrade()) else { return }; // scrolled away meanwhile
            play.set_sensitive(true);
            match path {
                Ok(path) => play_in(&o, &play, &path, w, h, looping),
                Err(e) => APP.with(|a| a.borrow().iter().for_each(|a| a.notice(&format!("Can't play it: {e}"), true))),
            }
        });
    });
    o.upcast()
}

// Plays a downloaded GIF, video or voice clip over its play button.
fn play_in(o: &gtk::Overlay, play: &gtk::Button, path: &std::path::Path, w: i32, h: i32, looping: bool) {
    let v = gtk::Video::for_file(Some(&gio::File::for_path(path)));
    v.set_autoplay(true);
    v.set_loop(looping);
    v.set_size_request(w, h);
    o.add_overlay(&v);
    o.set_measure_overlay(&v, true);
    play.set_visible(false);
    let (ow, vw, pw) = (o.downgrade(), v.downgrade(), play.downgrade());
    let stop = move |close: Option<&gtk::Button>| {
        let (Some(o), Some(v), Some(play)) = (ow.upgrade(), vw.upgrade(), pw.upgrade()) else { return };
        v.set_media_stream(None::<&gtk::MediaStream>); // drops the pipeline now
        o.remove_overlay(&v);
        if let Some(c) = close {
            o.remove_overlay(c);
        }
        play.set_visible(true);
    };
    // a click on a GIF stops it; videos have their own controls and a close button
    if looping {
        let click = gtk::GestureClick::new();
        click.connect_released(move |_, _, _, _| stop(None));
        v.add_controller(click);
    } else {
        let close = gtk::Button::with_label("✕");
        close.set_halign(gtk::Align::End);
        close.set_valign(gtk::Align::Start);
        close.add_css_class("circular");
        close.connect_clicked(move |c| stop(Some(c)));
        o.add_overlay(&close);
    }
}

fn media_widget(app: &App, m: &Message, i: usize, a: &Media) -> gtk::Widget {
    // a send still on its way shows the local file
    let src = match m.files.get(i) {
        Some(f) if m.state != Pending::No => Source::File(f.clone()),
        _ => Source::Media { msg: m.id.clone(), i },
    };
    // GIFs arrive as "image" with an MP4 inside, or "video" with a GIF inside
    let kind = match (a.kind.as_str(), a.mime.starts_with("video/"), a.mime.starts_with("image/")) {
        ("image", true, _) => "gif",
        ("video", _, true) => "image",
        (k, _, _) => k,
    };
    let fit = |w: i32, h: i32| -> (i32, i32) {
        if w <= 0 || h <= 0 {
            return (240, 160);
        }
        let k = (PAGE_MAX as f64 / w as f64).min(PAGE_MAX as f64 / h as f64).min(1.0);
        ((w as f64 * k) as i32, (h as f64 * k) as i32)
    };
    match kind {
        "image" | "sticker" => {
            let (w, h) = if kind == "sticker" { (120, 120) } else { fit(a.w, a.h) };
            let pic = gtk::Picture::new();
            pic.set_size_request(w, h);
            pic.set_can_shrink(true);
            pic.set_content_fit(gtk::ContentFit::Contain);
            let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            clip.set_overflow(gtk::Overflow::Hidden);
            if kind == "image" {
                clip.add_css_class("media"); // stickers have their own transparency
            }
            clip.set_halign(gtk::Align::Start);
            clip.append(&pic);
            // shown over the empty box when the picture can't be had
            let broken = gtk::Box::new(gtk::Orientation::Vertical, 4);
            broken.set_halign(gtk::Align::Center);
            broken.set_valign(gtk::Align::Center);
            broken.set_visible(false);
            let why = gtk::Label::new(Some("Image unavailable"));
            why.add_css_class("muted");
            let retry = gtk::Button::with_label("Retry");
            retry.add_css_class("retry");
            broken.append(&why);
            broken.append(&retry);
            let o = gtk::Overlay::new();
            o.set_child(Some(&clip));
            o.add_overlay(&broken);
            o.set_halign(gtk::Align::Start);
            load_or_offer_retry(app, &pic, &broken, src.clone(), w, h);
            {
                let (pic, b, src) = (pic.downgrade(), broken.downgrade(), src.clone());
                retry.connect_clicked(move |_| {
                    let (Some(app), Some(pic), Some(b)) = (APP.with(|a| a.borrow().clone()), pic.upgrade(), b.upgrade()) else { return };
                    b.set_visible(false);
                    load_or_offer_retry(&app, &pic, &b, src.clone(), w, h);
                });
            }
            if m.state != Pending::No {
                return o.upcast(); // the file being sent
            }
            if kind == "image" {
                clip.set_cursor_from_name(Some("zoom-in"));
                let click = gtk::GestureClick::new();
                let b = broken.downgrade();
                click.connect_released(move |_, _, _, _| {
                    let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                    if b.upgrade().is_none_or(|b| !b.is_visible()) {
                        lightbox(&app, src.clone());
                    }
                });
                clip.add_controller(click);
            }
            o.upcast()
        }
        "gif" | "video" => {
            let (w, h) = fit(a.w, a.h);
            player(src, w, h, kind == "gif", false)
        }
        "audio" => player(src, 300, 48, false, true),
        "link" => link_card(app, src, a),
        _ => {
            // other files: saved to Downloads, then their folder opens
            let name = if a.name.is_empty() { "file".to_string() } else { a.name.clone() };
            let b = gtk::Button::with_label(&format!("📎 {name}"));
            b.add_css_class("card");
            b.set_tooltip_text(Some("Save to Downloads"));
            b.set_sensitive(m.state == Pending::No);
            let tx = app.tx.clone();
            b.connect_clicked(move |_| save_file(tx.clone(), src.clone(), name.clone()));
            b.upcast()
        }
    }
}

// A message picture; `broken` (its "Image unavailable · Retry") shows if it can't be had.
fn load_or_offer_retry(app: &App, pic: &gtk::Picture, broken: &gtk::Box, src: Source, w: i32, h: i32) {
    let b = broken.downgrade();
    app.image_or(pic, src, w, h, Some(Rc::new(move || b.upgrade().into_iter().for_each(|b| b.set_visible(true)))));
}

// Meta's link preview: image, title, description and the site's domain.
fn link_card(app: &App, src: Source, a: &Media) -> gtk::Widget {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    card.add_css_class("card");
    card.set_size_request(300, -1);
    if !a.url.is_empty() || !a.wa.is_empty() {
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(300, 160);
        let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        clip.set_overflow(gtk::Overflow::Hidden);
        clip.add_css_class("media");
        clip.append(&pic);
        let c = clip.downgrade(); // a preview that can't be had leaves no empty box
        app.image_or(&pic, src, 300, 160, Some(Rc::new(move || c.upgrade().into_iter().for_each(|c| c.set_visible(false)))));
        card.append(&clip);
    }
    let domain = glib::Uri::parse(&a.href, glib::UriFlags::NONE).ok().and_then(|u| u.host()).map(|h| h.trim_start_matches("www.").to_string()).unwrap_or_default();
    let line = |text: &str, class: &str| {
        let l = gtk::Label::new(Some(text));
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.set_max_width_chars(40);
        l.set_lines(3);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.add_css_class(class);
        l
    };
    if !a.title.is_empty() {
        card.append(&line(&a.title, "card-title"));
    }
    // Meta's subtitle is often just the domain, and a bare link's title too
    let is_domain = |t: &str| t.trim().trim_start_matches("www.").eq_ignore_ascii_case(&domain);
    if !a.desc.is_empty() && !is_domain(&a.desc) {
        card.append(&line(&a.desc, "card-desc"));
    }
    if !domain.is_empty() && !is_domain(&a.title) {
        card.append(&line(&domain, "card-domain"));
    }
    // the sender controls preview links; only web links open
    if a.href.starts_with("http://") || a.href.starts_with("https://") {
        card.set_tooltip_text(Some(&a.href));
        card.set_cursor_from_name(Some("pointer"));
        let href = a.href.clone();
        let click = gtk::GestureClick::new();
        click.connect_released(move |_, _, _, _| gtk::UriLauncher::new(&href).launch(gtk::Window::NONE, gio::Cancellable::NONE, |_| {}));
        card.add_controller(click);
    }
    card.upcast()
}

// The full image, over the window; a click or Escape closes it.
fn lightbox(app: &App, src: Source) {
    let w = gtk::Window::builder().transient_for(&app.win).modal(true).decorated(false).build();
    w.add_css_class("lightbox");
    let pic = gtk::Picture::new();
    pic.set_can_shrink(true);
    pic.set_content_fit(gtk::ContentFit::Contain);
    w.set_child(Some(&pic));
    let (ww, wh) = (app.win.width().max(400), app.win.height().max(300));
    w.set_default_size(ww, wh);
    let wf = w.downgrade(); // nothing to show: no empty lightbox
    app.image_or(&pic, src, ww, wh, Some(Rc::new(move || wf.upgrade().into_iter().for_each(|w| w.close()))));
    let click = gtk::GestureClick::new();
    let wc = w.downgrade();
    click.connect_released(move |_, _, _, _| wc.upgrade().into_iter().for_each(|w| w.close()));
    w.add_controller(click);
    let keys = gtk::EventControllerKey::new();
    let wk = w.downgrade();
    keys.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            wk.upgrade().into_iter().for_each(|w| w.close());
        }
        glib::Propagation::Proceed
    });
    w.add_controller(keys);
    let text = app.compose.text.clone();
    w.connect_close_request(move |_| {
        text.grab_focus();
        glib::Propagation::Proceed
    });
    w.present();
}

// The hover bar's buttons: the quick reactions and reply.
fn fill_actions(app: &Rc<App>, actions: &gtk::Box, m: &Message) {
    for (i, e) in QUICK.iter().enumerate() {
        let b = gtk::Button::with_label(e);
        b.set_focusable(false); // a hidden bar must not keep keyboard focus
        b.set_tooltip_text(Some(&format!("React {e} ({})", i + 1)));
        let (app, m) = (app.clone(), m.clone());
        b.connect_clicked(move |_| app.react(&m, e));
        actions.append(&b);
    }
    let b = gtk::Button::with_label("↩");
    b.set_focusable(false);
    b.set_tooltip_text(Some("Reply (R)"));
    let (app, m) = (app.clone(), m.clone());
    b.connect_clicked(move |_| app.set_reply(Some(m.clone())));
    actions.append(&b);
}

// Shows the hover bar, building its buttons the first time.
fn show_actions(app: &Rc<App>, actions: &gtk::Box, m: &Message) {
    // nothing to reply or react to before it's sent
    if m.state == Pending::No && actions.first_child().is_none() {
        fill_actions(app, actions, m);
    }
    actions.set_visible(actions.first_child().is_some());
}

// One message: the sender's avatar, the bubble with its media, reply quote,
// reactions and time, the hover bar, and who has read up to here. The row
// is only as wide as what it shows; the hover bar floats beside it.
pub fn message_row(app: &Rc<App>, m: &Message, first: bool, last: bool, group: bool, seen: &[Reader], flash: bool) -> gtk::Widget {
    let me = app.me.borrow().clone();
    let mine = m.sender == me || m.state != Pending::No;
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.set_margin_start(16);
    row.set_margin_end(16);
    row.set_margin_bottom(if last { 6 } else { 2 });
    row.set_halign(if mine { gtk::Align::End } else { gtk::Align::Start });
    row.set_focusable(true); // ↑/↓ walk the messages; R replies, 1-6 react
    app.view.row_widgets.borrow_mut().insert(m.id.clone(), row.downgrade());
    if mine {
        row.add_css_class("mine");
    } else {
        // the sender's picture on the last message of their run; a spacer keeps the run aligned
        let slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        slot.set_size_request(28, 28);
        slot.set_valign(gtk::Align::End);
        if last {
            let av = avatar(app, &m.sender_pic, &m.sender_name, 28);
            av.set_tooltip_text(Some(&m.sender_name));
            slot.append(&av);
        }
        row.append(&slot);
    }
    let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
    col.set_halign(if mine { gtk::Align::End } else { gtk::Align::Start });
    if flash {
        col.add_css_class("flash");
    }
    if group && !mine && first {
        let n = gtk::Label::new(Some(if m.sender_name.is_empty() { &m.sender } else { &m.sender_name }));
        n.add_css_class("sender");
        n.set_xalign(0.0);
        col.append(&n);
    }
    if let Some(r) = &m.reply {
        col.append(&reply_quote(app, r, &me, col.halign()));
    }
    let mut content: Option<gtk::Widget> = None; // the bubble or last media item
    for (i, a) in m.media.iter().enumerate() {
        let w = media_widget(app, m, i, a);
        w.set_halign(col.halign());
        col.append(&w);
        content = Some(w);
    }
    let full_time = fmt(m.ts, "%A, %-d %B %Y, %H:%M");
    if !m.text.is_empty() {
        let l = bubble(app, m, &me, &full_time);
        l.set_halign(col.halign());
        col.append(&l);
        content = Some(l.upcast());
    }
    if !m.reactions.is_empty() {
        let chips = reaction_chips(app, m, &me);
        chips.set_halign(col.halign());
        col.append(&chips);
    }
    // a send that failed: retry, or drop it
    if m.state == Pending::Failed {
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        line.set_halign(gtk::Align::End);
        let b = gtk::Button::with_label("Not sent · Retry");
        b.add_css_class("failed");
        let (a, otid) = (app.clone(), m.otid.clone());
        b.connect_clicked(move |_| a.retry(&otid));
        line.append(&b);
        let x = gtk::Button::with_label("✕");
        x.add_css_class("failed");
        x.set_tooltip_text(Some("Discard"));
        let (a, otid) = (app.clone(), m.otid.clone());
        x.connect_clicked(move |_| a.discard(&otid));
        line.append(&x);
        col.append(&line);
    }
    // the time (or "Sending…") beside the bubble or last media item, on the side facing the middle
    let mut anchor: gtk::Widget = col.clone().upcast();
    if m.state != Pending::Failed {
        let t = gtk::Label::new(Some(&if m.state == Pending::Sending { "Sending…".to_string() } else { fmt(m.ts, "%H:%M") }));
        t.add_css_class("ts");
        t.set_valign(gtk::Align::End);
        t.set_tooltip_text(Some(&full_time));
        match content {
            Some(c) => {
                let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                line.set_halign(col.halign());
                let at = c.prev_sibling();
                col.remove(&c);
                c.set_halign(gtk::Align::Fill);
                if mine {
                    line.append(&t);
                    line.append(&c);
                } else {
                    line.append(&c);
                    line.append(&t);
                }
                col.insert_child_after(&line, at.as_ref());
                anchor = line.upcast();
            }
            None => {
                t.set_halign(col.halign());
                col.append(&t);
            }
        }
    }
    row.append(&col);
    let body: gtk::Widget = if seen.is_empty() {
        row.clone().upcast()
    } else {
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        outer.append(&row);
        outer.append(&seen_by(app, seen));
        outer.upcast()
    };
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    actions.add_css_class("actions");
    actions.set_visible(false);
    let o = gtk::Overlay::new();
    o.set_child(Some(&body));
    o.add_overlay(&actions);
    // the bar beside the bubble's line (left of yours, right of theirs), kept inside the row
    let anchor = anchor.downgrade();
    o.connect_get_child_position(move |o, bar| {
        let b = anchor.upgrade()?.compute_bounds(o)?;
        let (_, w, _, _) = bar.measure(gtk::Orientation::Horizontal, -1);
        let (_, h, _, _) = bar.measure(gtk::Orientation::Vertical, w);
        let x = if mine { b.x() as i32 - 6 - w } else { (b.x() + b.width()) as i32 + 6 };
        let y = (b.y() + b.height() / 2.0) as i32 - h / 2;
        Some(gdk::Rectangle::new(x.clamp(0, (o.width() - w).max(0)), y.clamp(0, (o.height() - h).max(0)), w, h))
    });
    add_row_controllers(app, m, &row, &o, &actions);
    o.upcast()
}

// "↩ who: what" above a reply; a click jumps to the original. The name is
// shortened on its own, so some of the quoted text always shows.
fn reply_quote(app: &Rc<App>, r: &Reply, me: &str, halign: gtk::Align) -> gtk::Box {
    let who = if r.sender == me { "you".to_string() } else if r.sender_name.is_empty() { "someone".into() } else { r.sender_name.clone() };
    let what = if r.text.is_empty() { "message".to_string() } else { r.text.clone() };
    let part = |markup: &str, chars: i32| {
        let l = gtk::Label::new(None);
        l.set_markup(markup);
        l.set_single_line_mode(true);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.set_max_width_chars(chars);
        l
    };
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    b.append(&part(&format!("↩ <b>{}</b>", glib::markup_escape_text(&who)), 20));
    b.append(&part(&format!(": {}", glib::markup_escape_text(&what)), 40));
    b.add_css_class("reply");
    b.set_halign(halign);
    b.set_tooltip_text(Some("Show the original"));
    b.set_cursor_from_name(Some("pointer"));
    let click = gtk::GestureClick::new();
    let (app, id) = (app.clone(), r.id.clone());
    click.connect_released(move |_, _, _, _| app.jump_to(&id));
    b.add_controller(click);
    b
}

// The message text, with mentions, links and word effects.
fn bubble(app: &Rc<App>, m: &Message, me: &str, full_time: &str) -> gtk::Label {
    let l = gtk::Label::new(None);
    l.set_markup(&text_markup(&m.text, &m.mentions, &m.effects, me));
    l.set_wrap(true);
    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    l.set_xalign(0.0);
    l.set_max_width_chars(60);
    l.set_selectable(true);
    l.add_css_class("bubble");
    l.set_tooltip_text(Some(full_time));
    if m.state == Pending::Sending {
        l.set_opacity(0.6);
    }
    // word effects are "fx:" links: they rain instead of opening
    let app = app.clone();
    l.connect_activate_link(move |_, uri| match uri.strip_prefix("fx:") {
        Some(e) => {
            app.rain(&[e.to_string()]);
            glib::Propagation::Stop
        }
        None => glib::Propagation::Proceed,
    });
    l
}

// One chip per emoji with its count; a click toggles your own.
fn reaction_chips(app: &Rc<App>, m: &Message, me: &str) -> gtk::Box {
    let chips = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    let mut counts: Vec<(String, usize)> = vec![];
    for r in &m.reactions {
        match counts.iter_mut().find(|(e, _)| *e == r.emoji) {
            Some((_, n)) => *n += 1,
            None => counts.push((r.emoji.clone(), 1)),
        }
    }
    let my = m.reactions.iter().find(|r| r.actor == me).map(|r| r.emoji.clone());
    for (e, n) in counts {
        let b = gtk::Button::with_label(&if n > 1 { format!("{e} {n}") } else { e.clone() });
        b.add_css_class("reacts");
        b.set_focusable(false);
        let yours = my.as_deref() == Some(e.as_str());
        if yours {
            b.add_css_class("me");
        }
        // who reacted, from the member list as it is when the tooltip shows
        let who: Vec<String> = m.reactions.iter().filter(|r| r.emoji == e).map(|r| r.actor.clone()).collect();
        let a = app.clone();
        b.set_has_tooltip(true);
        b.connect_query_tooltip(move |_, _, _, _, tip| {
            tip.set_text(Some(&a.who_reacted(&who)));
            true
        });
        let (app, m) = (app.clone(), m.clone());
        b.connect_clicked(move |_| app.react(&m, &e));
        chips.append(&b);
    }
    chips
}

// Hover over the row's line and focus show the action bar (its buttons are
// built the first time; most rows are never hovered). Keys on a focused
// message (the row itself, not text selected in it): ↑/↓ move, R replies,
// 1-6 react, Escape goes back.
fn add_row_controllers(app: &Rc<App>, m: &Message, row: &gtk::Box, line: &gtk::Overlay, actions: &gtk::Box) {
    let hover = gtk::EventControllerMotion::new();
    let (ah, mh, a) = (app.clone(), m.clone(), actions.downgrade());
    hover.connect_enter(move |_, _, _| a.upgrade().into_iter().for_each(|a| show_actions(&ah, &a, &mh)));
    let (a, r) = (actions.downgrade(), row.downgrade());
    hover.connect_leave(move |_| {
        if r.upgrade().is_some_and(|r| !r.has_focus()) {
            a.upgrade().into_iter().for_each(|a| a.set_visible(false));
        }
    });
    line.add_controller(hover.clone());

    let keys = gtk::EventControllerKey::new();
    let (ak, mk, r) = (app.clone(), m.clone(), row.downgrade());
    keys.connect_key_pressed(move |_, key, _, mods| {
        let on_row = r.upgrade().is_some_and(|r| r.has_focus());
        if !on_row || mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
            return glib::Propagation::Proceed;
        }
        let sent = mk.state == Pending::No; // nothing to reply or react to before it's sent
        match key {
            gdk::Key::Up | gdk::Key::Down => ak.focus_message(&mk.id, if key == gdk::Key::Up { -1 } else { 1 }),
            gdk::Key::Escape => {
                ak.compose.text.grab_focus();
            }
            gdk::Key::r | gdk::Key::R if sent => ak.set_reply(Some(mk.clone())),
            k => match k.to_unicode().and_then(|c| c.to_digit(10)).filter(|d| sent && (1..=6).contains(d)) {
                Some(d) => ak.react(&mk, QUICK[d as usize - 1]),
                None => return glib::Propagation::Proceed,
            },
        }
        glib::Propagation::Stop
    });
    row.add_controller(keys);

    // remember the focused message (refocused after a rebuild) and show its bar
    let focus = gtk::EventControllerFocus::new();
    let (af, mf, a) = (app.clone(), m.clone(), actions.downgrade());
    focus.connect_enter(move |_| {
        *af.view.focused.borrow_mut() = mf.id.clone();
        a.upgrade().into_iter().for_each(|a| show_actions(&af, &a, &mf));
    });
    let a = actions.downgrade();
    focus.connect_leave(move |_| {
        if !hover.contains_pointer() {
            a.upgrade().into_iter().for_each(|a| a.set_visible(false));
        }
    });
    row.add_controller(focus);
}

// Small avatars under the last message each person has read, on their own line.
fn seen_by(app: &App, seen: &[Reader]) -> gtk::Box {
    let names: Vec<&str> = seen.iter().map(|r| if r.name.is_empty() { "someone" } else { r.name.as_str() }).collect();
    let b = gtk::Box::new(gtk::Orientation::Horizontal, 2);
    b.add_css_class("seen");
    b.set_halign(gtk::Align::End);
    b.set_tooltip_text(Some(&format!("Seen by {}", names.join(", "))));
    for r in seen.iter().take(8) {
        b.append(&avatar(app, &r.picture, &r.name, 16));
    }
    if seen.len() > 8 {
        let more = gtk::Label::new(Some(&format!("+{}", seen.len() - 8)));
        more.add_css_class("ts");
        b.append(&more);
    }
    b
}
