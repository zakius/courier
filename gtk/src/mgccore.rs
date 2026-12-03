// Talking to the Go core, which is linked into this binary (core/api.go has
// its C API): calls, events, media files, and the decoded-picture cache.
use crate::model::{Embed, Event, FxWord, Media, Member, Message, Thread};
use gtk::{gio, glib};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, CStr, CString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

const MEDIA_CACHE: usize = 64 << 20; // decoded message pictures kept, in bytes
const AVATAR_BYTES: usize = 128 * 128 * 4; // pictures up to this size are never dropped

extern "C" {
    fn mgc_start(data_dir: *const c_char, offline: c_int, on_event: extern "C" fn(*const c_char, usize)) -> *mut c_char;
    fn mgc_call(request: *const c_char) -> *mut c_char;
    fn mgc_free(answer: *mut c_char);
    fn mgc_stop();
}

// Results from worker threads and core events, handled on the GTK thread.
pub enum Net {
    Started(Result<String, String>), // the account (empty if not known yet), or why the core can't start
    Account(String),                 // logged in and connecting as this account
    LoginNeeded(serde_json::Value),  // the login to run, as the core describes it
    LoginFailed(String),
    Status(String),
    Event(Event),
    Threads(Vec<Thread>),
    // a chat list's load or save answered: the pins, or the chats history filling skips
    Keys { pins: bool, saved: bool, list: Result<Vec<String>, String> },
    Messages { gen: u64, older: bool, list: Vec<Message> },
    LoadFailed { gen: u64 },
    OlderFromMeta { gen: u64, answer: Option<(bool, bool)> }, // (more, async)
    Image { key: String, pixels: Option<Pixels> },
    SendFailed { otid: String, why: String },
    Members { key: String, list: Vec<Member> },
    Saved(Option<PathBuf>),
    Error(String),
    History(String),
    PinResult(Option<String>), // the error, if the PIN was refused
    Effects { key: String, list: Vec<FxWord> },
}

// A decoded picture, ready for a gdk::MemoryTexture.
pub struct Pixels {
    pub w: i32,
    pub h: i32,
    pub stride: usize,
    pub alpha: bool,
    pub bytes: glib::Bytes,
}

// Messenger's limits, which the core enforces too.
pub const MAX_ATTACHMENT: u64 = 25 << 20;
pub const MAX_ATTACHMENTS: usize = 10;

static EVENTS: OnceLock<async_channel::Sender<Net>> = OnceLock::new();

// Runs on whichever Go thread has an event; the bytes live only during the call.
extern "C" fn on_event(json: *const c_char, len: usize) {
    // SAFETY: the core passes `len` readable bytes, valid until this returns
    let bytes = unsafe { std::slice::from_raw_parts(json as *const u8, len) };
    if let (Some(tx), Ok(ev)) = (EVENTS.get(), serde_json::from_slice::<Event>(bytes)) {
        let _ = tx.send_blocking(Net::Event(ev));
    }
}

// The core's answer: {"ok": …} or {"error": "…"}. Frees it.
fn answer<T: DeserializeOwned>(raw: *mut c_char) -> Result<T, String> {
    // SAFETY: the core returns a NUL-terminated string that is ours to free, once
    let text = unsafe { CStr::from_ptr(raw) }.to_bytes().to_vec();
    unsafe { mgc_free(raw) };
    let mut v: serde_json::Value = serde_json::from_slice(&text).map_err(|e| e.to_string())?;
    if let Some(e) = v["error"].as_str() {
        return Err(e.to_string());
    }
    serde_json::from_value(v["ok"].take()).map_err(|e| e.to_string())
}

