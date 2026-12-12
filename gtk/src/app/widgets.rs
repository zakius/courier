// The widgets of the chat list and the conversation: avatars, chat rows,
// message rows with their media, and the image lightbox.
use super::{App, RowKind, APP};
use crate::model::*;
use crate::mgccore::{full_picture, in_background, media_path, save_file, save_name, Source};
use crate::text::*;
use gtk::{gdk, gio, glib, prelude::*};
use std::borrow::Cow;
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
    fallback.set_attributes(Some(&avatar_attrs(size)));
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
            clip.set_size_request(w, h);
            clip.set_overflow(gtk::Overflow::Hidden);
            if kind == "image" {
                clip.add_css_class("media"); // stickers have their own transparency
            }
            clip.set_halign(gtk::Align::Start);
            clip.append(&pic);
            load_or_offer_retry(app, &clip, &pic, src.clone(), w, h);
            if m.state != Pending::No {
                return clip.upcast(); // the file being sent
            }
            let name = if a.name.is_empty() { kind.to_string() } else { a.name.clone() };
            picture_menu(&clip, src.clone(), name.clone());
            if kind == "image" {
                clip.set_cursor_from_name(Some("zoom-in"));
                let click = gtk::GestureClick::new();
                let p = pic.downgrade();
                click.connect_released(move |_, _, _, _| {
                    let Some(app) = APP.with(|a| a.borrow().clone()) else { return };
                    if p.upgrade().is_some_and(|p| p.is_visible()) {
                        lightbox(&app, src.clone(), name.clone());
                    }
                });
                clip.add_controller(click);
            }
            clip.upcast()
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
            l.set_single_line_mode(true);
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

// A message picture; lazily builds "Image unavailable · Retry" inside `clip`
// only if loading actually fails, avoiding 4 eager widgets per image.
fn load_or_offer_retry(app: &App, clip: &gtk::Box, pic: &gtk::Picture, src: Source, w: i32, h: i32) {
    let (cw, pw, retry_src) = (clip.downgrade(), pic.downgrade(), src.clone());
    app.image_or(
        pic,
        src,
        w,
        h,
        Some(Rc::new(move || {
            let (Some(clip), Some(pic)) = (cw.upgrade(), pw.upgrade()) else { return };
            pic.set_visible(false);
            let broken = gtk::Box::new(gtk::Orientation::Vertical, 4);
            broken.set_hexpand(true);
            broken.set_vexpand(true);
            broken.set_halign(gtk::Align::Center);
            broken.set_valign(gtk::Align::Center);
            let why = gtk::Label::new(Some("Image unavailable"));
            why.add_css_class("muted");
            why.set_wrap(true);
            why.set_justify(gtk::Justification::Center);
            let retry = gtk::Button::with_label("Retry");
            retry.add_css_class("retry");
            broken.append(&why);
            broken.append(&retry);
            clip.append(&broken);
            let (cw, pw, bw, src) = (clip.downgrade(), pic.downgrade(), broken.downgrade(), retry_src.clone());
            retry.connect_clicked(move |_| {
                let (Some(app), Some(clip), Some(pic), Some(broken)) =
                    (APP.with(|a| a.borrow().clone()), cw.upgrade(), pw.upgrade(), bw.upgrade())
                else {
                    return;
                };
                clip.remove(&broken);
                pic.set_visible(true);
                load_or_offer_retry(&app, &clip, &pic, src.clone(), w, h);
            });
        })),
    );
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
    // shared immutable Pango attribute lists for bold labels and avatar initials
    static BOLD_ATTRS: gtk::pango::AttrList = {
        let attrs = gtk::pango::AttrList::new();
        attrs.insert(gtk::pango::AttrInt::new_weight(gtk::pango::Weight::Bold));
        attrs
    };
    static AVATAR_16_ATTRS: gtk::pango::AttrList = {
        let attrs = gtk::pango::AttrList::new();
        attrs.insert(gtk::pango::AttrSize::new_size_absolute(16 * gtk::pango::SCALE * 45 / 100));
        attrs
    };
    static AVATAR_28_ATTRS: gtk::pango::AttrList = {
        let attrs = gtk::pango::AttrList::new();
        attrs.insert(gtk::pango::AttrSize::new_size_absolute(28 * gtk::pango::SCALE * 45 / 100));
        attrs
    };
    static AVATAR_40_ATTRS: gtk::pango::AttrList = {
        let attrs = gtk::pango::AttrList::new();
        attrs.insert(gtk::pango::AttrSize::new_size_absolute(40 * gtk::pango::SCALE * 45 / 100));
        attrs
    };
}

fn bold_attrs() -> gtk::pango::AttrList {
    BOLD_ATTRS.with(|a| a.clone())
}

