// What the core sends, and the open chat's message list.
use serde::{Deserialize, Serialize};

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Thread {
    pub key: String,
    #[serde(default, rename = "type")]
    pub kind: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub last_activity: i64,
    #[serde(default)]
    pub last_read: i64,
    #[serde(default)]
    pub picture: String,
    #[serde(default)]
    pub members: Option<Vec<String>>,
    #[serde(default)]
    pub member_pics: Option<Vec<String>>,
    // the chat's quick reaction emoji (sent by an empty Send)
    #[serde(default)]
    pub emoji: String,
    // how far each member has read
    #[serde(default)]
    pub readers: Vec<Reader>,
}

impl Thread {
    pub fn label(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        match &self.members {
            Some(m) if !m.is_empty() => m.join(", "),
            _ => self.key.clone(),
        }
    }
    pub fn pic(&self) -> String {
        if !self.picture.is_empty() {
            return self.picture.clone();
        }
        self.member_pics.as_ref().and_then(|p| p.first().cloned()).unwrap_or_default()
    }
    // 1 = one-to-one, 15 = encrypted one-to-one
    pub fn is_group(&self) -> bool {
        self.kind != 1 && self.kind != 15
    }
    pub fn is_e2ee(&self) -> bool {
        self.kind == 15 || self.kind == 16
    }
}

#[derive(Deserialize, Clone)]
pub struct Reader {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub picture: String,
    #[serde(default)]
    pub ts: i64,
}

// A link's inline preview from the core: an X post, or a page's preview tags.
#[derive(Deserialize, Clone, Debug, Default)]
pub struct Embed {
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub images: Vec<EmbedMedia>,
    #[serde(default)]
    pub video: Option<EmbedMedia>,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct EmbedMedia {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub thumb: String,
    #[serde(default)]
    pub w: i32,
    #[serde(default)]
    pub h: i32,
    #[serde(default, rename = "loop")]
    pub looping: bool,
}

#[derive(Deserialize, Clone, Debug, Default)]
pub struct Media {
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub w: i32,
    #[serde(default)]
    pub h: i32,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub href: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub desc: String,
    // a link preview has an image when either source is set
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub wa: String,
}

#[derive(Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Reaction {
    #[serde(default)]
    pub actor: String,
    pub emoji: String,
}

// Returns `me`'s current reaction emoji on a message, if any.
pub fn my_reaction<'a>(reactions: &'a [Reaction], me: &str) -> Option<&'a str> {
    reactions.iter().find(|r| r.actor == me).map(|r| r.emoji.as_str())
}

// Sets or removes `me`'s reaction in place, leaving other actors untouched.
pub fn set_my_reaction(reactions: &mut Vec<Reaction>, me: &str, emoji: &str) {
    if emoji.is_empty() {
        reactions.retain(|r| r.actor != me);
    } else if let Some(existing) = reactions.iter_mut().find(|r| r.actor == me) {
        existing.emoji.clear();
        existing.emoji.push_str(emoji);
    } else {
        reactions.push(Reaction { actor: me.to_string(), emoji: emoji.to_string() });
    }
}

// An @mention: offsets into the text in UTF-16 units, as Meta counts them.
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Mention {
    #[serde(default)]
    pub id: String,
    pub o: usize,
    pub l: usize,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Member {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub full_name: String,
    #[serde(default)]
    pub picture: String,
}

// A word effect: emoji that rain when the word is clicked (UTF-16 offsets).
#[derive(Deserialize, Serialize, Clone, Debug)]
pub struct Effect {
    pub o: usize,
    pub l: usize,
    pub emoji: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Reply {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub sender: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub text: String,
}

#[derive(Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    pub id: String,
    #[serde(default)]
    pub otid: String,
    #[serde(skip)]
    pub state: Pending,
    pub thread_key: String,
    pub sender: String,
    #[serde(default)]
    pub sender_name: String,
    #[serde(default)]
    pub sender_pic: String,
    pub ts: i64,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub media: Vec<Media>,
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    #[serde(default)]
    pub mentions: Vec<Mention>,
    #[serde(default)]
    pub effects: Vec<Effect>,
    pub reply: Option<Reply>,
    // a pending send's attachments, kept for a retry
    #[serde(skip)]
    pub files: Vec<std::path::PathBuf>,
}

// A message we sent that the core hasn't echoed back yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Pending {
    #[default]
    No,
    Sending,
    Sent, // Meta took it; its own copy, with the real id, can follow seconds later
    Failed,
}

#[derive(Deserialize)]
pub struct Event {
    #[serde(rename = "type")]
    pub kind: String,
    pub message: Option<Message>,
    pub thread: Option<Thread>,
    pub status: Option<String>,
    pub login: Option<serde_json::Value>, // the session ended: the login to run
}

