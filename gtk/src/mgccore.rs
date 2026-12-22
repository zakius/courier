// Talking to the Go core, which is linked into this binary (core/api.go has
// its C API): calls, events, media files, and the decoded-picture cache.
use crate::model::{Effect, Embed, Event, FxWord, Media, Member, Mention, Message, Pending, Reaction, Reader, Reply, Thread};
use gtk::{gio, glib};
use serde::de::DeserializeOwned;
use std::collections::HashMap;
use std::ffi::{c_char, c_int, c_longlong, CStr, CString};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::Duration;

const MEDIA_CACHE: usize = 64 << 20; // decoded message pictures kept, in bytes
const AVATAR_BYTES: usize = 128 * 128 * 4; // pictures up to this size are never dropped

extern "C" {
    fn mgc_start(data_dir: *const c_char, offline: c_int, on_event: extern "C" fn(*const c_char, usize)) -> *mut c_char;
    fn mgc_call(request: *const c_char) -> *mut c_char;
    fn mgc_messages_bin(thread_key: c_longlong, before: c_longlong, before_id: *const c_char, limit: c_int, out_len: *mut usize) -> *mut c_char;
    fn mgc_threads_bin(out_len: *mut usize) -> *mut c_char;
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
    Sent { otid: String },
    SendFailed { otid: String, why: String },
    Members { key: String, list: Vec<Member> },
    Saved(Option<PathBuf>),
    Error(String),
    History(String),
    PinResult(Option<String>), // the error, if the PIN was refused
    ReactResult { msg_id: String, seq: u64, error: Option<String> },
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
static MEDIA_DIR: OnceLock<PathBuf> = OnceLock::new();

// Runs on whichever Go thread has an event; the bytes live only during the call.
extern "C" fn on_event(json: *const c_char, len: usize) {
    // SAFETY: the core passes `len` readable bytes, valid until this returns
    let bytes = unsafe { std::slice::from_raw_parts(json as *const u8, len) };
    if let (Some(tx), Ok(ev)) = (EVENTS.get(), serde_json::from_slice::<Event>(bytes)) {
        let _ = tx.send_blocking(Net::Event(ev));
    }
}

#[derive(serde::Deserialize)]
struct Envelope<T> {
    ok: Option<T>,
    error: Option<String>,
}

fn decode_answer<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    let env: Envelope<T> = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if let Some(e) = env.error {
        return Err(e);
    }
    env.ok.ok_or_else(|| "missing ok in core answer".to_string())
}

// The core's answer: {"ok": …} or {"error": "…"}. Frees it.
fn answer<T: DeserializeOwned>(raw: *mut c_char) -> Result<T, String> {
    if raw.is_null() {
        return Err("null response from core".to_string());
    }
    // SAFETY: the core returns a NUL-terminated string that is ours to free, once
    let res = decode_answer(unsafe { CStr::from_ptr(raw) }.to_bytes());
    unsafe { mgc_free(raw) };
    res
}

// Direct synchronous local message read over binary FFI. Fast enough (<0.5ms)
// to run directly on the GTK thread when opening a chat.
pub fn messages_sync(thread_key: &str, before: i64, before_id: &str, limit: i32) -> Result<Vec<Message>, String> {
    let key = thread_key.parse::<i64>().map_err(|e| format!("bad thread key: {e}"))?;
    let bid_c = if before_id.is_empty() {
        None
    } else {
        Some(CString::new(before_id).map_err(|e| e.to_string())?)
    };
    let bid_ptr = bid_c.as_ref().map_or(std::ptr::null(), |s| s.as_ptr());
    let mut out_len: usize = 0;
    // SAFETY: bid_ptr is either NULL or a valid C string; core allocates a buffer of out_len bytes freed by mgc_free.
    let raw = unsafe { mgc_messages_bin(key as c_longlong, before as c_longlong, bid_ptr, limit as c_int, &mut out_len) };
    if raw.is_null() {
        return Err("null response from core".to_string());
    }
    let res = decode_messages_bin(unsafe { std::slice::from_raw_parts(raw as *const u8, out_len) });
    unsafe { mgc_free(raw) };
    res
}