fn avatar_attrs(size: i32) -> gtk::pango::AttrList {
    match size {
        16 => AVATAR_16_ATTRS.with(|a| a.clone()),
        28 => AVATAR_28_ATTRS.with(|a| a.clone()),
        40 => AVATAR_40_ATTRS.with(|a| a.clone()),
        _ => {
            let attrs = gtk::pango::AttrList::new();
            attrs.insert(gtk::pango::AttrSize::new_size_absolute(size * gtk::pango::SCALE * 45 / 100));
            attrs
        }
    }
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

// Caps oversized label text before Pango shapes and line-breaks hidden lines
// that would only be ellipsized away during height-for-width measurement.
fn truncate_chars(s: &str, max_chars: usize) -> Cow<'_, str> {
    if s.len() <= max_chars {
        return Cow::Borrowed(s);
    }
    let Some((idx, _)) = s.char_indices().nth(max_chars) else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(idx + '…'.len_utf8());
    out.push_str(s[..idx].trim_end());
    out.push('…');
    Cow::Owned(out)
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
    let line = |text: &str, class: &str, lines: i32, max_chars: usize| {
        let text = truncate_chars(text, max_chars);
        let l = gtk::Label::new(Some(&text));
        l.set_xalign(0.0);
        if lines == 1 {
            l.set_single_line_mode(true);
        } else {
            l.set_wrap(true);
            l.set_lines(lines);
        }
        l.set_max_width_chars(40);
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
        l.add_css_class(class);
        texts.append(&l);
    };
    let title = if x {
        if e.author.is_empty() { a.title.as_str() } else { e.author.as_str() }
    } else if e.title.is_empty() {
        a.title.as_str()
    } else {
        e.title.as_str()
    };
    let desc = if e.text.is_empty() { a.desc.as_str() } else { e.text.as_str() };
    // Meta's subtitle is often just the domain, and a bare link's title too
    let is_domain = |t: &str| t.trim().trim_start_matches("www.").eq_ignore_ascii_case(&domain);
    if !title.is_empty() {
        line(title, "card-title", 3, 180);
    }
    if !desc.is_empty() && !is_domain(desc) {
        let (lines, max_chars) = if x { (15, 900) } else { (3, 220) };
        line(desc, "card-desc", lines, max_chars);
    }
    if !domain.is_empty() && !is_domain(title) {
        line(&domain, "card-domain", 1, 120);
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
// image viewer. The actions and menu are built lazily on demand when clicked.
fn picture_menu(w: &impl IsA<gtk::Widget>, src: Source, name: String) {
    let click = gtk::GestureClick::new();
    click.set_button(gdk::BUTTON_SECONDARY);
    click.connect_pressed(move |g, _, x, y| {
        if let Some(w) = g.widget() {
            open_picture_menu(&w, x, y, src.clone(), name.clone());
        }
        g.set_state(gtk::EventSequenceState::Claimed);
    });
    w.add_controller(click);
}

fn open_picture_menu(w: &gtk::Widget, x: f64, y: f64, src: Source, name: String) {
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
    let (s, ww) = (src.clone(), w.downgrade());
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
    popup_menu(w, x, y, &menu, "pic", &actions);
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

// Mutable per-bind state for a recycled message row slot.
struct RowState {
    msg: Option<Rc<Message>>,
    reply_id: String,
    anchor: glib::WeakRef<gtk::Widget>,
    mine: bool,
    flash: bool,
    last_margin: i32,
    simple_class: Option<&'static str>,
    avatar_name: Option<String>,
    avatar_url: String,
    bubble_has_markup: bool,
    bubble_wrap: bool,
    seen_has_tooltip: bool,
}

struct ReplyWidgets {
    box_: gtk::Box,
    who: gtk::Label,
    what: gtk::Label,
}

struct ReactionChipState {
    emoji: String,
    who: Vec<String>,
}

struct ReactionChip {
    button: gtk::Button,
    state: Rc<RefCell<ReactionChipState>>,
    mine: bool,
}

struct SeenAvatarSlot {
    overlay: gtk::Overlay,
    fallback: gtk::Label,
    pic: gtk::Picture,
    name: Option<String>,
    url: String,
}

impl SeenAvatarSlot {
    fn new() -> Self {
        let fallback = gtk::Label::new(None);
        fallback.add_css_class("avatar");
        fallback.set_size_request(16, 16);
        fallback.set_attributes(Some(&avatar_attrs(16)));
        let pic = gtk::Picture::new();
        pic.set_content_fit(gtk::ContentFit::Cover);
        pic.set_size_request(16, 16);
        let clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        clip.add_css_class("avatar-clip");
        clip.set_overflow(gtk::Overflow::Hidden);
        clip.append(&pic);
        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&fallback));
        overlay.add_overlay(&clip);
        overlay.set_valign(gtk::Align::Center);
        overlay.set_visible(false);
        Self { overlay, fallback, pic, name: None, url: String::new() }
    }
}

// Recycled rows track a widget's own visible flag (get_visible), never
// is_visible: that is false while any parent is hidden, so a hide would be
// skipped and the widget would reappear when its parent is shown again.
#[inline]
fn set_vis(w: &impl IsA<gtk::Widget>, vis: bool) {
    if w.get_visible() != vis {
        w.set_visible(vis);
    }
}

// One recycled row in the conversation ListView. Built once in connect_setup
// and updated in place on connect_bind so common text messages allocate and
// destroy zero widgets across chat switches and scrolling.
pub(super) struct MessageRowSlot {
    pub(super) root: gtk::Box,
    simple_label: gtk::Label,
    aux_box: gtk::Box,
    msg_outer: gtk::Box,
    row: gtk::Box,
    hover: gtk::EventControllerMotion,
    avatar_slot: gtk::Box,
    avatar_overlay: gtk::Overlay,
    avatar_fallback: gtk::Label,
    avatar_pic: gtk::Picture,
    col: gtk::Box,
    sender_label: gtk::Label,
    reply_widgets: RefCell<Option<ReplyWidgets>>,
    media_box: gtk::Box,
    bubble_line: gtk::Box,
    bubble: gtk::Label,
    ts_label: gtk::Label,
    reactions_box: gtk::Box,
    reaction_chips: RefCell<Vec<ReactionChip>>,
    failed_box: RefCell<Option<gtk::Box>>,
    seen_box: gtk::Box,
    seen_spacer: gtk::Box,
    seen_items: gtk::Box,
    seen_avatars: RefCell<Vec<SeenAvatarSlot>>,
    seen_more: RefCell<Option<gtk::Label>>,
    state: Rc<RefCell<RowState>>,
}

fn clear_box(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

// The single shared floating hover bar's 7 buttons: built lazily once on first
// hover/focus, always reading the currently targeted message from `hover_target`.
pub(super) fn ensure_action_buttons(app: &Rc<App>) {
    let actions = &app.view.actions_bar;
    if actions.first_child().is_some() {
        return;
    }
    for (i, e) in QUICK.iter().enumerate() {
        let b = gtk::Button::with_label(e);
        b.set_focusable(false); // a hidden bar must not keep keyboard focus
        b.set_tooltip_text(Some(&format!("React {e} ({})", i + 1)));
        let app = app.clone();
        b.connect_clicked(move |_| {
            let msg = app.view.hover_target.borrow().as_ref().map(|t| t.msg.clone());
            if let Some(m) = msg {
                app.react(&m, e);
            }
        });
        actions.append(&b);
    }
    let b = gtk::Button::with_label("↩");
    b.set_focusable(false);
    b.set_tooltip_text(Some("Reply (R)"));
    let app = app.clone();
    b.connect_clicked(move |_| {
        let msg = app.view.hover_target.borrow().as_ref().map(|t| t.msg.clone());
        if let Some(m) = msg {
            app.set_reply(Some((*m).clone()));
        }
    });
    actions.append(&b);
}

impl MessageRowSlot {
    pub(super) fn new(app: &Rc<App>) -> Self {
        let state = Rc::new(RefCell::new(RowState {
            msg: None,
            reply_id: String::new(),
            anchor: glib::WeakRef::new(),
            mine: false,
            flash: false,
            last_margin: 2,
            simple_class: None,
            avatar_name: None,
            avatar_url: String::new(),
            bubble_has_markup: false,
            bubble_wrap: false,
            seen_has_tooltip: false,
        }));

        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);

        let simple_label = gtk::Label::new(None);
        simple_label.set_visible(false);
        root.append(&simple_label);

        let aux_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        aux_box.set_visible(false);
        root.append(&aux_box);

        // Sender avatar slot (shown for incoming messages; overlay shown on last in run).
        let avatar_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        avatar_slot.set_size_request(28, 28);
        avatar_slot.set_valign(gtk::Align::End);
        let avatar_fallback = gtk::Label::new(None);
        avatar_fallback.add_css_class("avatar");
        avatar_fallback.set_size_request(28, 28);
        avatar_fallback.set_attributes(Some(&avatar_attrs(28)));
        let avatar_pic = gtk::Picture::new();
        avatar_pic.set_content_fit(gtk::ContentFit::Cover);
        avatar_pic.set_size_request(28, 28);
        let avatar_clip = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        avatar_clip.add_css_class("avatar-clip");
        avatar_clip.set_overflow(gtk::Overflow::Hidden);
        avatar_clip.append(&avatar_pic);
        let avatar_overlay = gtk::Overlay::new();
        avatar_overlay.set_child(Some(&avatar_fallback));
        avatar_overlay.add_overlay(&avatar_clip);
        avatar_overlay.set_valign(gtk::Align::Center);
        avatar_overlay.set_visible(false);
        avatar_slot.append(&avatar_overlay);

        // Message column: sender name, reply quote, media, bubble+ts, reactions, failed actions.
        let col = gtk::Box::new(gtk::Orientation::Vertical, 2);
        col.set_halign(gtk::Align::Start);

        let sender_label = gtk::Label::new(None);
        sender_label.add_css_class("sender");
        sender_label.set_xalign(0.0);
        sender_label.set_visible(false);
        col.append(&sender_label);

        let media_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        media_box.set_halign(gtk::Align::Start);
        media_box.set_visible(false);
        col.append(&media_box);

        let bubble = gtk::Label::new(None);
        // Wrap is toggled per message in bind_msg so short single-line bubbles
        // use single-pass CONSTANT_SIZE measurement instead of HEIGHT_FOR_WIDTH.
        bubble.set_wrap(false);
        bubble.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        bubble.set_xalign(0.0);
        bubble.set_max_width_chars(60);
        // Enabled lazily on hover/focus so freshly bound rows skip GtkLabelSelectionInfo overhead.
        bubble.set_selectable(false);
        bubble.add_css_class("bubble");
        bubble.set_has_tooltip(true);
        {
            let st = state.clone();
            bubble.connect_query_tooltip(move |l, _, _, _, tip| {
                if l.current_uri().is_some() {
                    return false; // let GTK show the link / word-effect title
                }
                // GTK can run this synchronously from inside bind_msg (set_tooltip_text on a hovered
                // row), while bind_msg still holds the state mutably: skip the tooltip then.
                let Ok(st) = st.try_borrow() else { return false };
                let Some(ts) = st.msg.as_ref().map(|m| m.ts) else { return false };
                let full = fmt_full_time(ts);
                if full.is_empty() {
                    return false;
                }
                tip.set_text(Some(&full));
                true
            });
        }
        {
            // word effects are "fx:" links: they rain instead of opening
            let app = app.clone();
            bubble.connect_activate_link(move |_, uri| match uri.strip_prefix("fx:") {
                Some(e) => {
                    app.rain(&[e.to_string()]);
                    glib::Propagation::Stop
                }
                None => glib::Propagation::Proceed,
            });
        }
        let ts_label = gtk::Label::new(None);
        ts_label.add_css_class("ts");
        ts_label.set_valign(gtk::Align::End);
        ts_label.set_has_tooltip(true);
        {
            let st = state.clone();
            ts_label.connect_query_tooltip(move |_, _, _, _, tip| {
                let Ok(st) = st.try_borrow() else { return false }; // see the bubble's tooltip
                let Some(ts) = st.msg.as_ref().map(|m| m.ts) else { return false };
                let full = fmt_full_time(ts);
                if full.is_empty() {
                    return false;
                }
                tip.set_text(Some(&full));
                true
            });
        }
        let bubble_line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        bubble_line.set_halign(gtk::Align::Start);
        bubble_line.append(&bubble);
        bubble_line.append(&ts_label);
        col.append(&bubble_line);

        let reactions_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        reactions_box.set_halign(gtk::Align::Start);
        reactions_box.set_visible(false);
        col.append(&reactions_box);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.set_margin_start(16);
        row.set_margin_end(16);
        row.set_margin_bottom(2);
        row.set_halign(gtk::Align::Start);
        row.set_focusable(true); // ↑/↓ walk the messages; R replies, 1-6 react
        row.append(&avatar_slot);
        row.append(&col);

        let seen_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        seen_box.add_css_class("seen");
        seen_box.set_halign(gtk::Align::End);
        seen_box.set_visible(false);
        // keeps 16px room on the newest message so the first reader moves nothing
        let seen_spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        seen_spacer.set_size_request(16, 16);
        seen_spacer.set_valign(gtk::Align::Center);
        seen_spacer.set_visible(false);
        let seen_items = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        seen_items.set_visible(false);
        seen_box.append(&seen_spacer);
        seen_box.append(&seen_items);

        let msg_outer = gtk::Box::new(gtk::Orientation::Vertical, 0);
        msg_outer.set_visible(false);
        msg_outer.append(&row);
        msg_outer.append(&seen_box);

        // Hover over the row enables text selection on the bubble and positions
        // the single shared floating action bar on `log_area`.
        let hover = gtk::EventControllerMotion::new();
        {
            let (ah, st, rw, bw) = (app.clone(), state.clone(), row.downgrade(), bubble.downgrade());
            hover.connect_enter(move |_, _, _| {
                if let Some(b) = bw.upgrade() {
                    if !b.is_selectable() {
                        b.set_selectable(true);
                    }
                }
                let target = {
                    let s = st.borrow();
                    s.msg.clone().map(|m| (m, s.anchor.clone(), s.mine))
                };
                if let Some((m, anchor, mine)) = target {
                    ah.show_hover_actions(m, anchor, rw.clone(), mine);
                }
            });
            let (ah, rw) = (app.clone(), row.downgrade());
            hover.connect_leave(move |_| {
                ah.maybe_hide_hover_actions(rw.clone());
            });
            msg_outer.add_controller(hover.clone());
        }
        // Keys on a focused message (the row itself, not text selected in it):
        // ↑/↓ move, R replies, 1-6 react, Escape goes back.
        {
            let keys = gtk::EventControllerKey::new();
            let (ak, st, r) = (app.clone(), state.clone(), row.downgrade());
            keys.connect_key_pressed(move |_, key, _, mods| {
                let on_row = r.upgrade().is_some_and(|r| r.has_focus());
                if !on_row || mods.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK) {
                    return glib::Propagation::Proceed;
                }
                let Some(mk) = st.borrow().msg.clone() else {
                    return glib::Propagation::Proceed;
                };
                let sent = mk.state == Pending::No; // nothing to reply or react to before it's sent
                match key {
                    gdk::Key::Up | gdk::Key::Down => ak.focus_message(&mk.id, if key == gdk::Key::Up { -1 } else { 1 }),
                    gdk::Key::Escape => {
                        ak.compose.text.grab_focus();
                    }
                    gdk::Key::r | gdk::Key::R if sent => ak.set_reply(Some((*mk).clone())),
                    k => match k.to_unicode().and_then(|c| c.to_digit(10)).filter(|d| sent && (1..=6).contains(d)) {
                        Some(d) => ak.react(&mk, QUICK[d as usize - 1]),
                        None => return glib::Propagation::Proceed,
                    },
                }
                glib::Propagation::Stop
            });
            row.add_controller(keys);
        }
        // Remember the focused message (refocused after a rebuild) and show the shared bar.
        {
            let focus = gtk::EventControllerFocus::new();
            let (af, st, rw, bw) = (app.clone(), state.clone(), row.downgrade(), bubble.downgrade());
            focus.connect_enter(move |_| {
                if let Some(b) = bw.upgrade() {
                    if !b.is_selectable() {
                        b.set_selectable(true);
                    }
                }
                let target = {
                    let s = st.borrow();
                    s.msg.clone().map(|m| (m, s.anchor.clone(), s.mine))
                };
                if let Some((m, anchor, mine)) = target {
                    *af.view.focused.borrow_mut() = m.id.clone();
                    af.show_hover_actions(m, anchor, rw.clone(), mine);
                }
            });
            let (af, rw, h) = (app.clone(), row.downgrade(), hover.clone());
            focus.connect_leave(move |_| {
                if !h.contains_pointer() {
                    af.maybe_hide_hover_actions(rw.clone());
                }
            });
            row.add_controller(focus);
        }

        root.append(&msg_outer);

        Self {
            root,
            simple_label,
            aux_box,
            msg_outer,
            row,
            hover,
            avatar_slot,
            avatar_overlay,
            avatar_fallback,
            avatar_pic,
            col,
            sender_label,
            reply_widgets: RefCell::new(None),
            media_box,
            bubble_line,
            bubble,
            ts_label,
            reactions_box,
            reaction_chips: RefCell::new(Vec::new()),
            failed_box: RefCell::new(None),
            seen_box,
            seen_spacer,
            seen_items,
            seen_avatars: RefCell::new(Vec::new()),
            seen_more: RefCell::new(None),
            state,
        }
    }

    fn ensure_reply_widgets(&self, app: &Rc<App>, align: gtk::Align) {
        let mut slot = self.reply_widgets.borrow_mut();
        if slot.is_some() {
            return;
        }
        let arrow = gtk::Label::new(Some("↩ "));
        arrow.set_single_line_mode(true);
        let who = gtk::Label::new(None);
        who.set_single_line_mode(true);
        who.set_ellipsize(gtk::pango::EllipsizeMode::End);
        who.set_max_width_chars(20);
        who.set_attributes(Some(&bold_attrs()));
        let what = gtk::Label::new(None);
        what.set_single_line_mode(true);
        what.set_ellipsize(gtk::pango::EllipsizeMode::End);
        what.set_max_width_chars(40);
        let box_ = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        box_.append(&arrow);
        box_.append(&who);
        box_.append(&what);
        box_.add_css_class("reply");
        box_.set_halign(align);
        box_.set_tooltip_text(Some("Show the original"));
        box_.set_cursor_from_name(Some("pointer"));
        box_.set_visible(false);
        {
            let click = gtk::GestureClick::new();
            let (app, st) = (app.clone(), self.state.clone());
            click.connect_released(move |_, _, _, _| {
                let id = st.borrow().reply_id.clone();
                if !id.is_empty() {
                    app.jump_to(&id);
                }
            });
            box_.add_controller(click);
        }
        self.col.insert_child_after(&box_, Some(&self.sender_label));
        *slot = Some(ReplyWidgets { box_, who, what });
    }

    fn ensure_failed_box(&self, app: &Rc<App>) {
        let mut slot = self.failed_box.borrow_mut();
        if slot.is_some() {
            return;
        }
        let failed_box = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        failed_box.set_halign(gtk::Align::End);
        failed_box.set_visible(false);
        let retry_btn = gtk::Button::with_label("Not sent · Retry");
        retry_btn.add_css_class("failed");
        {
            let (a, st) = (app.clone(), self.state.clone());
            retry_btn.connect_clicked(move |_| {
                let otid = st.borrow().msg.as_ref().map(|m| m.otid.clone()).unwrap_or_default();
                if !otid.is_empty() {
                    a.retry(&otid);
                }
            });
        }
        failed_box.append(&retry_btn);
        let discard_btn = gtk::Button::with_label("✕");
        discard_btn.add_css_class("failed");
        discard_btn.set_tooltip_text(Some("Discard"));
        {
            let (a, st) = (app.clone(), self.state.clone());
            discard_btn.connect_clicked(move |_| {
                let otid = st.borrow().msg.as_ref().map(|m| m.otid.clone()).unwrap_or_default();
                if !otid.is_empty() {
                    a.discard(&otid);
                }
            });
        }
        failed_box.append(&discard_btn);
        self.col.append(&failed_box);
        *slot = Some(failed_box);
    }

    // Updates recycled reaction chip buttons in place without destroying/recreating them.
    fn bind_reactions(&self, app: &Rc<App>, m: &Rc<Message>, me: &str) {
        if m.reactions.is_empty() {
            if self.reactions_box.get_visible() {
                for chip in self.reaction_chips.borrow_mut().iter_mut() {
                    set_vis(&chip.button, false);
                    chip.state.borrow_mut().who.clear();
                }
                set_vis(&self.reactions_box, false);
            }
            return;
        }
        let mut counts: Vec<(&str, usize)> = vec![];
        for r in &m.reactions {
            match counts.iter_mut().find(|(e, _)| *e == r.emoji) {
                Some((_, n)) => *n += 1,
                None => counts.push((r.emoji.as_str(), 1)),
            }
        }
        let my = my_reaction(&m.reactions, me);
        let mut chips = self.reaction_chips.borrow_mut();
        while chips.len() < counts.len() {
            let chip_state = Rc::new(RefCell::new(ReactionChipState { emoji: String::new(), who: Vec::new() }));
            let b = gtk::Button::new();
            b.add_css_class("reacts");
            b.set_focusable(false);
            b.set_has_tooltip(true);
            {
                let (a, cs) = (app.clone(), chip_state.clone());
                b.connect_query_tooltip(move |_, _, _, _, tip| {
                    let Ok(cs) = cs.try_borrow() else { return false }; // see the bubble's tooltip
                    let who = cs.who.clone();
                    tip.set_text(Some(&a.who_reacted(&who)));
                    true
                });
            }
            {
                let (a, row_st, cs) = (app.clone(), self.state.clone(), chip_state.clone());
                b.connect_clicked(move |_| {
                    let msg = row_st.borrow().msg.clone();
                    let emoji = cs.borrow().emoji.clone();
                    if let Some(m) = msg {
                        a.react(&m, &emoji);
                    }
                });
            }
            self.reactions_box.append(&b);
            chips.push(ReactionChip { button: b, state: chip_state, mine: false });
        }
        for (idx, (e, n)) in counts.iter().enumerate() {
            let chip = &mut chips[idx];
            if *n > 1 {
                let label = format!("{e} {n}");
                if chip.button.label().as_deref() != Some(label.as_str()) {
                    chip.button.set_label(&label);
                }
            } else if chip.button.label().as_deref() != Some(*e) {
                chip.button.set_label(e);
            }
            let yours = my == Some(*e);
            if yours != chip.mine {
                if yours {
                    chip.button.add_css_class("me");
                } else {
                    chip.button.remove_css_class("me");
                }
                chip.mine = yours;
            }
            {
                let mut cs = chip.state.borrow_mut();
                cs.emoji.clear();
                cs.emoji.push_str(e);
                cs.who.clear();
                cs.who.extend(m.reactions.iter().filter(|r| r.emoji == *e).map(|r| r.actor.clone()));
            }
            set_vis(&chip.button, true);
        }
        for chip in &mut chips[counts.len()..] {
            set_vis(&chip.button, false);
            chip.state.borrow_mut().who.clear();
        }
        set_vis(&self.reactions_box, true);
    }

    // Updates up to 8 recycled 16px seen-by avatars in place without widget churn.
    fn bind_seen(&self, app: &App, seen: &[Reader], newest: bool) {
        if seen.is_empty() && !newest {
            set_vis(&self.seen_spacer, false);
            set_vis(&self.seen_items, false);
            if let Some(more) = self.seen_more.borrow().as_ref() {
                set_vis(more, false);
            }
            set_vis(&self.seen_box, false);
            if self.state.borrow().seen_has_tooltip {
                self.seen_box.set_tooltip_text(None);
                self.state.borrow_mut().seen_has_tooltip = false;
            }
            return;
        }
        if seen.is_empty() {
            set_vis(&self.seen_spacer, true);
            set_vis(&self.seen_items, false);
            if let Some(more) = self.seen_more.borrow().as_ref() {
                set_vis(more, false);
            }
            set_vis(&self.seen_box, true);
            if self.state.borrow().seen_has_tooltip {
                self.seen_box.set_tooltip_text(None);
                self.state.borrow_mut().seen_has_tooltip = false;
            }
            return;
        }
        let names: Vec<&str> = seen.iter().map(|r| if r.name.is_empty() { "someone" } else { r.name.as_str() }).collect();
        self.seen_box.set_tooltip_text(Some(&format!("Seen by {}", names.join(", "))));
        self.state.borrow_mut().seen_has_tooltip = true;

        let show_n = seen.len().min(8);
        let mut avatars = self.seen_avatars.borrow_mut();
        while avatars.len() < show_n {
            let slot = SeenAvatarSlot::new();
            self.seen_items.append(&slot.overlay);
            avatars.push(slot);
        }
        for (idx, r) in seen.iter().take(8).enumerate() {
            let slot = &mut avatars[idx];
            if slot.name.as_deref() != Some(r.name.as_str()) {
                slot.fallback.set_text(&initial(&r.name));
                slot.name = Some(r.name.clone());
            }
            if r.picture.is_empty() {
                if !slot.url.is_empty() || slot.pic.paintable().is_some() {
                    slot.pic.set_widget_name("");
                    slot.pic.set_paintable(None::<&gdk::Paintable>);
                    slot.url.clear();
                }
            } else if slot.url != r.picture || slot.pic.paintable().is_none() {
                if slot.url != r.picture {
                    slot.pic.set_paintable(None::<&gdk::Paintable>);
                    slot.url.clone_from(&r.picture);
                }
                app.image(&slot.pic, Source::Picture(r.picture.clone()), 16, 16);
            }
            set_vis(&slot.overlay, true);
        }
        for slot in &mut avatars[show_n..] {
            set_vis(&slot.overlay, false);
        }
        drop(avatars);

        if seen.len() > 8 {
            let mut more_slot = self.seen_more.borrow_mut();
            let more = more_slot.get_or_insert_with(|| {
                let l = gtk::Label::new(None);
                l.add_css_class("ts");
                l.set_visible(false);
                self.seen_box.append(&l);
                l
            });
            let text = format!("+{}", seen.len() - 8);
            if more.text().as_str() != text {
                more.set_text(&text);
            }
            set_vis(more, true);
        } else if let Some(more) = self.seen_more.borrow().as_ref() {
            set_vis(more, false);
        }
        set_vis(&self.seen_spacer, false);
        set_vis(&self.seen_items, true);
        set_vis(&self.seen_box, true);
    }

    fn unregister_row(&self, app: &App) {
        let old_id = {
            let mut st = self.state.borrow_mut();
            st.reply_id.clear();
            st.anchor.set(None);
            st.msg.take().map(|m| m.id.clone())
        };
        if let Some(id) = old_id {
            let mut map = app.view.row_widgets.borrow_mut();
            if map.get(&id).and_then(|w| w.upgrade()).is_some_and(|r| r == self.row) {
                map.remove(&id);
            }
        }
    }

    fn clear_msg_dynamic(&self, app: &App) {
        if app.view.hover_target.borrow().as_ref().and_then(|t| t.row.upgrade()).is_some_and(|r| r == self.row) {
            app.hide_hover_actions();
        }
        if self.bubble.is_selectable() {
            if self.bubble.selection_bounds().is_some() {
                self.bubble.select_region(0, 0);
            }
            self.bubble.set_selectable(false);
        }
        if self.media_box.get_visible() {
            clear_box(&self.media_box);
            set_vis(&self.media_box, false);
        }
        if self.reactions_box.get_visible() {
            for chip in self.reaction_chips.borrow_mut().iter_mut() {
                set_vis(&chip.button, false);
                chip.state.borrow_mut().who.clear();
            }
            set_vis(&self.reactions_box, false);
        }
        if self.seen_box.get_visible() {
            for slot in self.seen_avatars.borrow_mut().iter_mut() {
                set_vis(&slot.overlay, false);
                if !slot.url.is_empty() || slot.pic.paintable().is_some() {
                    slot.pic.set_widget_name("");
                    slot.pic.set_paintable(None::<&gdk::Paintable>);
                    slot.url.clear();
                }
            }
            if let Some(more) = self.seen_more.borrow().as_ref() {
                set_vis(more, false);
            }
            set_vis(&self.seen_items, false);
            set_vis(&self.seen_spacer, false);
            set_vis(&self.seen_box, false);
            if self.state.borrow().seen_has_tooltip {
                self.seen_box.set_tooltip_text(None);
                self.state.borrow_mut().seen_has_tooltip = false;
            }
        }
    }

    pub(super) fn bind(&self, app: &Rc<App>, kind: &RowKind, days: Option<&mut DayContext>) {
        let t_bind = if crate::perf::enabled() { glib::monotonic_time() } else { 0 };
        match kind {
            RowKind::Top(t) => self.bind_simple(app, t, "top"),
            RowKind::Day(d) => self.bind_simple(app, d, "day"),
            RowKind::Failed(t) => self.bind_failed(app, t),
            RowKind::Divider => self.bind_divider(app),
            RowKind::Msg { m, first, last, group, seen, flash, newest } => {
                self.bind_msg(app, m, *first, *last, *group, seen, *flash, *newest, days);
            }
            RowKind::Hidden => self.bind_hidden(app),
        }
        if t_bind != 0 {
            crate::perf::add_bind(glib::monotonic_time() - t_bind);
        }
    }

    fn bind_hidden(&self, app: &App) {
        self.unregister_row(app);
        self.clear_msg_dynamic(app);
        set_vis(&self.msg_outer, false);
        set_vis(&self.simple_label, false);
        if self.aux_box.get_visible() {
            clear_box(&self.aux_box);
            set_vis(&self.aux_box, false);
        }
        set_vis(&self.root, false);
    }

    fn bind_simple(&self, app: &App, text: &str, class: &'static str) {
        self.unregister_row(app);
        self.clear_msg_dynamic(app);
        set_vis(&self.root, true);
        set_vis(&self.msg_outer, false);
        if self.aux_box.get_visible() {
            clear_box(&self.aux_box);
            set_vis(&self.aux_box, false);
        }
        {
            let mut st = self.state.borrow_mut();
            if st.simple_class != Some(class) {
                if let Some(old) = st.simple_class {
                    self.simple_label.remove_css_class(old);
                }
                self.simple_label.add_css_class(class);
                st.simple_class = Some(class);
            }
        }
        if self.simple_label.text().as_str() != text {
            self.simple_label.set_text(text);
        }
        set_vis(&self.simple_label, true);
    }

    fn bind_failed(&self, app: &Rc<App>, text: &str) {
        self.unregister_row(app);
        self.clear_msg_dynamic(app);
        set_vis(&self.root, true);
        set_vis(&self.msg_outer, false);
        set_vis(&self.simple_label, false);
        clear_box(&self.aux_box);
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        b.add_css_class("top");
        b.set_halign(gtk::Align::Center);
        b.append(&gtk::Label::new(Some(&format!("{text} ·"))));
        let retry = gtk::Button::with_label("Retry");
        retry.add_css_class("retry");
        let app = app.clone();
        retry.connect_clicked(move |_| app.retry_load());
        b.append(&retry);
        self.aux_box.append(&b);
        set_vis(&self.aux_box, true);
    }

    fn bind_divider(&self, app: &App) {
        self.unregister_row(app);
        self.clear_msg_dynamic(app);
        set_vis(&self.root, true);
        set_vis(&self.msg_outer, false);
        set_vis(&self.simple_label, false);
        clear_box(&self.aux_box);
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        b.add_css_class("newdiv");
        let left = gtk::Separator::new(gtk::Orientation::Horizontal);
        left.set_valign(gtk::Align::Center);
        left.set_hexpand(true);
        let label = gtk::Label::new(Some("New messages"));
        label.add_css_class("newdiv-text");
        label.set_valign(gtk::Align::Center);
        let right = gtk::Separator::new(gtk::Orientation::Horizontal);
        right.set_valign(gtk::Align::Center);
        right.set_hexpand(true);
        b.append(&left);
        b.append(&label);
        b.append(&right);
        self.aux_box.append(&b);
        set_vis(&self.aux_box, true);
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_msg(&self, app: &Rc<App>, m: &Rc<Message>, first: bool, last: bool, group: bool, seen: &[Reader], flash: bool, newest: bool, days: Option<&mut DayContext>) {
        let same_msg = self.state.borrow().msg.as_ref().is_some_and(|old| old.id == m.id);
        self.unregister_row(app);
        set_vis(&self.simple_label, false);
        if self.aux_box.get_visible() {
            clear_box(&self.aux_box);
            set_vis(&self.aux_box, false);
        }
        if self.bubble.is_selectable() {
            if self.bubble.selection_bounds().is_some() {
                self.bubble.select_region(0, 0);
            }
            if !self.hover.contains_pointer() && !self.row.has_focus() {
                self.bubble.set_selectable(false);
            }
        }
        set_vis(&self.root, true);
        set_vis(&self.msg_outer, true);

        let me_ref = app.me.borrow();
        let me = me_ref.as_str();
        let mine = m.sender == me || m.state != Pending::No;
        let align = if mine { gtk::Align::End } else { gtk::Align::Start };

        app.view.row_widgets.borrow_mut().insert(m.id.clone(), self.row.downgrade());

        {
            let mut st = self.state.borrow_mut();
            if mine != st.mine {
                if mine {
                    self.row.add_css_class("mine");
                    self.bubble_line.reorder_child_after(&self.bubble, Some(&self.ts_label));
                } else {
                    self.row.remove_css_class("mine");
                    self.bubble_line.reorder_child_after(&self.ts_label, Some(&self.bubble));
                }
                self.row.set_halign(align);
                self.col.set_halign(align);
                if let Some(rw) = self.reply_widgets.borrow().as_ref() {
                    rw.box_.set_halign(align);
                }
                self.media_box.set_halign(align);
                self.bubble_line.set_halign(align);
                self.reactions_box.set_halign(align);
                st.mine = mine;
            }
            let margin = if last { 6 } else { 2 };
            if margin != st.last_margin {
                self.row.set_margin_bottom(margin);
                st.last_margin = margin;
            }
            if flash != st.flash {
                if flash {
                    self.col.add_css_class("flash");
                } else {
                    self.col.remove_css_class("flash");
                }
                st.flash = flash;
            }

            if mine {
                set_vis(&self.avatar_slot, false);
            } else {
                set_vis(&self.avatar_slot, true);
                if last {
                    set_vis(&self.avatar_overlay, true);
                    if st.avatar_name.as_deref() != Some(m.sender_name.as_str()) {
                        self.avatar_fallback.set_text(&initial(&m.sender_name));
                        self.avatar_overlay.set_tooltip_text(Some(&m.sender_name));
                        st.avatar_name = Some(m.sender_name.clone());
                    }
                    if m.sender_pic.is_empty() {
                        if !st.avatar_url.is_empty() || self.avatar_pic.paintable().is_some() {
                            self.avatar_pic.set_widget_name("");
                            self.avatar_pic.set_paintable(None::<&gdk::Paintable>);
                            st.avatar_url.clear();
                        }
                    } else if st.avatar_url != m.sender_pic || self.avatar_pic.paintable().is_none() {
                        if st.avatar_url != m.sender_pic {
                            self.avatar_pic.set_paintable(None::<&gdk::Paintable>);
                            st.avatar_url.clone_from(&m.sender_pic);
                        }
                        app.image(&self.avatar_pic, Source::Picture(m.sender_pic.clone()), 28, 28);
                    }
                } else {
                    set_vis(&self.avatar_overlay, false);
                }
            }

            if let Some(r) = &m.reply {
                st.reply_id.clone_from(&r.id);
            } else {
                st.reply_id.clear();
            }
        }

        if let Some(r) = &m.reply {
            self.ensure_reply_widgets(app, align);
            if let Some(rw) = self.reply_widgets.borrow().as_ref() {
                let who = if r.sender == me { "you" } else if r.sender_name.is_empty() { "someone" } else { &r.sender_name };
                let what = if r.text.is_empty() { Cow::Borrowed("message") } else { truncate_chars(&r.text, 120) };
                if rw.who.text().as_str() != who {
                    rw.who.set_text(who);
                }
                let what_text = format!(": {what}");
                if rw.what.text().as_str() != what_text {
                    rw.what.set_text(&what_text);
                }
                set_vis(&rw.box_, true);
            }
        } else if let Some(rw) = self.reply_widgets.borrow().as_ref() {
            set_vis(&rw.box_, false);
        }

        if group && !mine && first {
            let name = if m.sender_name.is_empty() { &m.sender } else { &m.sender_name };
            if self.sender_label.text().as_str() != name {
                self.sender_label.set_text(name);
            }
            set_vis(&self.sender_label, true);
        } else {
            set_vis(&self.sender_label, false);
        }

        let short_time = if m.state == Pending::Sending {
            String::new()
        } else if let Some(days) = days {
            days.fmt_short_time(m.ts)
        } else {
            fmt_short_time(m.ts)
        };
        let ts_text = if m.state == Pending::Sending { "Sending…" } else { &short_time };

        if self.media_box.first_child().is_some() {
            clear_box(&self.media_box);
        }
        let mut anchor: gtk::Widget = self.col.clone().upcast();
        if m.media.is_empty() {
            set_vis(&self.media_box, false);
        } else {
            let last_idx = m.media.len() - 1;
            let attach_ts_to_last = m.text.is_empty() && m.state != Pending::Failed;
            for (i, a) in m.media.iter().enumerate() {
                let w = media_widget(app, m, i, a);
                if attach_ts_to_last && i == last_idx {
                    let line = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                    line.set_halign(align);
                    w.set_halign(gtk::Align::Fill);
                    let t = gtk::Label::new(Some(ts_text));
                    t.add_css_class("ts");
                    t.set_valign(gtk::Align::End);
                    let full_time = fmt_full_time(m.ts);
                    t.set_tooltip_text(Some(&full_time));
                    if mine {
                        line.append(&t);
                        line.append(&w);
                    } else {
                        line.append(&w);
                        line.append(&t);
                    }
                    self.media_box.append(&line);
                    anchor = line.upcast();
                } else {
                    w.set_halign(align);
                    self.media_box.append(&w);
                }
            }
            set_vis(&self.media_box, true);
        }

        if !m.text.is_empty() {
            // Only enable HEIGHT_FOR_WIDTH wrapping on messages that could
            // actually wrap at the current pane width (byte len is a safe
            // conservative upper bound that eagerly wraps multibyte/emoji text).
            let avail = app.view.content_stack.width();
            let thresh = if avail > 220 {
                ((avail - 180) / 12).clamp(0, 44) as usize
            } else if avail == 0 {
                32
            } else {
                0
            };
            if has_markup_spans(&m.text, &m.mentions, &m.effects) {
                let wrap = m.text.len() > thresh || m.text.contains('\n');
                let mut st = self.state.borrow_mut();
                if wrap != st.bubble_wrap {
                    self.bubble.set_wrap(wrap);
                    st.bubble_wrap = wrap;
                }
                self.bubble.set_markup(&text_markup(&m.text, &m.mentions, &m.effects, me));
                st.bubble_has_markup = true;
            } else {
                let plain = plain_text_with_emoticons(&m.text);
                let wrap = plain.len() > thresh || plain.contains('\n');
                let mut st = self.state.borrow_mut();
                if wrap != st.bubble_wrap {
                    self.bubble.set_wrap(wrap);
                    st.bubble_wrap = wrap;
                }
                if st.bubble_has_markup || self.bubble.text().as_str() != plain.as_ref() {
                    self.bubble.set_text(&plain);
                    st.bubble_has_markup = false;
                }
            }
            let opacity = if m.state == Pending::Sending { 0.6 } else { 1.0 };
            if (self.bubble.opacity() - opacity).abs() > 0.01 {
                self.bubble.set_opacity(opacity);
            }
            set_vis(&self.bubble, true);
            if m.state != Pending::Failed {
                if self.ts_label.text().as_str() != ts_text {
                    self.ts_label.set_text(ts_text);
                }
                set_vis(&self.ts_label, true);
                anchor = self.bubble_line.clone().upcast();
            } else {
                set_vis(&self.ts_label, false);
            }
            set_vis(&self.bubble_line, true);
        } else if m.media.is_empty() && m.state != Pending::Failed {
            set_vis(&self.bubble, false);
            if self.ts_label.text().as_str() != ts_text {
                self.ts_label.set_text(ts_text);
            }
            set_vis(&self.ts_label, true);
            set_vis(&self.bubble_line, true);
        } else {
            set_vis(&self.bubble, false);
            set_vis(&self.ts_label, false);
            set_vis(&self.bubble_line, false);
        }

        self.bind_reactions(app, m, me);

        if m.state == Pending::Failed {
            self.ensure_failed_box(app);
            if let Some(fb) = self.failed_box.borrow().as_ref() {
                set_vis(fb, true);
            }
        } else if let Some(fb) = self.failed_box.borrow().as_ref() {
            set_vis(fb, false);
        }

        self.bind_seen(app, seen, newest);

        let anchor_weak = anchor.downgrade();
        {
            let mut st = self.state.borrow_mut();
            st.msg = Some(Rc::clone(m));
            st.anchor = anchor_weak.clone();
        }
        if self.row.has_focus() {
            *app.view.focused.borrow_mut() = m.id.clone();
            app.show_hover_actions(Rc::clone(m), anchor_weak, self.row.downgrade(), mine);
        } else if app.view.hover_target.borrow().as_ref().and_then(|t| t.row.upgrade()).is_some_and(|r| r == self.row) {
            if same_msg && (self.hover.contains_pointer() || app.view.actions_hover.contains_pointer()) {
                app.show_hover_actions(Rc::clone(m), anchor_weak, self.row.downgrade(), mine);
            } else {
                app.hide_hover_actions();
            }
        }
    }

    pub(super) fn unbind(&self, app: &App) {
        self.unregister_row(app);
        self.clear_msg_dynamic(app);
        if self.aux_box.get_visible() {
            clear_box(&self.aux_box);
            set_vis(&self.aux_box, false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{is_x_post, truncate_chars};
    use std::borrow::Cow;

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

    #[test]
    fn truncate_chars_preserves_short_and_slices_utf8_boundaries() {
        assert!(matches!(truncate_chars("hello", 10), Cow::Borrowed("hello")));
        assert!(matches!(truncate_chars("hello", 5), Cow::Borrowed("hello")));
        assert_eq!(truncate_chars("hello world", 5), "hello…");
        assert_eq!(truncate_chars("hello   world", 6), "hello…");
        // Multibyte UTF-8: 4 chars, 12+ bytes; should borrow when char count <= max_chars
        let jp = "こんにちは";
        assert!(matches!(truncate_chars(jp, 5), Cow::Borrowed("こんにちは")));
        assert_eq!(truncate_chars(jp, 3), "こんに…");
        let emoji = "👍❤️😆😮😢";
        assert_eq!(truncate_chars(emoji, 2), "👍❤…");
        // Very long link-card title
        let huge = "a".repeat(2000);
        let cut = truncate_chars(&huge, 180);
        assert_eq!(cut.chars().count(), 181);
        assert!(cut.ends_with('…'));
    }
}
