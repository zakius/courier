// Text and time helpers: emoticons, links, mentions and dates.
use crate::model::{Effect, FxWord, Mention, Message};
use gtk::glib;

// The last word as emoji if it's an emoticon (typed right before Enter).
pub fn emojify_last(s: &str) -> String {
    let s = s.trim_end();
    let word = s.rsplit(char::is_whitespace).next().unwrap_or("");
    match emoticon(word) {
        Some(e) => format!("{}{e}", &s[..s.len() - word.len()]),
        None => s.to_string(),
    }
}

// One-line description of a message: its text, or "[image]" and the like.
pub fn snippet(m: &Message) -> String {
    if !m.text.is_empty() {
        return m.text.clone();
    }
    m.media.first().map(|a| format!("[{}]", a.kind)).unwrap_or_default()
}

// Whether text is just a web address, as a browser's "Copy Image" puts
// beside the picture.
pub fn is_single_url(text: &str) -> bool {
    let t = text.trim();
    (t.starts_with("http://") || t.starts_with("https://")) && !t.contains(char::is_whitespace)
}

// Whether `word` appears in `text` as a whole word (both already lowercase).
pub fn has_word(text: &str, word: &str) -> bool {
    !word.is_empty()
        && text.match_indices(word).any(|(i, _)| {
            let before = text[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
            let after = text[i + word.len()..].chars().next().is_none_or(|c| !c.is_alphanumeric());
            before && after
        })
}

// The word effects in text: each whole-word use of one of the chat's
// effect words, ignoring case, as Messenger marks them.
pub fn effects_in(text: &str, words: &[FxWord]) -> Vec<Effect> {
    let mut found: Vec<Effect> = vec![];
    for w in words {
        let word = w.word.to_lowercase();
        let chars = word.chars().count();
        for (a, _) in text.char_indices() {
            let b = text[a..].char_indices().nth(chars).map_or(text.len(), |(i, _)| a + i);
            let before = text[..a].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
            let after = text[b..].chars().next().is_none_or(|c| !c.is_alphanumeric());
            if before && after && text[a..b].to_lowercase() == word {
                let o = text[..a].encode_utf16().count();
                found.push(Effect { o, l: text[a..b].encode_utf16().count(), emoji: w.emoji.clone() });
            }
        }
    }
    found.sort_by(|x, y| x.o.cmp(&y.o).then(y.l.cmp(&x.l)));
    let mut end = 0;
    found.retain(|e| e.o >= end && {
        end = e.o + e.l;
        true
    });
    found
}

// None for a timestamp GLib can't represent: a bad one from Meta shows as
// an empty date instead of stopping the app.
fn local(ts: i64) -> Option<glib::DateTime> {
    glib::DateTime::from_unix_local(ts / 1000).ok()
}
fn pack_ymd(y: i32, m: i32, d: i32) -> i32 {
    y * 512 + m * 32 + d
}
fn day_bounds(d: &glib::DateTime) -> Option<(i64, i64)> {
    let start = glib::DateTime::from_local(d.year(), d.month(), d.day_of_month(), 0, 0, 0.0).ok()?;
    let end = start.add_days(1).ok()?;
    Some((start.to_unix(), end.to_unix()))
}
pub fn fmt(ts: i64, f: &str) -> String {
    let Some(d) = local(ts) else { return String::new() };
    d.format(f).map(|s| s.to_string()).unwrap_or_default()
}
pub fn fmt_short_time(ts: i64) -> String {
    let Some(d) = local(ts) else { return String::new() };
    format!("{:02}:{:02}", d.hour(), d.minute())
}
pub fn fmt_full_time(ts: i64) -> String {
    fmt(ts, "%A, %-d %B %Y, %H:%M")
}

// Per-sync local-time context: queries `now_local()` once and caches the last
// resolved local calendar day's [start, end) unix-second bounds so consecutive
// messages on the same day use integer arithmetic instead of GLib DateTime calls.
pub struct DayContext {
    now_year: i32,
    today_start: i64,
    today_end: i64,
    yesterday_start: i64,
    has_today: bool,
    cached_start: i64,
    cached_end: i64,
    cached_key: i32,
}

impl DayContext {
    pub fn now() -> Self {
        if let Ok(now) = glib::DateTime::now_local() {
            let now_year = now.year();
            let today_key = pack_ymd(now_year, now.month(), now.day_of_month());
            if let Some((today_start, today_end)) = day_bounds(&now) {
                let yesterday_start = glib::DateTime::from_local(now_year, now.month(), now.day_of_month(), 0, 0, 0.0)
                    .ok()
                    .and_then(|d| d.add_days(-1).ok())
                    .map(|d| d.to_unix())
                    .unwrap_or(today_start - 86_400);
                return Self {
                    now_year,
                    today_start,
                    today_end,
                    yesterday_start,
                    has_today: true,
                    cached_start: today_start,
                    cached_end: today_end,
                    cached_key: today_key,
                };
            }
        }
        Self {
            now_year: 0,
            today_start: 0,
            today_end: 0,
            yesterday_start: 0,
            has_today: false,
            cached_start: 0,
            cached_end: 0,
            cached_key: 0,
        }
    }

    // Packed local (year, month, day), or 0 for an unrepresentable timestamp.
    pub fn day_of(&mut self, ts: i64) -> i32 {
        let sec = ts / 1000;
        if self.cached_key != 0 && sec >= self.cached_start && sec < self.cached_end {
            return self.cached_key;
        }
        let Some(d) = local(ts) else { return 0 };
        let key = pack_ymd(d.year(), d.month(), d.day_of_month());
        if let Some((start, end)) = day_bounds(&d) {
            if sec >= start && sec < end {
                self.cached_start = start;
                self.cached_end = end;
                self.cached_key = key;
            }
        }
        key
    }

    // "Today", "Yesterday", the weekday within a week, then the date.
    pub fn day_label(&mut self, ts: i64) -> String {
        let sec = ts / 1000;
        if self.has_today {
            if sec >= self.today_start && sec < self.today_end {
                return "Today".into();
            }
            if sec >= self.yesterday_start && sec < self.today_start {
                return "Yesterday".into();
            }
        }
        let Some(d) = local(ts) else { return String::new() };
        let key = pack_ymd(d.year(), d.month(), d.day_of_month());
        let start = if let Some((s, e)) = day_bounds(&d) {
            if sec >= s && sec < e {
                self.cached_start = s;
                self.cached_end = e;
                self.cached_key = key;
            }
            Some(s)
        } else {
            None
        };
        let ago = match (self.has_today, start) {
            (true, Some(s)) => ((self.today_start - s) as f64 / 86400.0).round() as i64,
            _ => i64::MAX,
        };
        match ago {
            0 => "Today".into(),
            1 => "Yesterday".into(),
            n if n < 7 => d.format("%A").map(|s| s.to_string()).unwrap_or_default(),
            _ if self.has_today && d.year() == self.now_year => d.format("%-d %b").map(|s| s.to_string()).unwrap_or_default(),
            _ => d.format("%-d %b %Y").map(|s| s.to_string()).unwrap_or_default(),
        }
    }

    // HH:MM using cached non-DST day bounds when possible.
    pub fn fmt_short_time(&mut self, ts: i64) -> String {
        let sec = ts / 1000;
        if self.cached_key != 0 && sec >= self.cached_start && sec < self.cached_end && self.cached_end - self.cached_start == 86_400 {
            let rem = sec - self.cached_start;
            return format!("{:02}:{:02}", rem / 3600, (rem % 3600) / 60);
        }
        let Some(d) = local(ts) else { return String::new() };
        if let Some((start, end)) = day_bounds(&d) {
            if sec >= start && sec < end {
                self.cached_start = start;
                self.cached_end = end;
                self.cached_key = pack_ymd(d.year(), d.month(), d.day_of_month());
            }
        }
        format!("{:02}:{:02}", d.hour(), d.minute())
    }
}

// "Today", "Yesterday", the weekday within a week, then the date
#[cfg(test)]
pub fn day_label(ts: i64) -> String {
    DayContext::now().day_label(ts)
}
// the chat list's time: the hour today, then the day
pub fn short_when(ts: i64) -> String {
    if ts <= 0 {
        return String::new(); // no activity yet
    }
    let Some(d) = local(ts) else { return String::new() };
    let Ok(now) = glib::DateTime::now_local() else { return String::new() };
    let ago = match (day_bounds(&now), day_bounds(&d)) {
        (Some((a, _)), Some((b, _))) => ((a - b) as f64 / 86400.0).round() as i64,
        _ => i64::MAX,
    };
    match ago {
        0 => format!("{:02}:{:02}", d.hour(), d.minute()),
        1 => "Yesterday".into(),
        n if n < 7 => d.format("%a").map(|s| s.to_string()).unwrap_or_default(),
        _ if d.year() == now.year() => d.format("%-d %b").map(|s| s.to_string()).unwrap_or_default(),
        _ => d.format("%-d %b %Y").map(|s| s.to_string()).unwrap_or_default(),
    }
}

pub fn initial(s: &str) -> String {
    s.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_else(|| "?".into())
}

// Messenger's emoticons: typed ones turn into emoji, received ones show as emoji.
const EMOTICONS: &[(&str, &str)] = &[
    (":)", "🙂"), (":-)", "🙂"), (":(", "🙁"), (":-(", "🙁"), (":D", "😀"), (":-D", "😀"), (";)", "😉"), (";-)", "😉"),
    (":P", "😛"), (":p", "😛"), (":-P", "😛"), (":-p", "😛"), (":O", "😮"), (":o", "😮"), (":-O", "😮"), (":*", "😘"), (":-*", "😘"),
    ("<3", "❤️"), ("</3", "💔"), (":'(", "😢"), ("B-)", "😎"), ("8-)", "😎"), (">:(", "😠"), (">:O", "😠"), ("O:)", "😇"), ("3:)", "😈"),
    (":/", "😕"), (":-/", "😕"), (":\\", "😕"), ("-_-", "😑"), ("^_^", "😊"), ("o.O", "😳"), ("O.o", "😳"), (":|]", "🤖"), ("(y)", "👍"), (":poop:", "💩"),
];

pub fn emoticon(word: &str) -> Option<&'static str> {
    if !matches!(word.len(), 2 | 3 | 6) {
        return None;
    }
    if !matches!(word.as_bytes()[0], b':' | b';' | b'<' | b'B' | b'8' | b'>' | b'O' | b'3' | b'-' | b'^' | b'o' | b'(') {
        return None;
    }
    EMOTICONS.iter().find(|(k, _)| *k == word).map(|(_, v)| *v)
}