// Direct synchronous local thread list read over binary FFI. Fast enough (<1ms)
// to run directly on the GTK thread at startup so the sidebar populates immediately.
pub fn threads_sync() -> Result<Vec<Thread>, String> {
    let mut out_len: usize = 0;
    // SAFETY: core allocates a buffer of out_len bytes freed by mgc_free.
    let raw = unsafe { mgc_threads_bin(&mut out_len) };
    if raw.is_null() {
        return Err("null response from core".to_string());
    }
    let res = decode_threads_bin(unsafe { std::slice::from_raw_parts(raw as *const u8, out_len) });
    unsafe { mgc_free(raw) };
    res
}

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn u8(&mut self) -> Result<u8, String> {
        let b = *self.buf.get(self.pos).ok_or_else(|| "unexpected EOF".to_string())?;
        self.pos += 1;
        Ok(b)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let end = self.pos.checked_add(4).ok_or_else(|| "unexpected EOF".to_string())?;
        let bytes: [u8; 4] = self.buf.get(self.pos..end).ok_or_else(|| "unexpected EOF".to_string())?.try_into().unwrap();
        self.pos = end;
        Ok(u32::from_le_bytes(bytes))
    }
    fn i32(&mut self) -> Result<i32, String> {
        self.u32().map(|v| v as i32)
    }
    fn i64(&mut self) -> Result<i64, String> {
        let end = self.pos.checked_add(8).ok_or_else(|| "unexpected EOF".to_string())?;
        let bytes: [u8; 8] = self.buf.get(self.pos..end).ok_or_else(|| "unexpected EOF".to_string())?.try_into().unwrap();
        self.pos = end;
        Ok(i64::from_le_bytes(bytes))
    }
    fn str(&mut self) -> Result<String, String> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Ok(String::new());
        }
        let end = self.pos.checked_add(len).ok_or_else(|| "unexpected EOF".to_string())?;
        let slice = self.buf.get(self.pos..end).ok_or_else(|| "unexpected EOF".to_string())?;
        self.pos = end;
        Ok(String::from_utf8_lossy(slice).into_owned())
    }
    fn skip_str(&mut self) -> Result<(), String> {
        let len = self.u32()? as usize;
        let end = self.pos.checked_add(len).ok_or_else(|| "unexpected EOF".to_string())?;
        if end > self.buf.len() {
            return Err("unexpected EOF".to_string());
        }
        self.pos = end;
        Ok(())
    }
}

fn decode_threads_bin(buf: &[u8]) -> Result<Vec<Thread>, String> {
    let mut r = BinReader::new(buf);
    let status = r.u8()?;
    if status != 0 {
        return Err(r.str()?);
    }
    let count = r.u32()? as usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let key = r.i64()?.to_string();
        let name = r.str()?;
        let kind = r.i64()?;
        r.skip_str()?; // snippet (unused by GTK UI)
        let last_activity = r.i64()?;
        let last_read = r.i64()?;
        let picture = r.str()?;
        let emoji = r.str()?;
        let mlen = r.u32()? as usize;
        let members = if mlen == 0 {
            None
        } else {
            let mut v = Vec::with_capacity(mlen.min(64));
            for _ in 0..mlen {
                v.push(r.str()?);
            }
            Some(v)
        };
        let plen = r.u32()? as usize;
        let member_pics = if plen == 0 {
            None
        } else {
            let mut v = Vec::with_capacity(plen.min(64));
            for _ in 0..plen {
                v.push(r.str()?);
            }
            Some(v)
        };
        let rlen = r.u32()? as usize;
        let mut readers = Vec::with_capacity(rlen.min(1024));
        for _ in 0..rlen {
            let _id = r.i64()?;
            let rname = r.str()?;
            let rpic = r.str()?;
            let rts = r.i64()?;
            readers.push(Reader { name: rname, picture: rpic, ts: rts });
        }
        out.push(Thread {
            key,
            kind,
            name,
            last_activity,
            last_read,
            picture,
            members,
            member_pics,
            emoji,
            readers,
        });
    }
    Ok(out)
}