// A word that carries a word effect in a chat.
#[derive(Deserialize, Clone)]
pub struct FxWord {
    pub word: String,
    pub emoji: String,
}

// Merges messages into a chat's list: same id replaces, an echo replaces its
// pending bubble (matched by otid), and (ts, id) order is kept.
pub fn merge_into<T: std::borrow::Borrow<Message> + From<Message>>(ms: &mut Vec<T>, list: Vec<Message>) {
    if list.is_empty() {
        return;
    }
    // Fast path for loading a fresh sorted page of stored messages.
    if ms.is_empty()
        && list.iter().all(|m| m.state == Pending::No)
        && list.windows(2).all(|w| (w[0].ts, &w[0].id) < (w[1].ts, &w[1].id))
    {
        *ms = list.into_iter().map(T::from).collect();
        return;
    }
    if list.len() <= 8 {
        for m in list {
            ms.retain(|x| {
                let x = x.borrow();
                x.id != m.id && !(x.state != Pending::No && !m.otid.is_empty() && x.otid == m.otid)
            });
            ms.push(T::from(m));
        }
    } else {
        let has_self_dup = {
            let mut ids = std::collections::HashSet::with_capacity(list.len());
            let mut otids = std::collections::HashSet::new();
            for m in &list {
                ids.insert(m.id.as_str());
                if !m.otid.is_empty() {
                    otids.insert(m.otid.as_str());
                }
            }
            ms.retain(|x| {
                let x = x.borrow();
                !ids.contains(x.id.as_str()) && !(x.state != Pending::No && !x.otid.is_empty() && otids.contains(x.otid.as_str()))
            });
            ids.len() < list.len() || list.iter().any(|m| m.state != Pending::No && !m.otid.is_empty())
        };
        if !has_self_dup {
            ms.reserve(list.len());
            ms.extend(list.into_iter().map(T::from));
        } else {
            for m in list {
                ms.retain(|x| {
                    let x = x.borrow();
                    x.id != m.id && !(x.state != Pending::No && !m.otid.is_empty() && x.otid == m.otid)
                });
                ms.push(T::from(m));
            }
        }
    }
    if !ms.windows(2).all(|w| {
        let (a, b) = (w[0].borrow(), w[1].borrow());
        (a.ts, &a.id) <= (b.ts, &b.id)
    }) {
        ms.sort_by(|a, b| {
            let (a, b) = (a.borrow(), b.borrow());
            (a.ts, &a.id).cmp(&(b.ts, &b.id))
        });
    }
}

// The chat list's order: pinned chats first, in pin order, then the rest by
// newest activity. Gives where a chat sorts, smallest first.
pub fn list_rank(pins: &[String], t: &Thread) -> (usize, std::cmp::Reverse<i64>) {
    let pin = pins.iter().position(|k| *k == t.key).unwrap_or(usize::MAX);
    (pin, std::cmp::Reverse(t.last_activity))
}

