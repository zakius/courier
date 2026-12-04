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
pub fn fmt(ts: i64, f: &str) -> String {
    let Some(d) = local(ts) else { return String::new() };
    d.format(f).map(|s| s.to_string()).unwrap_or_default()
}
pub fn day_of(ts: i64) -> String {
    fmt(ts, "%F")
}
// whole days between ts's day and today; a timestamp without a date counts as long ago
fn days_ago(ts: i64) -> i64 {
    let midnight = |d: glib::DateTime| glib::DateTime::from_local(d.year(), d.month(), d.day_of_month(), 0, 0, 0.0).ok();
    let today = glib::DateTime::now_local().ok().and_then(midnight);
    let (Some(a), Some(b)) = (today, local(ts).and_then(midnight)) else { return i64::MAX };
    (a.difference(&b).as_seconds() as f64 / 86400.0).round() as i64
}
fn this_year(ts: i64) -> bool {
    let (Some(d), Ok(now)) = (local(ts), glib::DateTime::now_local()) else { return false };
    d.year() == now.year()
}
// "Today", "Yesterday", the weekday within a week, then the date
pub fn day_label(ts: i64) -> String {
    match days_ago(ts) {
        0 => "Today".into(),
        1 => "Yesterday".into(),
        n if n < 7 => fmt(ts, "%A"),
        _ if this_year(ts) => fmt(ts, "%-d %b"),
        _ => fmt(ts, "%-d %b %Y"),
    }
}
// the chat list's time: the hour today, then the day
pub fn short_when(ts: i64) -> String {
    if ts <= 0 {
        return String::new(); // no activity yet
    }
    match days_ago(ts) {
        0 => fmt(ts, "%H:%M"),
        1 => "Yesterday".into(),
        n if n < 7 => fmt(ts, "%a"),
        _ if this_year(ts) => fmt(ts, "%-d %b"),
        _ => fmt(ts, "%-d %b %Y"),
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
    EMOTICONS.iter().find(|(k, _)| *k == word).map(|(_, v)| *v)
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
    }

    #[test]
    fn links() {
        assert_eq!(linkify("see https://a.b/c."), r#"see <a href="https://a.b/c">https://a.b/c</a>."#);
        assert_eq!(linkify("(http://x.y)\nhttps://z.w/?a=1&b=2"), r#"(<a href="http://x.y">http://x.y</a>)
<a href="https://z.w/?a=1&amp;b=2">https://z.w/?a=1&amp;b=2</a>"#);
        assert_eq!(linkify("xhttps://no http:// <b>"), "xhttps://no http:// &lt;b&gt;");
        assert_eq!(linkify("(see https://w.org/Rust_(language))"), r#"(see <a href="https://w.org/Rust_(language)">https://w.org/Rust_(language)</a>)"#);
    }
}