fn decode_messages_bin(buf: &[u8]) -> Result<Vec<Message>, String> {
    let mut r = BinReader::new(buf);
    let status = r.u8()?;
    if status != 0 {
        return Err(r.str()?);
    }
    let count = r.u32()? as usize;
    let mut out = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        let id = r.str()?;
        let otid = r.str()?;
        let thread_key = r.i64()?.to_string();
        let sender = r.i64()?.to_string();
        let sender_name = r.str()?;
        let sender_pic = r.str()?;
        let text = r.str()?;
        let ts = r.i64()?;
        let _e2ee = r.u8()?;
        let reply = if r.u8()? != 0 {
            let rid = r.str()?;
            let rsender = r.i64()?;
            let rsender_name = r.str()?;
            let rtext = r.str()?;
            Some(Reply {
                id: rid,
                sender: if rsender == 0 { String::new() } else { rsender.to_string() },
                sender_name: rsender_name,
                text: rtext,
            })
        } else {
            None
        };
        let mlen = r.u32()? as usize;
        let mut media = Vec::with_capacity(mlen.min(64));
        for _ in 0..mlen {
            let kind = r.str()?;
            let mime = r.str()?;
            let name = r.str()?;
            let w = r.i32()?;
            let h = r.i32()?;
            let title = r.str()?;
            let desc = r.str()?;
            let href = r.str()?;
            let has_url = r.u8()? != 0;
            let has_wa = r.u8()? != 0;
            media.push(Media {
                kind,
                mime,
                w,
                h,
                title,
                href,
                name,
                desc,
                url: if has_url { "1".to_string() } else { String::new() },
                wa: if has_wa { "1".to_string() } else { String::new() },
            });
        }
        let rlen = r.u32()? as usize;
        let mut reactions = Vec::with_capacity(rlen.min(256));
        for _ in 0..rlen {
            let actor = r.i64()?.to_string();
            let emoji = r.str()?;
            reactions.push(Reaction { actor, emoji });
        }
        let mnlen = r.u32()? as usize;
        let mut mentions = Vec::with_capacity(mnlen.min(256));
        for _ in 0..mnlen {
            let mid = r.i64()?.to_string();
            let o = r.u32()? as usize;
            let l = r.u32()? as usize;
            mentions.push(Mention { id: mid, o, l });
        }
        let fxlen = r.u32()? as usize;
        let mut effects = Vec::with_capacity(fxlen.min(64));
        for _ in 0..fxlen {
            let o = r.u32()? as usize;
            let l = r.u32()? as usize;
            let emoji = r.str()?;
            effects.push(Effect { o, l, emoji });
        }
        out.push(Message {
            id,
            otid,
            state: Pending::No,
            thread_key,
            sender,
            sender_name,
            sender_pic,
            ts,
            text,
            media,
            reactions,
            mentions,
            effects,
            reply,
            files: Vec::new(),
        });
    }
    Ok(out)
}

type Job = Box<dyn FnOnce() + Send + 'static>;

fn make_pool(threads: usize) -> mpsc::Sender<Job> {
    let (tx, rx) = mpsc::channel::<Job>();
    let rx = Arc::new(Mutex::new(rx));
    for _ in 0..threads {
        let rx = rx.clone();
        std::thread::spawn(move || loop {
            let Ok(job) = rx.lock().unwrap().recv() else { return };
            job();
        });
    }
    tx
}

// Reusable worker pool for fast local database queries (never waits on Meta).
pub fn spawn_local(job: impl FnOnce() + Send + 'static) {
    static POOL: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    let _ = POOL.get_or_init(|| make_pool(2)).send(Box::new(job));
}

// Reusable worker pool for fire-and-forget background core calls (refresh, read, react).
fn spawn_bg(job: impl FnOnce() + Send + 'static) {
    static POOL: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    let _ = POOL.get_or_init(|| make_pool(4)).send(Box::new(job));
}