// Whether text requires Pango markup spans (mentions, word effects, or web links).
// Plain text and emoticons alone use Label::set_text directly, skipping the XML parser.
pub fn has_markup_spans(text: &str, mentions: &[Mention], effects: &[Effect]) -> bool {
    !mentions.is_empty()
        || !effects.is_empty()
        || text.contains("http://")
        || text.contains("https://")
}

// Plain text with standalone emoticons turned into emoji; borrows without
// allocating when no emoticon is present.
pub fn plain_text_with_emoticons(text: &str) -> std::borrow::Cow<'_, str> {
    if text.split_whitespace().any(|w| emoticon(w).is_some()) {
        std::borrow::Cow::Owned(emojify(text))
    } else {
        std::borrow::Cow::Borrowed(text)
    }
}

// Standalone emoticons as emoji; the ":/" inside "https://" isn't standalone.
fn emojify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut word = String::new();
    for c in s.chars().chain(std::iter::once('\n')) {
        if c.is_whitespace() {
            out.push_str(emoticon(&word).unwrap_or(&word));
            word.clear();
            out.push(c);
        } else {
            word.push(c);
        }
    }
    out.pop(); // the sentinel newline
    out
}

// Byte index of a UTF-16 offset into s.
pub fn byte_at(s: &str, u16_off: usize) -> usize {
    let mut n = 0;
    for (b, c) in s.char_indices() {
        if n >= u16_off {
            return b;
        }
        n += c.len_utf16();
    }
    s.len()
}

