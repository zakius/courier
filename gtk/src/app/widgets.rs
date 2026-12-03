// The widgets of the chat list and the conversation: avatars, chat rows,
// message rows with their media, and the image lightbox.
use super::{App, APP};
use crate::model::*;
use crate::mgccore::{full_picture, in_background, media_path, save_file, save_name, Source};
use crate::text::*;
use gtk::{gdk, gio, glib, prelude::*};
use std::cell::RefCell;
use std::collections::HashMap;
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
    if app.side.pins.borrow().as_ref().is_some_and(|p| p.contains(&t.key)) {
        let pin = gtk::Label::new(Some("📌"));
        pin.set_tooltip_text(Some("Pinned"));
        line.append(&pin);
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

// A GIF, video or voice clip: a play button until clicked. A video then
// opens over the window; a GIF or voice clip plays in place, and its
// player exists only while playing: stopping or scrolling the row away
// drops it, freeing the decoder.
fn player(src: Source, w: i32, h: i32, looping: bool, voice: bool, poster: Option<Source>) -> gtk::Widget {
    let o = gtk::Overlay::new();
    let base = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    o.set_child(Some(&base));
    if let Some(p) = poster {
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(w, h);
        base.append(&pic);
        base.set_overflow(gtk::Overflow::Hidden);
        APP.with(|a| a.borrow().iter().for_each(|a| a.image(&pic, p.clone(), w, h)));
    }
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
        // only videos count: a GIF started meanwhile mustn't cancel one
        let click = if looping || voice { 0 } else { PLAYS.with(|n| n.replace(n.get() + 1) + 1) };
        let (ow, pw, src) = (ow.clone(), play.downgrade(), src.clone());
        in_background(move || media_path(&src), move |path| {
            if let Some(play) = pw.upgrade() {
                play.set_sensitive(true);
            }
            match path {
                // the viewer doesn't need the row, which may have scrolled away
                Ok(path) if !looping && !voice => {
                    if PLAYS.with(|n| n.get()) == click {
                        APP.with(|a| a.borrow().iter().for_each(|a| video_viewer(a, &path)));
                    }
                }
                Ok(path) => {
                    let (Some(o), Some(play)) = (ow.upgrade(), pw.upgrade()) else { return }; // scrolled away meanwhile
                    play_in(&o, &play, &path, w, h, looping);
                }
                Err(e) => APP.with(|a| a.borrow().iter().for_each(|a| a.notice(&format!("Can't play it: {e}"), true))),
            }
        });
    });
    o.upcast()
}

// Ends a player's playback for good: it pauses now, so a stopped clip
// can't keep playing unseen, and its pipeline is torn down a second later.
// Tearing it down while it plays crashes GStreamer's player thread (a use
// after free in gst_play_main, seen in core dumps).
fn end(v: &gtk::Video) {
    let Some(s) = v.media_stream() else { return };
    s.pause();
    v.set_media_stream(None::<&gtk::MediaStream>);
    glib::timeout_add_local_once(std::time::Duration::from_secs(1), move || {
        if let Some(f) = s.downcast_ref::<gtk::MediaFile>() {
            f.clear();
        }
    });
}

// A video plays over the whole window, like a picture in the lightbox: in
// the chat it would redraw the conversation on every frame, and its close
// button would sit on the video.
fn video_viewer(app: &App, path: &std::path::Path) {
    // one at a time: a second video started while the first loaded replaces it
    close_video(app);
    let col = gtk::Box::new(gtk::Orientation::Vertical, 0);
    col.add_css_class("lightbox");
    // it takes the keys while it shows, so typing doesn't reach the message box behind it
    col.set_focusable(true);
    let close = gtk::Button::with_label("✕");
    close.add_css_class("viewer-close");
    close.set_tooltip_text(Some("Close (Esc)"));
    close.set_halign(gtk::Align::End);
    close.set_focusable(false);
    col.append(&close);
    let v = gtk::Video::for_file(Some(&gio::File::for_path(path)));
    v.set_autoplay(true);
    v.set_vexpand(true);
    // the window closing frees it too
    v.connect_unmap(end);
    col.append(&v);
    close.connect_clicked(|_| APP.with(|a| a.borrow().iter().for_each(|a| close_video(a))));
    let keys = gtk::EventControllerKey::new();
    let vw = v.downgrade();
    keys.connect_key_pressed(move |_, k, _, _| {
        if k == gdk::Key::Escape {
            APP.with(|a| a.borrow().iter().for_each(|a| close_video(a)));
        } else if k == gdk::Key::space {
            if let Some(s) = vw.upgrade().and_then(|v| v.media_stream()) {
                s.set_playing(!s.is_playing());
            }
        }
        glib::Propagation::Stop
    });
    col.add_controller(keys);
    VIEWER.with(|w| w.borrow_mut().set(Some(&col)));
    app.top.add_overlay(&col);
    col.grab_focus();
}