// The pin list with a chat swapped with the next listed pin above (step -1)
// or below (+1); None if there's none. Pins of chats that aren't listed keep
// their place and are skipped, so a move always shows.
pub fn move_pin(pins: &[String], key: &str, step: isize, listed: impl Fn(&str) -> bool) -> Option<Vec<String>> {
    let i = pins.iter().position(|k| k == key)?;
    let mut j = i as isize;
    loop {
        j += step;
        if j < 0 || j as usize >= pins.len() {
            return None;
        }
        if listed(&pins[j as usize]) {
            break;
        }
    }
    let mut out = pins.to_vec();
    out.swap(i, j as usize);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(id: &str, ts: i64, otid: &str, state: Pending) -> Message {
        Message {
            id: id.into(), otid: otid.into(), state, thread_key: "1".into(), sender: "me".into(), sender_name: String::new(),
            sender_pic: String::new(), ts, text: id.into(), media: vec![], reactions: vec![], mentions: vec![], effects: vec![], reply: None,
            files: vec![],
        }
    }
    fn ids(ms: &[Message]) -> Vec<&str> {
        ms.iter().map(|m| m.id.as_str()).collect()
    }

    #[test]
    fn merge_keeps_order_and_replaces_echoes() {
        let mut ms = vec![msg("b", 20, "", Pending::No)];
        merge_into(&mut ms, vec![msg("c", 30, "", Pending::No), msg("a", 10, "", Pending::No)]);
        assert_eq!(ids(&ms), ["a", "b", "c"]);
        // same second: id breaks the tie, as the core's (ts, id) paging does
        merge_into(&mut ms, vec![msg("bb", 20, "", Pending::No)]);
        assert_eq!(ids(&ms), ["a", "b", "bb", "c"]);
        // a send's echo replaces its pending bubble, even with a different timestamp
        merge_into(&mut ms, vec![msg("pending:7", 40, "7", Pending::Sending)]);
        merge_into(&mut ms, vec![msg("mid.x", 39, "7", Pending::No)]);
        assert_eq!(ids(&ms), ["a", "b", "bb", "c", "mid.x"]);
        // so does the echo of one already shown as sent
        let mut sent = vec![msg("pending:8", 50, "8", Pending::Sent)];
        merge_into(&mut sent, vec![msg("mid.y", 49, "8", Pending::No)]);
        assert_eq!(ids(&sent), ["mid.y"]);
        // a re-sent message (reaction, edit) replaces itself in place
        let mut r = msg("b", 20, "", Pending::No);
        r.text = "edited".into();
        merge_into(&mut ms, vec![r]);
        assert_eq!(ms.len(), 5);
        assert_eq!(ms[1].text, "edited");
    }

    #[test]
    fn merge_fast_path_and_large_batch() {
        // Empty fast path with pre-sorted page into Vec<Rc<Message>>
        let mut ms: Vec<std::rc::Rc<Message>> = vec![];
        let page: Vec<Message> = (10..30).map(|i| msg(&format!("m{i:02}"), i * 1000, "", Pending::No)).collect();
        merge_into(&mut ms, page);
        assert_eq!(ms.len(), 20);
        assert_eq!(ms[0].id, "m10");
        assert_eq!(ms[19].id, "m29");

        // Prepending >8 older messages with overlap uses HashSet retain path
        let mut older: Vec<Message> = (0..12).map(|i| msg(&format!("m{i:02}"), i * 1000, "", Pending::No)).collect();
        older[10].text = "updated-m10".into();
        merge_into(&mut ms, older);
        assert_eq!(ms.len(), 30);
        assert_eq!(ms[0].id, "m00");
        assert_eq!(ms[10].id, "m10");
        assert_eq!(ms[10].text, "updated-m10");
        assert_eq!(ms[29].id, "m29");
    }

    fn thread(key: &str, last_activity: i64) -> Thread {
        Thread {
            key: key.into(), kind: 1, name: String::new(), last_activity, last_read: 0, picture: String::new(), members: None,
            member_pics: None, emoji: String::new(), readers: vec![],
        }
    }

    #[test]
    fn pinned_chats_lead_in_pin_order() {
        let pins = vec!["old".to_string(), "mid".to_string()];
        let mut list = vec![thread("new", 30), thread("mid", 20), thread("other", 25), thread("old", 10)];
        list.sort_by_key(|t| list_rank(&pins, t));
        let keys: Vec<&str> = list.iter().map(|t| t.key.as_str()).collect();
        assert_eq!(keys, ["old", "mid", "new", "other"]);
    }

    #[test]
    fn set_and_query_my_reaction() {
        let mut rs = vec![Reaction { actor: "bob".into(), emoji: "😆".into() }];
        assert_eq!(my_reaction(&rs, "me"), None);

        // Add reaction without touching other actors
        set_my_reaction(&mut rs, "me", "👍");
        assert_eq!(my_reaction(&rs, "me"), Some("👍"));
        assert_eq!(rs, vec![
            Reaction { actor: "bob".into(), emoji: "😆".into() },
            Reaction { actor: "me".into(), emoji: "👍".into() },
        ]);

        // Replace existing reaction in place
        set_my_reaction(&mut rs, "me", "❤️");
        assert_eq!(my_reaction(&rs, "me"), Some("❤️"));
        assert_eq!(rs, vec![
            Reaction { actor: "bob".into(), emoji: "😆".into() },
            Reaction { actor: "me".into(), emoji: "❤️".into() },
        ]);

        // Remove reaction with empty string, preserving others
        set_my_reaction(&mut rs, "me", "");
        assert_eq!(my_reaction(&rs, "me"), None);
        assert_eq!(rs, vec![Reaction { actor: "bob".into(), emoji: "😆".into() }]);

        // Removing again is a no-op
        set_my_reaction(&mut rs, "me", "");
        assert_eq!(rs, vec![Reaction { actor: "bob".into(), emoji: "😆".into() }]);
    }

    #[test]
    fn move_pin_skips_unlisted_pins() {
        let pins: Vec<String> = ["a", "gone", "b", "c"].map(String::from).to_vec();
        let listed = |k: &str| k != "gone";
        assert_eq!(move_pin(&pins, "b", -1, listed).unwrap(), ["b", "gone", "a", "c"]);
        assert_eq!(move_pin(&pins, "b", 1, listed).unwrap(), ["a", "gone", "c", "b"]);
        assert_eq!(move_pin(&pins, "a", -1, listed), None);
        assert_eq!(move_pin(&pins, "c", 1, listed), None);
        assert_eq!(move_pin(&pins, "x", 1, listed), None);
    }
}