// Opens the data dir, off the GTK thread; the answer arrives as Net::Started.
// Events go to `tx` from then on.
pub fn start(data_dir: PathBuf, offline: bool, tx: async_channel::Sender<Net>) {
    let _ = EVENTS.set(tx.clone());
    std::thread::spawn(move || {
        let dir = CString::new(data_dir.into_os_string().into_encoded_bytes()).map_err(|e| e.to_string());
        let started = dir.and_then(|dir| {
            // SAFETY: a valid C string and a callback that lives as long as the program
            let a: serde_json::Value = answer(unsafe { mgc_start(dir.as_ptr(), offline as c_int, on_event) })?;
            Ok(a["me"].as_str().unwrap_or_default().to_string())
        });
        let _ = tx.send_blocking(Net::Started(started));
    });
}

// Disconnects, saves the session and closes the database: the app is quitting,
// and no call works after this.
pub fn stop() {
    // SAFETY: no arguments; the core ignores it if it never started
    unsafe { mgc_stop() };
}

// One call to the core. It blocks (some calls wait on Meta), so never on the GTK thread.
pub fn call<T: DeserializeOwned>(request: serde_json::Value) -> Result<T, String> {
    let req = CString::new(request.to_string()).map_err(|e| e.to_string())?;
    // SAFETY: a valid C string; the answer is freed by answer()
    answer(unsafe { mgc_call(req.as_ptr()) })
}

// A call off the GTK thread. A failure shows as "what: reason" above the
// message box when the user asked for it (`what`); else it's only logged:
// its effect (a chat left unread, say) shows by itself.
pub fn call_bg(tx: async_channel::Sender<Net>, request: serde_json::Value, what: Option<&'static str>) {
    let op = request["op"].clone();
    std::thread::spawn(move || {
        if let Err(e) = call::<serde_json::Value>(request) {
            match what {
                Some(what) => {
                    let _ = tx.send_blocking(Net::Error(format!("{what}: {e}")));
                }
                None => eprintln!("courier: {op} failed: {e}"),
            }
        }
    });
}

// Runs calls one at a time, in the order sent: a chat list's save carries the
// whole list, so an older save must not land after a newer one.
// Each answers with Net::Keys.
pub struct ListCall {
    pub request: serde_json::Value,
    pub pins: bool,
    pub saved: bool,
}

pub fn in_order(tx: async_channel::Sender<Net>) -> mpsc::Sender<ListCall> {
    let (calls, rx) = mpsc::channel::<ListCall>();
    std::thread::spawn(move || {
        for c in rx {
            let _ = tx.send_blocking(Net::Keys { pins: c.pins, saved: c.saved, list: call(c.request) });
        }
    });
    calls
}

// Logs in with the saved session, retrying while Meta can't be reached.
pub fn connect(tx: async_channel::Sender<Net>) {
    std::thread::spawn(move || {
        let mut wait = 5;
        loop {
            match call::<serde_json::Value>(serde_json::json!({"op": "connect"})) {
                Ok(r) => {
                    let _ = tx.send_blocking(account_or_login(r));
                    return;
                }
                Err(e) => {
                    let _ = tx.send_blocking(Net::Status(format!("{e}; retrying in {wait} s")));
                    std::thread::sleep(Duration::from_secs(wait));
                    wait = (wait * 2).min(300);
                }
            }
        }
    });
}

// The cookies of a finished web login, for the core to check and keep.
pub fn login(tx: async_channel::Sender<Net>, cookies: serde_json::Value) {
    std::thread::spawn(move || {
        let r = call::<serde_json::Value>(serde_json::json!({"op": "login", "cookies": cookies}));
        let _ = tx.send_blocking(r.map(account_or_login).unwrap_or_else(Net::LoginFailed));
    });
}

fn account_or_login(r: serde_json::Value) -> Net {
    match r["me"].as_str() {
        Some(me) if !me.is_empty() => Net::Account(me.to_string()),
        _ => Net::LoginNeeded(r["login"].clone()),
    }
}

// Runs `work` on a worker thread, then `then` with its result on the GTK thread.
pub fn in_background<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static, then: impl FnOnce(T) + 'static) {
    let (tx, rx) = async_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send_blocking(work());
    });
    glib::spawn_future_local(async move {
        if let Ok(v) = rx.recv().await {
            then(v);
        }
    });
}