pub fn video_open() -> bool {
    VIEWER.with(|w| w.borrow().upgrade().is_some())
}

fn close_video(app: &App) {
    let Some(col) = VIEWER.with(|w| w.replace(glib::WeakRef::new()).upgrade()) else { return };
    PLAYS.with(|n| n.set(n.get() + 1));
    if let Some(v) = col.last_child().and_downcast::<gtk::Video>() {
        end(&v);
    }
    app.top.remove_overlay(&col);
    app.compose.text.grab_focus();
}

// Plays a downloaded GIF or voice clip over its play button.
fn play_in(o: &gtk::Overlay, play: &gtk::Button, path: &std::path::Path, w: i32, h: i32, looping: bool) {
    let v = gtk::Video::for_file(Some(&gio::File::for_path(path)));
    v.set_autoplay(true);
    v.set_loop(looping);
    v.set_size_request(w, h);
    o.add_overlay(&v);
    o.set_measure_overlay(&v, true);
    play.set_visible(false);
    // a row that scrolls away or a chat that closes frees the player: end it
    // first, the safe way (unmap comes before the player is freed)
    v.connect_unmap(end);
    let (ow, vw, pw) = (o.downgrade(), v.downgrade(), play.downgrade());
    let stop = move |close: Option<&gtk::Button>| {
        let (Some(o), Some(v), Some(play)) = (ow.upgrade(), vw.upgrade(), pw.upgrade()) else { return };
        end(&v);
        o.remove_overlay(&v);
        if let Some(c) = close {
            o.remove_overlay(c);
        }
        play.set_visible(true);
    };
    // a click on a GIF stops it; a voice clip has its own controls and a close button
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
            let name = if a.name.is_empty() { kind.to_string() } else { a.name.clone() };
            picture_menu(&clip, src.clone(), name.clone());
            if kind == "image" {
                clip.set_cursor_from_name(Some("zoom-in"));
                let click = gtk::GestureClick::new();
                let b = broken.downgrade();
                click.connect_released(move |_, _, _, _| {
                    let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                    if b.upgrade().is_none_or(|b| !b.is_visible()) {
                        lightbox(&app, src.clone(), name.clone());
                    }
                });
                clip.add_controller(click);
            }
            o.upcast()
        }
        "gif" | "video" => {
            let (w, h) = fit(a.w, a.h);
            player(src, w, h, kind == "gif", false, None)
        }
        "audio" => player(src, 300, 48, false, true, None),
        "link" => {
            let card = link_card(app, src, a);
            // a shared link can arrive with no text at all; its address then
            // shows under the card, so it can be seen and copied
            let web = a.href.starts_with("http://") || a.href.starts_with("https://");
            // ...unless the text already has it, however it's written there
            let bare = |s: &str| {
                let s = s.to_lowercase();
                let s = s.trim_start_matches("https://").trim_start_matches("http://");
                s.trim_start_matches("www.").trim_end_matches('/').to_string()
            };
            if !web || m.text.to_lowercase().contains(&bare(&a.href)) {
                return card;
            }
            let b = gtk::Box::new(gtk::Orientation::Vertical, 2);
            b.append(&card);
            let l = gtk::Label::new(None);
            l.set_markup(&format!("<a href=\"{0}\">{0}</a>", glib::markup_escape_text(&a.href)));
            l.set_xalign(0.0);
            l.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            l.set_max_width_chars(48);
            l.set_tooltip_text(Some(&a.href));
            l.add_css_class("card-link");
            b.append(&l);
            b.upcast()
        }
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