// Opens the data dir, off the GTK thread; the answer arrives as Net::Started.
// Events go to `tx` from then on.
pub fn start(data_dir: PathBuf, offline: bool, tx: async_channel::Sender<Net>) {
    let _ = EVENTS.set(tx.clone());
    let _ = MEDIA_DIR.set(data_dir.join("media"));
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
    spawn_bg(move || {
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

// Sends a reaction off the GTK thread on a single serialized worker so rapid
// toggles reach the core and Meta in the exact order clicked.
pub fn react(tx: async_channel::Sender<Net>, msg_id: String, emoji: String, seq: u64) {
    static POOL: OnceLock<mpsc::Sender<Job>> = OnceLock::new();
    let job = move || {
        let req = serde_json::json!({"op": "react", "msg": msg_id, "emoji": emoji});
        let error = call::<serde_json::Value>(req).err();
        let _ = tx.send_blocking(Net::ReactResult { msg_id, seq, error });
    };
    let _ = POOL.get_or_init(|| make_pool(1)).send(Box::new(job));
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
                    // Linux thread sleeps pause over suspend. Count the time asleep too.
                    let start = std::time::SystemTime::now();
                    for _ in 0..wait {
                        std::thread::sleep(Duration::from_secs(1));
                        if start.elapsed().is_ok_and(|d| d >= Duration::from_secs(wait)) {
                            break;
                        }
                    }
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

// The local file of a source: checks the on-disk media cache directly first,
// falling back to the Go core to download (and decrypt) on a cache miss. Blocks.
pub fn media_path(src: &Source) -> Result<PathBuf, String> {
    if let Some(p) = local_cached_path(src) {
        return Ok(p);
    }
    media_path_core(src)
}

fn media_path_core(src: &Source) -> Result<PathBuf, String> {
    let r: serde_json::Value = match src {
        Source::Media { msg, i } => call(serde_json::json!({"op": "media", "msg": msg, "i": i}))?,
        Source::Picture(url) => call(serde_json::json!({"op": "picture", "url": url}))?,
        Source::Web { url, video } => call(serde_json::json!({"op": "web", "url": url, "video": video}))?,
        Source::File(p) => return Ok(p.clone()),
    };
    Ok(PathBuf::from(r["path"].as_str().unwrap_or_default()))
}

// Pure-Rust SHA-256 (FIPS 180-4) returning lowercase hex, matching Go's crypto/sha256.
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let pad_len = ((data.len() + 9 + 63) / 64) * 64;
    let mut padded = Vec::with_capacity(pad_len);
    padded.extend_from_slice(data);
    padded.push(0x80);
    padded.resize(pad_len - 8, 0);
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in chunk.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (s, v) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *s = s.wrapping_add(v);
        }
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in state {
        for b in word.to_be_bytes() {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0xf) as usize] as char);
        }
    }
    out
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(s: &str, plus_as_space: bool) -> Option<String> {
    if !s.contains('%') && (!plus_as_space || !s.contains('+')) {
        return Some(s.to_string());
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hi = hex_val(*bytes.get(i + 1)?)?;
                let lo = hex_val(*bytes.get(i + 2)?)?;
                out.push((hi << 4) | lo);
                i += 3;
            }
            b'+' if plus_as_space => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

// Matches core/media.go:picture() cache filename ("pic-" + sha256("picture " + path + "?stp=" + stp)).
fn picture_cache_name(addr: &str) -> Option<String> {
    let (scheme, rest) = addr.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let before_frag = rest.split('#').next().unwrap_or(rest);
    let (before_query, query) = match before_frag.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (before_frag, None),
    };
    let (authority, raw_path) = match before_query.find('/') {
        Some(i) => (&before_query[..i], &before_query[i..]),
        None => (before_query, ""),
    };
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    if hostport.starts_with('[') {
        return None;
    }
    let host = hostport.split_once(':').map_or(hostport, |(h, _)| h);
    if !(host.ends_with(".fbcdn.net") || host.ends_with(".fbsbx.com") || host.ends_with(".facebook.com")) {
        return None;
    }
    let path = percent_decode(raw_path, false)?;
    let mut stp = String::new();
    if let Some(q) = query {
        for part in q.split('&') {
            if part.is_empty() {
                continue;
            }
            if part.contains(';') {
                return None;
            }
            let (rk, rv) = part.split_once('=').unwrap_or((part, ""));
            if percent_decode(rk, true)?.as_str() == "stp" {
                stp = percent_decode(rv, true)?;
                break;
            }
        }
    }
    Some(format!("pic-{}", sha256_hex(format!("picture {path}?stp={stp}").as_bytes())))
}

// Matches core/embed.go:webFile() cache filename ("pic-" + sha256("web " + link)).
fn web_cache_name(link: &str) -> Option<String> {
    let (scheme, rest) = link.split_once("://")?;
    if !(scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http")) {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return None;
    }
    Some(format!("pic-{}", sha256_hex(format!("web {link}").as_bytes())))
}

fn check_cached_file(path: PathBuf, touch_stale: bool) -> Option<PathBuf> {
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    if touch_stale {
        if let Ok(mtime) = meta.modified() {
            if mtime.elapsed().is_ok_and(|age| age > Duration::from_secs(24 * 3600)) {
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&path) {
                    let _ = f.set_modified(std::time::SystemTime::now());
                }
            }
        }
    }
    Some(path)
}

fn local_cached_path(src: &Source) -> Option<PathBuf> {
    local_cached_path_in(MEDIA_DIR.get().map(PathBuf::as_path), src)
}