// Where a picture or attachment comes from. Only the core's files and the
// user's own attachments are read from disk.
#[derive(Clone, Debug)]
pub enum Source {
    Media { msg: String, i: usize }, // attachment i of a message
    Picture(String),                 // a profile or chat picture, by its URL
    Web { url: String, video: bool }, // a picture or video a link's preview shows
    File(PathBuf),                   // a file about to be sent
}

impl Source {
    pub fn key(&self) -> String {
        match self {
            Source::Media { msg, i } => format!("media {i} {msg}"),
            Source::Picture(url) => url.clone(),
            Source::Web { url, .. } => format!("web {url}"),
            Source::File(p) => format!("file {}", p.display()),
        }
    }
}

// The local file of a source: the core downloads (and decrypts) media into
// its cache first. Blocks.
pub fn media_path(src: &Source) -> Result<PathBuf, String> {
    let r: serde_json::Value = match src {
        Source::Media { msg, i } => call(serde_json::json!({"op": "media", "msg": msg, "i": i}))?,
        Source::Picture(url) => call(serde_json::json!({"op": "picture", "url": url}))?,
        Source::Web { url, video } => call(serde_json::json!({"op": "web", "url": url, "video": video}))?,
        Source::File(p) => return Ok(p.clone()),
    };
    Ok(PathBuf::from(r["path"].as_str().unwrap_or_default()))
}

// The inline preview of a link, fetched by the core on first use. Blocks.
pub fn embed(url: &str) -> Result<Embed, String> {
    call(serde_json::json!({"op": "embed", "url": url}))
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into())
}

// What a file to send shows as in its pending bubble: the kind, from the
// type its name suggests.
pub fn local_media(path: &Path) -> Media {
    let (ctype, _) = gio::content_type_guess(Some(path), None);
    let mime = gio::content_type_get_mime_type(&ctype).map(|m| m.to_string()).unwrap_or_default();
    Media { kind: kind_of(&mime).into(), mime, name: file_name(path), ..Default::default() }
}

// The pictures Messenger shows inline, as the core decides it.
fn kind_of(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" | "image/png" | "image/gif" | "image/webp" => "image",
        m if m.starts_with("video/") => "video",
        m if m.starts_with("audio/") => "audio",
        _ => "file",
    }
}

// A picture to show: (cache key, source, width, height in device pixels).
pub type ImageJob = (String, Source, i32, i32);

// Fetches and decodes pictures at the size they're shown, off the GTK thread.
// Finding the file can wait on Meta (an encrypted picture waits for the
// connection), so each job does that on its own thread; decoding, which
// takes the memory, runs on a few shared ones.
pub fn image_workers(tx: async_channel::Sender<Net>) -> mpsc::Sender<ImageJob> {
    let (decode_jobs, rx) = mpsc::channel::<(String, PathBuf, i32, i32, bool)>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..4 {
        let (rx, tx) = (rx.clone(), tx.clone());
        std::thread::spawn(move || loop {
            let Ok((key, path, w, h, web)) = rx.lock().unwrap().recv() else { return };
            let pixels = decode(&path, w, h, web);
            if tx.send_blocking(Net::Image { key, pixels }).is_err() {
                return;
            }
        });
    }
    let (jobs, rx) = mpsc::channel::<ImageJob>();
    std::thread::spawn(move || {
        for (key, src, w, h) in rx {
            let (decode_jobs, tx) = (decode_jobs.clone(), tx.clone());
            let web = matches!(src, Source::Web { .. });
            std::thread::spawn(move || match media_path(&src) {
                Ok(path) => {
                    let _ = decode_jobs.send((key, path, w, h, web));
                }
                Err(_) => {
                    let _ = tx.send_blocking(Net::Image { key, pixels: None });
                }
            });
        }
    });
    jobs
}