thread_local! {
    // each link's preview this session: a row that scrolls back in is built
    // at its full size at once, and a link is fetched only once
    static EMBEDS: RefCell<HashMap<String, Preview>> = Default::default();
    // the open video viewer, if any
    static VIEWER: RefCell<glib::WeakRef<gtk::Box>> = Default::default();
    // counts play clicks and viewer closes: a video opens only if nothing
    // happened since its click, so a slow download can't replace a later one
    static PLAYS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

enum Preview {
    // the cards waiting for it: a row can be rebuilt while it loads
    Loading(Vec<Box<dyn Fn(&Rc<Embed>)>>),
    // when: a failure may pass (a network blip), so it's tried again later
    Failed(std::time::Instant),
    Ready(Rc<Embed>),
}

// A post on X, or on a site that mirrors X's links. Meta's preview of one
// never carries the post itself. The core decides for good; this only picks
// which links to ask it about.
fn is_x_post(href: &str) -> bool {
    let Ok(u) = glib::Uri::parse(href, glib::UriFlags::NONE) else { return false };
    let host = u.host().map(|h| h.to_lowercase()).unwrap_or_default();
    let host = host.strip_prefix("www.").or_else(|| host.strip_prefix("mobile.")).unwrap_or(&host);
    // /<user>/status/<id>, as the core matches it
    let path: Vec<String> = u.path().split('/').map(String::from).collect();
    let post = path.len() >= 4 && !path[1].is_empty() && path[2] == "status" && !path[3].is_empty() && path[3].bytes().all(|b| b.is_ascii_digit());
    ["x.com", "twitter.com", "fxtwitter.com", "fixupx.com", "vxtwitter.com", "fixvx.com"].contains(&host) && post
}

// A link preview: Meta's card, filled in from the link itself when it's an X
// post or Meta's card has no picture.
fn link_card(app: &App, src: Source, a: &Media) -> gtk::Widget {
    let card = gtk::Box::new(gtk::Orientation::Vertical, 4);
    card.add_css_class("card");
    card.set_size_request(300, -1);
    // the sender controls preview links; only web links open, or are fetched
    let web = a.href.starts_with("http://") || a.href.starts_with("https://");
    let x = web && is_x_post(&a.href);
    if web {
        card.set_tooltip_text(Some(&a.href));
        card.set_cursor_from_name(Some("pointer"));
        let href = a.href.clone();
        let click = gtk::GestureClick::new();
        // a video's play button and controls are its own. Decided on press:
        // by the release, a stopped GIF is gone, and a play button that's
        // waiting for its video is insensitive (hence INSENSITIVE here).
        let ours = Rc::new(std::cell::Cell::new(false));
        let o = ours.clone();
        click.connect_pressed(move |g, _, x, y| {
            let Some(card) = g.widget() else { return };
            let mut at = card.pick(x, y, gtk::PickFlags::INSENSITIVE);
            o.set(true);
            while let Some(w) = at {
                if w.is::<gtk::Video>() || w.is::<gtk::Button>() {
                    o.set(false);
                    break;
                }
                at = if w == card { None } else { w.parent() };
            }
        });
        // a drag, or a release outside the card, is no click
        let o = ours.clone();
        click.connect_stopped(move |_| o.set(false));
        click.connect_released(move |g, n, x, y| {
            let Some(card) = g.widget() else { return };
            if n == 1 && ours.get() && card.contains(x, y) {
                let win = card.root().and_downcast::<gtk::Window>();
                gtk::UriLauncher::new(&href).launch(win.as_ref(), gio::Cancellable::NONE, |_| {});
            }
        });
        card.add_controller(click);
    }
    // only X posts and cards Meta left without a picture use the link's own preview
    if !web || !(x || (a.url.is_empty() && a.wa.is_empty())) {
        fill_card(app, &card, &src, a, None, x);
        return card.upcast();
    }
    let ready = EMBEDS.with(|m| match m.borrow().get(&a.href) {
        Some(Preview::Ready(e)) => Some(e.clone()),
        _ => None,
    });
    fill_card(app, &card, &src, a, ready.as_deref(), x);
    if ready.is_some() {
        return card.upcast();
    }
    // filled in when the preview arrives, if the card is still shown
    let refill: Box<dyn Fn(&Rc<Embed>)> = {
        let (cw, src, a) = (card.downgrade(), src.clone(), a.clone());
        Box::new(move |e| {
            let (Some(card), Some(app)) = (cw.upgrade(), APP.with(|a| a.borrow().clone())) else { return };
            fill_card(&app, &card, &src, &a, Some(e), x);
        })
    };
    let start = EMBEDS.with(|m| {
        let mut m = m.borrow_mut();
        match m.get_mut(&a.href) {
            Some(Preview::Loading(waiting)) => {
                waiting.push(refill);
                false
            }
            Some(Preview::Failed(at)) if at.elapsed().as_secs() < 60 => false,
            _ => {
                m.insert(a.href.clone(), Preview::Loading(vec![refill]));
                true
            }
        }
    });
    if start {
        let href = a.href.clone();
        in_background(
            {
                let href = href.clone();
                move || crate::mgccore::embed(&href)
            },
            move |r| {
                // offline or unreachable: Meta's cards stay as they are
                let e = r.ok().map(Rc::new);
                let keep = match &e {
                    Some(e) => Preview::Ready(e.clone()),
                    None => Preview::Failed(std::time::Instant::now()),
                };
                let was = EMBEDS.with(|m| m.borrow_mut().insert(href, keep));
                if let (Some(Preview::Loading(waiting)), Some(e)) = (was, e) {
                    waiting.iter().for_each(|refill| refill(&e));
                }
            },
        );
    }
    card.upcast()
}

// (Re)builds a card's content: pictures, then title, text and domain.
fn fill_card(app: &App, card: &gtk::Box, src: &Source, a: &Media, e: Option<&Embed>, x: bool) {
    while let Some(c) = card.first_child() {
        card.remove(&c);
    }
    let none = Embed::default();
    let e = e.unwrap_or(&none);
    let picture = |src: Source, w: i32, h: i32| {
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(w, h);
        let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        clip.set_overflow(gtk::Overflow::Hidden);
        clip.add_css_class("media");
        clip.append(&pic);
        picture_menu(&clip, src.clone(), "image".into());
        let c = clip.downgrade(); // a picture that can't be had leaves no empty box
        app.image_or(&pic, src, w, h, Some(Rc::new(move || c.upgrade().into_iter().for_each(|c| c.set_visible(false)))));
        card.append(&clip);
    };
    // an X post's own pictures at their shape, as the post shows them
    let tall = |w: i32, h: i32| if w > 0 && h > 0 { (300 * h as i64 / w as i64).clamp(80, PAGE_MAX as i64) as i32 } else { 200 };
    if x && (!e.images.is_empty() || e.video.is_some()) {
        for img in e.images.iter().take(4) {
            picture(Source::Web { url: img.url.clone(), video: false }, 300, tall(img.w, img.h));
        }
        if let Some(v) = &e.video {
            let poster = (!v.thumb.is_empty()).then(|| Source::Web { url: v.thumb.clone(), video: false });
            let p = player(Source::Web { url: v.url.clone(), video: true }, 300, tall(v.w, v.h), v.looping, false, poster);
            p.set_halign(gtk::Align::Start);
            card.append(&p);
        }
    } else if !a.url.is_empty() || !a.wa.is_empty() {
        picture(src.clone(), 300, 160);
    } else if let Some(img) = e.images.first() {
        picture(Source::Web { url: img.url.clone(), video: false }, 300, 160);
    }
    let domain = glib::Uri::parse(&a.href, glib::UriFlags::NONE).ok().and_then(|u| u.host()).map(|h| h.trim_start_matches("www.").to_string()).unwrap_or_default();
    let texts = gtk::Box::new(gtk::Orientation::Vertical, 4);
    let line = |text: &str, class: &str, lines: i32| {
        let l = gtk::Label::new(Some(text));
        l.set_xalign(0.0);
        l.set_wrap(true);
        l.set_max_width_chars(40);
        l.set_lines(lines);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.add_css_class(class);
        texts.append(&l);
    };
    let pick = |own: &str, meta: &str| if own.is_empty() { meta.to_string() } else { own.to_string() };
    let title = pick(if x { &e.author } else { &e.title }, &a.title);
    let desc = pick(&e.text, &a.desc);
    // Meta's subtitle is often just the domain, and a bare link's title too
    let is_domain = |t: &str| t.trim().trim_start_matches("www.").eq_ignore_ascii_case(&domain);
    if !title.is_empty() {
        line(&title, "card-title", 3);
    }
    if !desc.is_empty() && !is_domain(&desc) {
        line(&desc, "card-desc", if x { 15 } else { 3 });
    }
    if !domain.is_empty() && !is_domain(&title) {
        line(&domain, "card-domain", 1);
    }
    card.append(&texts);
}

// The full image, over the window; a click or Escape closes it.
fn lightbox(app: &App, src: Source, name: String) {
    let w = gtk::Window::builder().transient_for(&app.win).modal(true).decorated(false).destroy_with_parent(true).build();
    w.add_css_class("lightbox");
    let pic = gtk::Picture::new();
    pic.set_can_shrink(true);
    pic.set_content_fit(gtk::ContentFit::Contain);
    pic.set_hexpand(true);
    // a box, which takes its children down with it: the picture menu hangs
    // off the window's child, and a picture would leave it dangling
    let holder = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    holder.append(&pic);
    w.set_child(Some(&holder));
    let (ww, wh) = (app.win.width().max(400), app.win.height().max(300));
    w.set_default_size(ww, wh);
    picture_menu(&pic, src.clone(), name);
    let wf = w.downgrade(); // nothing to show: no empty lightbox
    app.image_or(&pic, src, ww, wh, Some(Rc::new(move || wf.upgrade().into_iter().for_each(|w| w.close()))));
    let click = gtk::GestureClick::new();
    let wc = w.downgrade();
    click.connect_released(move |g, _, _, _| {
        let Some(w) = wc.upgrade() else { return };
        // a click in the picture menu, which has a surface of its own, isn't one on the picture
        if g.current_event().and_then(|e| e.surface()) == w.surface() {
            w.close();
        }
    });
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

// A right click on a picture offers to copy it, save it, or open it in the
// image viewer.
fn picture_menu(w: &impl IsA<gtk::Widget>, src: Source, name: String) {
    let actions = gio::SimpleActionGroup::new();
    let copy = gio::SimpleAction::new("copy", None);
    let s = src.clone();
    copy.connect_activate(move |_, _| {
        with_file(&s, |_, path| {
            in_background(move || full_picture(&path), |pixels| {
                let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                let Some(p) = pixels else {
                    app.notice("Couldn't copy the picture", true);
                    return;
                };
                let format = if p.alpha { gdk::MemoryFormat::R8g8b8a8 } else { gdk::MemoryFormat::R8g8b8 };
                let t = gdk::MemoryTexture::new(p.w, p.h, format, &p.bytes, p.stride);
                app.win.clipboard().set_texture(&t);
            });
        });
    });
    actions.add_action(&copy);
    let save = gio::SimpleAction::new("save", None);
    let (s, n) = (src.clone(), name.clone());
    save.connect_activate(move |_, _| APP.with(|a| a.borrow().iter().for_each(|a| save_file(a.tx.clone(), s.clone(), n.clone()))));
    actions.add_action(&save);
    let save_as = gio::SimpleAction::new("save-as", None);
    let (s, ww) = (src.clone(), w.upcast_ref::<gtk::Widget>().downgrade());
    save_as.connect_activate(move |_, _| {
        let (name, ww) = (name.clone(), ww.clone());
        with_file(&s, move |app, from| {
            let d = gtk::FileDialog::builder().title("Save picture").modal(true).initial_name(save_name(&from, &name)).build();
            if let Some(dir) = glib::user_special_dir(glib::UserDirectory::Downloads) {
                d.set_initial_folder(Some(&gio::File::for_path(dir)));
            }
            // over the lightbox when it's open there
            let parent = ww.upgrade().and_then(|w| w.root()).and_downcast::<gtk::Window>().unwrap_or_else(|| app.win.clone().upcast());
            d.save(Some(&parent), gio::Cancellable::NONE, move |r| {
                let Some(dest) = r.ok().and_then(|f| f.path()) else { return }; // cancelled
                in_background(move || std::fs::copy(&from, &dest).map(|_| dest), |r| {
                    APP.with(|a| a.borrow().iter().for_each(|a| match &r {
                        Ok(dest) => a.notice(&format!("Saved {}", dest.display()), false),
                        Err(e) => a.notice(&format!("Couldn't save the picture: {e}"), true),
                    }));
                });
            });
        });
    });
    actions.add_action(&save_as);
    let open = gio::SimpleAction::new("open", None);
    open.connect_activate(move |_, _| {
        with_file(&src, |app, path| {
            gtk::FileLauncher::new(Some(&gio::File::for_path(path))).launch(Some(&app.win), gio::Cancellable::NONE, |r| {
                if r.is_err() {
                    APP.with(|a| a.borrow().iter().for_each(|a| a.notice("No app to open the picture with", true)));
                }
            });
        });
    });
    actions.add_action(&open);

    let menu = gio::Menu::new();
    menu.append(Some("Copy image"), Some("pic.copy"));
    menu.append(Some("Save to Downloads"), Some("pic.save"));
    menu.append(Some("Save as…"), Some("pic.save-as"));
    menu.append(Some("Open in image viewer"), Some("pic.open"));
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.connect_pressed(move |g, _, x, y| {
        if let Some(w) = g.widget() {
            popup_menu(&w, x, y, &menu, "pic", &actions);
        }
        g.set_state(gtk::EventSequenceState::Claimed);
    });
    w.add_controller(click);
}

// Opens a context menu at (x, y) in w; its items run `prefix.<name>` from actions.
pub fn popup_menu(w: &gtk::Widget, x: f64, y: f64, menu: &gio::Menu, prefix: &str, actions: &gio::SimpleActionGroup) {
    // on the window's content, not in the chat: the menu takes the focus,
    // and the chat list scrolls to the row that holds it
    let Some(host) = w.root().and_downcast::<gtk::Window>().and_then(|r| r.child()) else { return };
    let Some(at) = w.compute_point(&host, &gtk::graphene::Point::new(x as f32, y as f32)) else { return };
    let pop = gtk::PopoverMenu::from_model(Some(menu));
    pop.insert_action_group(prefix, Some(actions));
    pop.set_parent(&host);
    pop.set_has_arrow(false);
    pop.set_pointing_to(Some(&gdk::Rectangle::new(at.x() as i32, at.y() as i32, 1, 1)));
    // later: the chosen item's action runs after the menu closes, and
    // needs the menu still in place to find it
    pop.connect_closed(|p| {
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    pop.popup();
}

// The picture's file, which the core may have to download first.
fn with_file(src: &Source, then: impl FnOnce(&App, std::path::PathBuf) + 'static) {
    let src = src.clone();
    in_background(move || media_path(&src), move |r| {
        let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
        match r {
            Ok(path) => then(&app, path),
            Err(e) => app.notice(&format!("Can't get the picture: {e}"), true),
        }
    });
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
pub fn message_row(app: &Rc<App>, m: &Message, first: bool, last: bool, group: bool, seen: &[Reader], flash: bool, newest: bool) -> gtk::Widget {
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
    // the newest message keeps room for seen-by avatars, so the first one
    // to read it moves nothing
    let body: gtk::Widget = if seen.is_empty() && !newest {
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
    if names.is_empty() {
        // an unseen avatar: the strip is as tall empty as filled
        let room = avatar(app, "", "", 16);
        room.set_opacity(0.0);
        b.append(&room);
    } else {
        b.set_tooltip_text(Some(&format!("Seen by {}", names.join(", "))));
    }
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

#[cfg(test)]
mod tests {
    use super::is_x_post;

    #[test]
    fn x_posts() {
        assert!(is_x_post("https://x.com/someone/status/123?s=20"));
        assert!(is_x_post("https://fxtwitter.com/someone/status/123"));
        assert!(is_x_post("https://mobile.twitter.com/someone/status/456/photo/1"));
        assert!(!is_x_post("https://x.com/someone"));
        assert!(!is_x_post("https://x.com/i/web/status/123"));
        assert!(!is_x_post("https://x.com.evil.example/someone/status/123"));
        assert!(!is_x_post("https://www.www.x.com/someone/status/123"));
    }
}