// Message text as markup: @mentions bold (yours highlighted), word effects
// as "fx:" links that rain their emoji, web links clickable, emoticons as emoji.
pub fn text_markup(text: &str, mentions: &[Mention], effects: &[Effect], me: &str) -> String {
    let mut spans: Vec<(usize, usize, String)> = mentions
        .iter()
        .map(|m| {
            let open = if m.id == me { r##"<span weight="bold" bgcolor="#2a6be0" bgalpha="35%">"## } else { "<b>" };
            (byte_at(text, m.o), byte_at(text, m.o + m.l), open.to_string())
        })
        .chain(effects.iter().map(|e| (byte_at(text, e.o), byte_at(text, e.o + e.l), format!(r#"<a href="fx:{}" title="Word effect {}">"#, glib::markup_escape_text(&e.emoji), glib::markup_escape_text(&e.emoji)))))
        .filter(|(a, b, _)| a < b)
        .collect();
    spans.sort_by_key(|s| s.0);
    let (mut out, mut pos) = (String::new(), 0);
    for (a, b, open) in spans {
        if a < pos {
            continue; // overlapping span
        }
        let close = if open.starts_with("<a") { "</a>" } else if open.starts_with("<span") { "</span>" } else { "</b>" };
        out.push_str(&linkify(&emojify(&text[pos..a])));
        out.push_str(&format!("{open}{}{close}", glib::markup_escape_text(&text[a..b])));
        pos = b;
    }
    out.push_str(&linkify(&emojify(&text[pos..])));
    out
}

// Where tagged people's "@Name" still stand in the final text (edited-away
// tags drop out), as mentions with UTF-16 offsets.
pub fn tags_in(text: &str, tags: &[(String, String)]) -> Vec<Mention> {
    let mut found: Vec<Mention> = vec![];
    let mut seen = std::collections::HashSet::new();
    for (id, name) in tags.iter().filter(|t| seen.insert((*t).clone())) {
        let label = format!("@{name}");
        for (b, _) in text.match_indices(&label) {
            found.push(Mention { id: id.clone(), o: text[..b].encode_utf16().count(), l: label.encode_utf16().count() });
        }
    }
    found.sort_by(|a, b| a.o.cmp(&b.o).then(b.l.cmp(&a.l)));
    let mut end = 0;
    found.retain(|m| m.o >= end && {
        end = m.o + m.l;
        true
    });
    found
}

// Escaped text with web links clickable; punctuation right after a link
// (a full stop, a closing bracket) stays outside it.
fn linkify(text: &str) -> String {
    let (mut out, mut rest) = (String::new(), text);
    while let Some(i) = rest.find("http") {
        let tail = &rest[i..];
        let starts_word = rest[..i].chars().next_back().is_none_or(|c| !c.is_alphanumeric());
        let end = tail.find(|c: char| c.is_whitespace() || "<>\"".contains(c)).unwrap_or(tail.len());
        let mut url = &tail[..end];
        // trailing punctuation isn't part of a link, except a bracket the link opened
        while let Some(c) = url.chars().last() {
            let opened = c == ')' && url.matches('(').count() >= url.matches(')').count();
            if !".,;:!?)]'*".contains(c) || opened {
                break;
            }
            url = &url[..url.len() - c.len_utf8()];
        }
        let is_link = starts_word && (url.starts_with("http://") && url.len() > 7 || url.starts_with("https://") && url.len() > 8);
        if !is_link {
            out.push_str(&glib::markup_escape_text(&rest[..i + 4]));
            rest = &rest[i + 4..];
            continue;
        }
        let esc = glib::markup_escape_text(url);
        out.push_str(&glib::markup_escape_text(&rest[..i]));
        out.push_str(&format!("<a href=\"{esc}\">{esc}</a>"));
        rest = &tail[url.len()..];
    }
    out.push_str(&glib::markup_escape_text(rest));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_url() {
        assert!(is_single_url(" https://example.com/a.png\n"));
        assert!(!is_single_url("see https://example.com"));
        assert!(!is_single_url("file:///tmp/a.png"));
        assert!(!is_single_url(""));
    }

    #[test]
    fn text_helpers() {
        assert_eq!(emojify("hi :) https://x.y/a :/"), "hi 🙂 https://x.y/a 😕");
        assert_eq!(emojify(":D\n<3"), "😀\n❤️");
        // UTF-16 offsets: the emoji before the mention counts as 2 units
        let text = "😀 @Ann hi";
        let m = tags_in(text, &[("7".into(), "Ann".into()), ("7".into(), "Ann".into())]);
        assert_eq!(m.len(), 1);
        assert_eq!((m[0].o, m[0].l), (3, 4));
        assert_eq!(text_markup(text, &m, &[], "me"), "😀 <b>@Ann</b> hi");
        assert!(text_markup(text, &m, &[], "7").contains("bgcolor"), "your own mention is highlighted");
        let fx = [Effect { o: 8, l: 2, emoji: "🎉".into() }];
        assert_eq!(text_markup(text, &[], &fx, "me"), r#"😀 @Ann <a href="fx:🎉" title="Word effect 🎉">hi</a>"#);
        let words = [FxWord { word: "Party".into(), emoji: "🎉".into() }, FxWord { word: "hi".into(), emoji: "👋".into() }];
        let fx = effects_in("😀 PARTY, party-hi parties hi", &words);
        assert_eq!(fx.iter().map(|e| (e.o, e.l, e.emoji.as_str())).collect::<Vec<_>>(), [(3, 5, "🎉"), (10, 5, "🎉"), (16, 2, "👋"), (27, 2, "👋")]);
        // a longer tag wins over a shorter one at the same spot
        let m = tags_in("@Ann Lee x", &[("1".into(), "Ann".into()), ("2".into(), "Ann Lee".into())]);
        assert_eq!(m.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), ["2"]);
    }

    #[test]
    fn bad_timestamp_has_no_date() {
        assert_eq!(fmt(i64::MAX, "%F"), "");
        assert_eq!(day_label(i64::MAX), "");
        assert_eq!(short_when(i64::MAX), "");
        let mut ctx = DayContext::now();
        assert_eq!(ctx.day_of(i64::MAX), 0);
        assert_eq!(ctx.day_label(i64::MAX), "");
        assert_eq!(ctx.fmt_short_time(i64::MAX), "");
    }

    #[test]
    fn day_context_matches_glib_formatting() {
        let now_ms = glib::real_time() / 1000;
        let samples = [
            now_ms,
            now_ms - 3_600_000,
            now_ms - 86_400_000,
            now_ms - 3 * 86_400_000,
            now_ms - 40 * 86_400_000,
            now_ms - 400 * 86_400_000,
        ];
        let mut ctx = DayContext::now();
        for ts in samples {
            assert_eq!(ctx.fmt_short_time(ts), fmt(ts, "%H:%M"), "short time mismatch for {ts}");
            assert_eq!(fmt_short_time(ts), fmt(ts, "%H:%M"));
            let d = local(ts).unwrap();
            assert_eq!(ctx.day_of(ts), pack_ymd(d.year(), d.month(), d.day_of_month()));
        }
        assert_eq!(ctx.day_label(now_ms), "Today");
        assert_eq!(ctx.day_label(now_ms - 86_400_000), "Yesterday");
        // repeated same-day lookup hits cached interval
        assert_eq!(ctx.day_of(samples[5]), ctx.day_of(samples[5] + 60_000));
    }

    #[test]
    fn links() {
        assert_eq!(linkify("see https://a.b/c."), r#"see <a href="https://a.b/c">https://a.b/c</a>."#);
        assert_eq!(linkify("(http://x.y)\nhttps://z.w/?a=1&b=2"), r#"(<a href="http://x.y">http://x.y</a>)
<a href="https://z.w/?a=1&amp;b=2">https://z.w/?a=1&amp;b=2</a>"#);
        assert_eq!(linkify("xhttps://no http:// <b>"), "xhttps://no http:// &lt;b&gt;");
        assert_eq!(linkify("(see https://w.org/Rust_(language))"), r#"(see <a href="https://w.org/Rust_(language)">https://w.org/Rust_(language)</a>)"#);
    }

    #[test]
    fn markup_spans_and_plain_emoticons() {
        assert!(!has_markup_spans("", &[], &[]));
        assert!(!has_markup_spans("hello world 1 < 2 & 3 > 0 🎉", &[], &[]));
        assert!(!has_markup_spans("http is a protocol", &[], &[]));
        assert!(!has_markup_spans("not:)standalone", &[], &[]));
        assert!(has_markup_spans("check https://example.com", &[], &[]));
        assert!(has_markup_spans("http://x.y", &[], &[]));
        assert!(matches!(plain_text_with_emoticons("hello world"), std::borrow::Cow::Borrowed("hello world")));
        assert!(matches!(plain_text_with_emoticons("not:)standalone"), std::borrow::Cow::Borrowed("not:)standalone")));
        for &(k, v) in EMOTICONS {
            assert_eq!(emoticon(k), Some(v), "emoticon {k} must match");
            assert!(!has_markup_spans(k, &[], &[]), "emoticon {k} must not need markup");
            assert!(!has_markup_spans(&format!("hi {k} bye"), &[], &[]), "sentence with {k} must not need markup");
            assert_eq!(plain_text_with_emoticons(k).as_ref(), v);
            assert_eq!(plain_text_with_emoticons(&format!("hi {k} bye")).as_ref(), format!("hi {v} bye"));
        }
        let m = [Mention { id: "1".into(), o: 0, l: 4 }];
        assert!(has_markup_spans("@Ann hi", &m, &[]));
        let fx = [Effect { o: 0, l: 2, emoji: "🎉".into() }];
        assert!(has_markup_spans("hi", &[], &fx));
    }
}