fn decode(path: &Path, w: i32, h: i32, web: bool) -> Option<Pixels> {
    let mut buf = Vec::new();
    std::fs::File::open(path).ok()?.take(32 << 20).read_to_end(&mut buf).ok()?;
    // decoded here rather than by GTK, whose glycin loaders run as
    // extra sandbox processes (~45 MB) that stay alive
    let mut reader = image::ImageReader::new(std::io::Cursor::new(&buf)).with_guessed_format().ok()?;
    // link previews' pictures come from any site, where a small file can
    // claim a huge size; a preview never needs one this big
    if web {
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(256 << 20);
        reader.limits(limits);
    }
    Some(pixels(reader.decode().ok()?.thumbnail(w as u32, h as u32)))
}

// A picture at its own size, for the clipboard.
pub fn full_picture(path: &Path) -> Option<Pixels> {
    let img = image::ImageReader::open(path).ok()?.with_guessed_format().ok()?.decode().ok()?;
    Some(pixels(img))
}

fn pixels(img: image::DynamicImage) -> Pixels {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    // photos have no transparency: three bytes a pixel instead of four
    if img.color().has_alpha() {
        Pixels { w: iw, h: ih, stride: iw as usize * 4, alpha: true, bytes: glib::Bytes::from_owned(img.into_rgba8().into_raw()) }
    } else {
        Pixels { w: iw, h: ih, stride: iw as usize * 3, alpha: false, bytes: glib::Bytes::from_owned(img.into_rgb8().into_raw()) }
    }
}

// The name to save a file under: the sender's name only, never a path they
// chose, plus the extension a picture's contents call for when it has none.
pub fn save_name(from: &Path, name: &str) -> String {
    let mut name = Path::new(name).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
    if Path::new(&name).extension().is_none() {
        let format = image::ImageReader::open(from).ok().and_then(|r| r.with_guessed_format().ok()).and_then(|r| r.format());
        if let Some(ext) = format.and_then(|f| f.extensions_str().first().copied()) {
            name = format!("{name}.{ext}");
        }
    }
    name
}

// A file attachment, saved under its own name in Downloads (never overwriting).
pub fn save_file(tx: async_channel::Sender<Net>, src: Source, name: String) {
    std::thread::spawn(move || {
        let dir = glib::user_special_dir(glib::UserDirectory::Downloads).unwrap_or_else(glib::home_dir);
        let _ = std::fs::create_dir_all(&dir);
        let saved = media_path(&src).ok().and_then(|from| {
            let name = save_name(&from, &name);
            let mut from = std::fs::File::open(from).ok()?;
            // create_new: two saves of the same name can't overwrite each other
            let (path, mut f) = (0..1000).find_map(|i| {
                let path = if i == 0 { dir.join(&name) } else { dir.join(format!("{i} {name}")) };
                std::fs::OpenOptions::new().write(true).create_new(true).open(&path).ok().map(|f| (path, f))
            })?;
            match std::io::copy(&mut from, &mut f) {
                Ok(_) => Some(path),
                Err(_) => {
                    let _ = std::fs::remove_file(&path); // no half-written files
                    None
                }
            }
        });
        let _ = tx.send_blocking(Net::Saved(saved));
    });
}

// Decoded pictures by "{w}x{h} {source}". Avatars stay; message pictures are
// dropped least recently shown first once they pass MEDIA_CACHE. A row on
// screen keeps its own picture alive, so only off-screen ones are freed.
pub struct ImageCache<T> {
    map: HashMap<String, (T, usize, u64)>, // picture, its bytes, when last shown
    clock: u64,
    media_bytes: usize,
}