fn local_cached_path_in(media_dir: Option<&Path>, src: &Source) -> Option<PathBuf> {
    match src {
        Source::File(p) => Some(p.clone()),
        Source::Media { msg, i } => {
            let dir = media_dir?;
            check_cached_file(dir.join(sha256_hex(format!("{msg}/{i}").as_bytes())), false)
        }
        Source::Picture(url) => {
            let dir = media_dir?;
            let name = picture_cache_name(url)?;
            check_cached_file(dir.join(name), true)
        }
        Source::Web { url, .. } => {
            let dir = media_dir?;
            let name = web_cache_name(url)?;
            check_cached_file(dir.join(name), true)
        }
    }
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
// Already-cached local files bypass Go/SQLite and go straight to the fixed
// 4-thread decode pool; only cache misses go through the fixed 4-thread fetch pool.
pub fn image_workers(tx: async_channel::Sender<Net>) -> mpsc::Sender<ImageJob> {
    let (decode_jobs, decode_rx) = mpsc::channel::<(String, PathBuf, i32, i32, bool)>();
    let decode_rx = Arc::new(Mutex::new(decode_rx));
    for _ in 0..4 {
        let (rx, tx) = (decode_rx.clone(), tx.clone());
        std::thread::spawn(move || loop {
            let Ok((key, path, w, h, web)) = rx.lock().unwrap().recv() else { return };
            let pixels = decode(&path, w, h, web);
            if tx.send_blocking(Net::Image { key, pixels }).is_err() {
                return;
            }
        });
    }
    let (fetch_jobs, fetch_rx) = mpsc::channel::<ImageJob>();
    let fetch_rx = Arc::new(Mutex::new(fetch_rx));
    for _ in 0..4 {
        let (rx, decode_jobs, tx) = (fetch_rx.clone(), decode_jobs.clone(), tx.clone());
        std::thread::spawn(move || loop {
            let Ok((key, src, w, h)) = rx.lock().unwrap().recv() else { return };
            let web = matches!(src, Source::Web { .. });
            match media_path_core(&src) {
                Ok(path) => {
                    let _ = decode_jobs.send((key, path, w, h, web));
                }
                Err(_) => {
                    let _ = tx.send_blocking(Net::Image { key, pixels: None });
                }
            }
        });
    }
    let (jobs, rx) = mpsc::channel::<ImageJob>();
    std::thread::spawn(move || {
        for (key, src, w, h) in rx {
            if let Some(path) = local_cached_path(&src) {
                let web = matches!(src, Source::Web { .. });
                let _ = decode_jobs.send((key, path, w, h, web));
            } else {
                let _ = fetch_jobs.send((key, src, w, h));
            }
        }
    });
    jobs
}

fn decode(path: &Path, w: i32, h: i32, web: bool) -> Option<Pixels> {
    const MAX_DECODE_BYTES: u64 = 32 << 20;
    let file = std::fs::File::open(path).ok()?;
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::with_capacity(len.min(MAX_DECODE_BYTES) as usize + 1);
    file.take(MAX_DECODE_BYTES).read_to_end(&mut buf).ok()?;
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
    let img = reader.decode().ok()?;
    let (tw, th) = (w.max(1) as u32, h.max(1) as u32);
    let img = if img.width() > tw || img.height() > th {
        img.thumbnail(tw, th)
    } else {
        img
    };
    Some(pixels(img))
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

    fn put_str(buf: &mut Vec<u8>, s: &str) {
        buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        buf.extend_from_slice(s.as_bytes());
    }

    #[test]
    fn decode_messages_bin_roundtrip() {
        let mut buf = Vec::new();
        buf.push(0); // status ok
        buf.extend_from_slice(&2u32.to_le_bytes()); // 2 messages

        // Message 1: full fields with reply, media, reactions, mentions, effects, unicode/emoji
        put_str(&mut buf, "mid.1");
        put_str(&mut buf, "999001");
        buf.extend_from_slice(&12345678901234i64.to_le_bytes());
        buf.extend_from_slice(&42i64.to_le_bytes());
        put_str(&mut buf, "Żółć 🎉");
        put_str(&mut buf, "https://example.com/pic.jpg");
        put_str(&mut buf, "hello @world 🔥 café");
        buf.extend_from_slice(&1700000001000i64.to_le_bytes());
        buf.push(1); // e2ee
        buf.push(1); // has_reply
        put_str(&mut buf, "mid.0");
        buf.extend_from_slice(&7i64.to_le_bytes());
        put_str(&mut buf, "Alice");
        put_str(&mut buf, "quoted 日本語");
        // media (2 items)
        buf.extend_from_slice(&2u32.to_le_bytes());
        put_str(&mut buf, "image");
        put_str(&mut buf, "image/jpeg");
        put_str(&mut buf, "photo.jpg");
        buf.extend_from_slice(&1920i32.to_le_bytes());
        buf.extend_from_slice(&1080i32.to_le_bytes());
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        buf.push(1); // has_url
        buf.push(0); // has_wa
        put_str(&mut buf, "link");
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        buf.extend_from_slice(&0i32.to_le_bytes());
        buf.extend_from_slice(&0i32.to_le_bytes());
        put_str(&mut buf, "Title");
        put_str(&mut buf, "Desc ✨");
        put_str(&mut buf, "https://example.com");
        buf.push(0); // has_url
        buf.push(1); // has_wa
        // reactions (2)
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&42i64.to_le_bytes());
        put_str(&mut buf, "❤️");
        buf.extend_from_slice(&99i64.to_le_bytes());
        put_str(&mut buf, "😂");
        // mentions (1)
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&99i64.to_le_bytes());
        buf.extend_from_slice(&6u32.to_le_bytes());
        buf.extend_from_slice(&6u32.to_le_bytes());
        // effects (1)
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&5u32.to_le_bytes());
        put_str(&mut buf, "🎉");

        // Message 2: minimal empty fields + reply with sender=0
        put_str(&mut buf, "mid.2");
        put_str(&mut buf, "");
        buf.extend_from_slice(&12345678901234i64.to_le_bytes());
        buf.extend_from_slice(&0i64.to_le_bytes());
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        buf.extend_from_slice(&1700000002000i64.to_le_bytes());
        buf.push(0); // e2ee
        buf.push(1); // has_reply
        put_str(&mut buf, "mid.missing");
        buf.extend_from_slice(&0i64.to_le_bytes());
        put_str(&mut buf, "");
        put_str(&mut buf, "snippet");
        buf.extend_from_slice(&0u32.to_le_bytes()); // media
        buf.extend_from_slice(&0u32.to_le_bytes()); // reactions
        buf.extend_from_slice(&0u32.to_le_bytes()); // mentions
        buf.extend_from_slice(&0u32.to_le_bytes()); // effects

        let ms = decode_messages_bin(&buf).unwrap();
        assert_eq!(ms.len(), 2);
        let m = &ms[0];
        assert_eq!(m.id, "mid.1");
        assert_eq!(m.otid, "999001");
        assert_eq!(m.thread_key, "12345678901234");
        assert_eq!(m.sender, "42");
        assert_eq!(m.sender_name, "Żółć 🎉");
        assert_eq!(m.sender_pic, "https://example.com/pic.jpg");
        assert_eq!(m.text, "hello @world 🔥 café");
        assert_eq!(m.ts, 1700000001000);
        assert_eq!(m.state, Pending::No);
        let r = m.reply.as_ref().unwrap();
        assert_eq!((r.id.as_str(), r.sender.as_str(), r.sender_name.as_str(), r.text.as_str()), ("mid.0", "7", "Alice", "quoted 日本語"));
        assert_eq!(m.media.len(), 2);
        assert_eq!((m.media[0].w, m.media[0].h, !m.media[0].url.is_empty(), m.media[0].wa.is_empty()), (1920, 1080, true, true));
        assert_eq!((m.media[1].title.as_str(), m.media[1].desc.as_str(), m.media[1].url.is_empty(), !m.media[1].wa.is_empty()), ("Title", "Desc ✨", true, true));
        assert_eq!(m.reactions.len(), 2);
        assert_eq!((m.reactions[0].actor.as_str(), m.reactions[0].emoji.as_str()), ("42", "❤️"));
        assert_eq!(m.mentions.len(), 1);
        assert_eq!((m.mentions[0].id.as_str(), m.mentions[0].o, m.mentions[0].l), ("99", 6, 6));
        assert_eq!(m.effects.len(), 1);
        assert_eq!((m.effects[0].o, m.effects[0].l, m.effects[0].emoji.as_str()), (0, 5, "🎉"));

        let m2 = &ms[1];
        assert_eq!(m2.id, "mid.2");
        assert_eq!(m2.reply.as_ref().unwrap().sender, "");
        assert_eq!(m2.reply.as_ref().unwrap().text, "snippet");
        assert!(m2.media.is_empty() && m2.reactions.is_empty() && m2.mentions.is_empty() && m2.effects.is_empty());
    }

    #[test]
    fn decode_messages_bin_error_and_eof() {
        let mut buf = vec![1u8];
        put_str(&mut buf, "db busy");
        assert_eq!(decode_messages_bin(&buf).unwrap_err(), "db busy");
        assert!(decode_messages_bin(&[]).is_err());
        assert!(decode_messages_bin(&[0, 1, 0, 0, 0]).is_err()); // truncated message
    }

    #[test]
    fn decode_threads_bin_roundtrip() {
        let mut buf = Vec::new();
        buf.push(0); // status ok
        buf.extend_from_slice(&2u32.to_le_bytes()); // 2 threads

        // Thread 1: group with members, member_pics, readers, emoji, unicode
        buf.extend_from_slice(&98765432109876i64.to_le_bytes());
        put_str(&mut buf, "Family 🎉");
        buf.extend_from_slice(&16i64.to_le_bytes());
        put_str(&mut buf, "snippet café");
        buf.extend_from_slice(&1700000005000i64.to_le_bytes());
        buf.extend_from_slice(&1700000004000i64.to_le_bytes());
        put_str(&mut buf, "https://example.com/group.jpg");
        put_str(&mut buf, "❤️");
        buf.extend_from_slice(&2u32.to_le_bytes());
        put_str(&mut buf, "Alice");
        put_str(&mut buf, "Żółć");
        buf.extend_from_slice(&2u32.to_le_bytes());
        put_str(&mut buf, "https://example.com/a.jpg");
        put_str(&mut buf, "https://example.com/b.jpg");
        buf.extend_from_slice(&2u32.to_le_bytes());
        buf.extend_from_slice(&7i64.to_le_bytes());
        put_str(&mut buf, "Alice");
        put_str(&mut buf, "https://example.com/a.jpg");
        buf.extend_from_slice(&1700000004500i64.to_le_bytes());
        buf.extend_from_slice(&9i64.to_le_bytes());
        put_str(&mut buf, "Bob");
        put_str(&mut buf, "");
        buf.extend_from_slice(&1700000005000i64.to_le_bytes());

        // Thread 2: minimal 1:1 thread
        buf.extend_from_slice(&42i64.to_le_bytes());
        put_str(&mut buf, "Jane Doe");
        buf.extend_from_slice(&1i64.to_le_bytes());
        put_str(&mut buf, "");
        buf.extend_from_slice(&1700000001000i64.to_le_bytes());
        buf.extend_from_slice(&1700000001000i64.to_le_bytes());
        put_str(&mut buf, "");
        put_str(&mut buf, "");
        buf.extend_from_slice(&0u32.to_le_bytes()); // members
        buf.extend_from_slice(&0u32.to_le_bytes()); // member_pics
        buf.extend_from_slice(&0u32.to_le_bytes()); // readers

        let ts = decode_threads_bin(&buf).unwrap();
        assert_eq!(ts.len(), 2);
        let t1 = &ts[0];
        assert_eq!(t1.key, "98765432109876");
        assert_eq!(t1.name, "Family 🎉");
        assert_eq!(t1.kind, 16);
        assert_eq!(t1.last_activity, 1700000005000);
        assert_eq!(t1.last_read, 1700000004000);
        assert_eq!(t1.picture, "https://example.com/group.jpg");
        assert_eq!(t1.emoji, "❤️");
        assert_eq!(t1.members.as_deref(), Some(&["Alice".to_string(), "Żółć".to_string()][..]));
        assert_eq!(t1.member_pics.as_deref(), Some(&["https://example.com/a.jpg".to_string(), "https://example.com/b.jpg".to_string()][..]));
        assert_eq!(t1.readers.len(), 2);
        assert_eq!((t1.readers[0].name.as_str(), t1.readers[0].picture.as_str(), t1.readers[0].ts), ("Alice", "https://example.com/a.jpg", 1700000004500));
        assert_eq!((t1.readers[1].name.as_str(), t1.readers[1].picture.as_str(), t1.readers[1].ts), ("Bob", "", 1700000005000));

        let t2 = &ts[1];
        assert_eq!(t2.key, "42");
        assert_eq!(t2.name, "Jane Doe");
        assert_eq!(t2.kind, 1);
        assert!(t2.members.is_none() && t2.member_pics.is_none() && t2.readers.is_empty());
    }

    #[test]
    fn decode_threads_bin_error_and_eof() {
        let mut buf = vec![1u8];
        put_str(&mut buf, "not started");
        assert_eq!(decode_threads_bin(&buf).err().as_deref(), Some("not started"));
        assert!(decode_threads_bin(&[]).is_err());
        assert!(decode_threads_bin(&[0, 1, 0, 0, 0]).is_err());
        assert!(decode_threads_bin(&[0, 0, 0, 0, 0]).unwrap().is_empty());
    }

    #[test]
    fn decode_answer_single_pass() {
        let ok: Vec<String> = decode_answer(br#"{"ok":["a","b"]}"#).unwrap();
        assert_eq!(ok, ["a", "b"]);
        let err = decode_answer::<Vec<String>>(br#"{"error":"offline mode"}"#).unwrap_err();
        assert_eq!(err, "offline mode");
    }

    #[test]
    fn sha256_nist_vectors_and_core_keys() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu"),
            "cf5b16a778af8380036ce59e7b0492370b249b11e8f07a51afac45037afee9d1"
        );
        // Matches Go core/media.go:mediaPath("mid.$123", 0)
        assert_eq!(sha256_hex(b"mid.$123/0"), "7ebc11abf39507b4cea9258642f009c878d63bfb25a58a50bad3f007935a260c");
    }

    #[test]
    fn local_cache_names_match_go_core() {
        // Bad picture URLs rejected (same cases as core/main_test.go:TestPictureLinks)
        for bad in [
            "http://scontent.xx.fbcdn.net/a.jpg",
            "https://example.com/a.jpg",
            "https://fbcdn.net.example.com/a.jpg",
            "file:///etc/passwd",
        ] {
            assert_eq!(picture_cache_name(bad), None, "should reject {bad}");
        }
        // Renewed signature / different CDN host hashes to the exact same cache file
        let a = picture_cache_name("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=1&oe=2").unwrap();
        let b = picture_cache_name("https://scontent-b.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=3&oe=4").unwrap();
        let c = picture_cache_name("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s200x200&oh=1&oe=2").unwrap();
        assert_eq!(a, "pic-aa48b0b0ae16996ad2055c61e660ff9d1ead111eeaeaefcab4e6ca398fd9ef16");
        assert_eq!(a, b);
        assert_eq!(c, "pic-f9bef1c1900fcc6eb36d44e90976c1cab33fdb4dc03223c87edc67fecab0123f");
        assert_ne!(a, c);
        // Percent-encoded path and '+' in query param match Go's url.Parse
        assert_eq!(
            picture_cache_name("https://lookaside.fbsbx.com/v/my%20pic.jpg?oh=1&stp=a+b").unwrap(),
            "pic-41c94417946481148d039fdaee761b1f12f7b8fe8445fb7afcb37ce3ad47e679"
        );
        // Web embed cache name matches Go core/embed.go:webFile
        assert_eq!(
            web_cache_name("https://example.com/img.png").unwrap(),
            "pic-a6a28093ef22e3c4726e3686aa75bcb32b6b518f302b8173466f7ea905dab8e5"
        );
        assert_eq!(web_cache_name("file:///etc/passwd"), None);

        // On-disk cache lookup in a temp dir
        let dir = std::env::temp_dir().join(format!("courier-test-media-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let media_file = dir.join("7ebc11abf39507b4cea9258642f009c878d63bfb25a58a50bad3f007935a260c");
        let pic_file = dir.join(&a);
        let web_file = dir.join("pic-a6a28093ef22e3c4726e3686aa75bcb32b6b518f302b8173466f7ea905dab8e5");
        let src_media = Source::Media { msg: "mid.$123".into(), i: 0 };
        let src_pic = Source::Picture("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=9".into());
        let src_web = Source::Web { url: "https://example.com/img.png".into(), video: false };

        // Misses before files exist
        assert_eq!(local_cached_path_in(Some(&dir), &src_media), None);
        assert_eq!(local_cached_path_in(Some(&dir), &src_pic), None);
        assert_eq!(local_cached_path_in(Some(&dir), &src_web), None);
        assert_eq!(local_cached_path_in(None, &Source::File(PathBuf::from("/tmp/x.png"))), Some(PathBuf::from("/tmp/x.png")));

        // Hits once files exist
        std::fs::write(&media_file, b"m").unwrap();
        std::fs::write(&pic_file, b"p").unwrap();
        std::fs::write(&web_file, b"w").unwrap();
        assert_eq!(local_cached_path_in(Some(&dir), &src_media), Some(media_file));
        assert_eq!(local_cached_path_in(Some(&dir), &src_pic), Some(pic_file));
        assert_eq!(local_cached_path_in(Some(&dir), &src_web), Some(web_file));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