impl<T: Clone> ImageCache<T> {
    pub fn new() -> Self {
        ImageCache { map: HashMap::new(), clock: 0, media_bytes: 0 }
    }
    pub fn get(&mut self, key: &str) -> Option<T> {
        self.clock += 1;
        let entry = self.map.get_mut(key)?;
        entry.2 = self.clock;
        Some(entry.0.clone())
    }
    pub fn insert(&mut self, key: String, picture: T, bytes: usize) {
        self.clock += 1;
        if let Some(old) = self.map.insert(key, (picture, bytes, self.clock)) {
            self.forget(old.1);
        }
        if bytes > AVATAR_BYTES {
            self.media_bytes += bytes;
        }
        while self.media_bytes > MEDIA_CACHE {
            // the one just added stays, however large
            let oldest = self.map.iter().filter(|(_, e)| e.1 > AVATAR_BYTES && e.2 < self.clock).min_by_key(|(_, e)| e.2).map(|(k, _)| k.clone());
            let Some(old) = oldest.and_then(|k| self.map.remove(&k)) else { break };
            self.forget(old.1);
        }
    }
    fn forget(&mut self, bytes: usize) {
        if bytes > AVATAR_BYTES {
            self.media_bytes -= bytes;
        }
    }
    // Drops the message pictures, except those `in_use` says are still shown:
    // a row rebuilt later (a reaction, a restored window) finds them here
    // instead of decoding them again while it's on screen.
    pub fn drop_media(&mut self, in_use: impl Fn(&T) -> bool) {
        self.map.retain(|_, e| e.1 <= AVATAR_BYTES || in_use(&e.0));
        self.media_bytes = self.map.values().filter(|e| e.1 > AVATAR_BYTES).map(|e| e.1).sum();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attachment_kinds() {
        assert_eq!(kind_of("image/png"), "image");
        assert_eq!(kind_of("image/svg+xml"), "file"); // not shown inline
        assert_eq!(kind_of("video/mp4"), "video");
        assert_eq!(kind_of("application/pdf"), "file");
        let m = local_media(Path::new("/tmp/zdjęcie 1.png"));
        assert_eq!((m.kind.as_str(), m.mime.as_str(), m.name.as_str()), ("image", "image/png", "zdjęcie 1.png"));
        let m = local_media(Path::new("/tmp/report.pdf"));
        assert_eq!((m.kind.as_str(), m.name.as_str()), ("file", "report.pdf"));
    }

    #[test]
    fn image_cache_drops_the_least_recently_shown_media() {
        let big = MEDIA_CACHE / 2 - 1;
        let mut c = ImageCache::new();
        c.insert("avatar".into(), 'a', AVATAR_BYTES);
        c.insert("one".into(), '1', big);
        c.insert("two".into(), '2', big);
        assert_eq!(c.get("one"), Some('1')); // shown again: "two" is now the oldest
        c.insert("three".into(), '3', big);
        assert_eq!((c.get("one"), c.get("two"), c.get("three")), (Some('1'), None, Some('3')));
        // one picture over the whole budget pushes the others out, and stays itself
        c.insert("huge".into(), 'h', MEDIA_CACHE + 1);
        assert_eq!((c.get("one"), c.get("three"), c.get("huge")), (None, None, Some('h')));
        assert_eq!(c.media_bytes, MEDIA_CACHE + 1);
        // replacing an entry doesn't count it twice; avatars never leave
        c.insert("huge".into(), 'H', big);
        assert_eq!(c.media_bytes, big);
        assert_eq!(c.get("avatar"), Some('a'));
        c.drop_media(|_| false);
        assert_eq!((c.get("huge"), c.get("avatar"), c.media_bytes), (None, Some('a'), 0));
    }

    #[test]
    fn dropping_media_keeps_what_is_shown() {
        let big = AVATAR_BYTES + 1;
        let mut c = ImageCache::new();
        c.insert("shown".into(), 's', big);
        c.insert("gone".into(), 'g', big);
        c.drop_media(|p| *p == 's');
        assert_eq!((c.get("shown"), c.get("gone"), c.media_bytes), (Some('s'), None, big));
    }
}
