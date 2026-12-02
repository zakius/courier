package main

import (
	"database/sql"
	"encoding/json"
	"fmt"
	"strconv"
	"strings"
	"sync/atomic"
	"unicode/utf16"
)

// Thread keys are canonical: a Lightspeed thread that Meta migrated to E2EE
// ("hybrid" thread) is stored under its WhatsApp-side key, see hybrid table.
const schema = `
CREATE TABLE IF NOT EXISTS threads (
	key INTEGER PRIMARY KEY,
	name TEXT NOT NULL DEFAULT '',
	type INTEGER NOT NULL DEFAULT 0,
	snippet TEXT NOT NULL DEFAULT '',
	last_activity INTEGER NOT NULL DEFAULT 0,
	last_read INTEGER NOT NULL DEFAULT 0,
	picture TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS hybrid (
	fb_key INTEGER PRIMARY KEY,
	wa_key INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS contacts (
	id INTEGER PRIMARY KEY,
	name TEXT NOT NULL DEFAULT '',
	picture TEXT NOT NULL DEFAULT ''
);
CREATE TABLE IF NOT EXISTS messages (
	id TEXT PRIMARY KEY,
	thread_key INTEGER NOT NULL,
	sender INTEGER NOT NULL,
	ts INTEGER NOT NULL,
	text TEXT NOT NULL DEFAULT '',
	e2ee INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS messages_thread_ts ON messages(thread_key, ts);
CREATE TABLE IF NOT EXISTS reactions (
	message_id TEXT NOT NULL,
	actor INTEGER NOT NULL,
	emoji TEXT NOT NULL,
	PRIMARY KEY (message_id, actor)
);
-- per-thread paging state for history that lives on Meta's side
CREATE TABLE IF NOT EXISTS history (
	thread_key INTEGER PRIMARY KEY,
	e2ee_before INTEGER NOT NULL DEFAULT 0,
	e2ee_done INTEGER NOT NULL DEFAULT 0,
	ls_done INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS participants (
	thread_key INTEGER NOT NULL,
	contact_id INTEGER NOT NULL,
	PRIMARY KEY (thread_key, contact_id)
);
CREATE TABLE IF NOT EXISTS kv (
	key TEXT PRIMARY KEY,
	value TEXT NOT NULL
);
`

// Migrations run once each, in order; PRAGMA user_version counts how many
// have been applied. Append only.
var migrations = []string{
	`ALTER TABLE messages ADD COLUMN media TEXT NOT NULL DEFAULT '[]'`,
	`ALTER TABLE messages ADD COLUMN reply_to TEXT NOT NULL DEFAULT ''`,
	`ALTER TABLE messages ADD COLUMN reply_text TEXT NOT NULL DEFAULT ''`, // Meta's snippet, for when the original isn't stored
	`ALTER TABLE messages ADD COLUMN otid TEXT NOT NULL DEFAULT ''`,       // client-generated id, matches optimistic sends
	// Messages stored before replies/attachments were parsed lack them. All of
	// them can be fetched again (Lightspeed history, the E2EE archive), so drop
	// them and let paging re-sync. Reactions are kept; they're keyed by id.
	`DELETE FROM messages; DELETE FROM history`,
	`ALTER TABLE threads ADD COLUMN emoji TEXT NOT NULL DEFAULT ''`, // the thread's quick reaction; '' means 👍
	// re-sync once more so stored messages pick up link previews
	`DELETE FROM messages; DELETE FROM history`,
	`ALTER TABLE participants ADD COLUMN nickname TEXT NOT NULL DEFAULT ''`, // per-chat name, '' = none
	`ALTER TABLE messages ADD COLUMN mentions TEXT NOT NULL DEFAULT '[]'`,
	// re-sync so stored messages pick up mentions (E2EE ones showed raw @<id> placeholders)
	`DELETE FROM messages; DELETE FROM history`,
	`ALTER TABLE messages ADD COLUMN effects TEXT NOT NULL DEFAULT '[]'`,
	// word effects only exist on E2EE messages; re-fetch just those from the archive
	`DELETE FROM messages WHERE e2ee=1; UPDATE history SET e2ee_before=0, e2ee_done=0`,
	`ALTER TABLE participants ADD COLUMN read_ts INTEGER NOT NULL DEFAULT 0`, // how far they've read
	`CREATE INDEX messages_thread_sender ON messages(thread_key, sender)`,    // member lists, per thread change
}

type Thread struct {
	Key          int64  `json:"key,string"`
	Name         string `json:"name"`
	Type         int64  `json:"type"`
	Snippet      string `json:"snippet"`
	LastActivity int64  `json:"lastActivity"`
	LastRead     int64  `json:"lastRead"`
	Picture      string `json:"picture"`
	Emoji        string `json:"emoji,omitempty"`
	// for groups without their own name/picture: what Messenger composes them from
	Members    []string `json:"members,omitempty"` // first names, excluding us
	MemberPics []string `json:"memberPics,omitempty"`
	Readers    []Reader `json:"readers,omitempty"` // how far others have read
}

type Reader struct {
	ID      int64  `json:"id,string"`
	Name    string `json:"name"`
	Picture string `json:"picture,omitempty"`
	TS      int64  `json:"ts"`
}

// Media is an attachment. Exactly one of URL (Lightspeed CDN) or WA (an
// encoded WAMediaTransport, decrypted on download) is set.
type Media struct {
	Kind   string `json:"kind"` // image | video | audio | sticker | file | link
	Mime   string `json:"mime"`
	Name   string `json:"name,omitempty"`
	W      int    `json:"w,omitempty"`
	H      int    `json:"h,omitempty"`
	URL    string `json:"url,omitempty"`
	WA     []byte `json:"wa,omitempty"`
	WAType string `json:"waType,omitempty"`
	// ReceiverFetch identifies Messenger stickers that are looked up by id
	// instead of carrying a download path.
	ReceiverFetch string `json:"receiverFetch,omitempty"`
	// link previews Meta generated; the image (if any) is URL/WA as above
	Title string `json:"title,omitempty"`
	Desc  string `json:"desc,omitempty"`
	Href  string `json:"href,omitempty"`
	// web is a file a sender's link points at, fetched through webClient;
	// never stored
	web bool
}

type Reaction struct {
	Actor int64  `json:"actor,string"`
	Emoji string `json:"emoji"`
}

// ReplyPreview is the quoted message shown above a reply.
type ReplyPreview struct {
	ID         string `json:"id"`
	Sender     int64  `json:"sender,string,omitempty"`
	SenderName string `json:"senderName,omitempty"`
	Text       string `json:"text"`
}

type Message struct {
	ID         string        `json:"id"`
	Otid       string        `json:"otid,omitempty"`
	ThreadKey  int64         `json:"threadKey,string"`
	Sender     int64         `json:"sender,string"`
	SenderName string        `json:"senderName"`
	SenderPic  string        `json:"senderPic,omitempty"`
	ReplyTo    string        `json:"-"`
	ReplyText  string        `json:"-"`
	Reply      *ReplyPreview `json:"reply,omitempty"`
	TS         int64         `json:"ts"`
	Text       string        `json:"text"`
	E2EE       bool          `json:"e2ee"`
	Media      []Media       `json:"media"`
	Mentions   []Mention     `json:"mentions,omitempty"`
	Effects    []Effect      `json:"effects,omitempty"`
	Reactions  []Reaction    `json:"reactions"`
}

// Effect is a word effect: the word at Offset/Length (UTF-16) rains Emoji.
type Effect struct {
	Offset int    `json:"o"`
	Length int    `json:"l"`
	Emoji  string `json:"emoji"`
}

// Mention marks a tagged person in Text. Offset and Length count UTF-16 code
// units, as Meta's do (and as JavaScript strings index).
type Mention struct {
	ID     int64 `json:"id,string"`
	Offset int   `json:"o"`
	Length int   `json:"l"`
}

type Store struct {
	db *sql.DB
	me atomic.Int64 // 0 until the account is known
}

func openStore(db *sql.DB, me int64) (*Store, error) {
	if _, err := db.Exec(schema); err != nil {
		return nil, err
	}
	var version int
	if err := db.QueryRow(`PRAGMA user_version`).Scan(&version); err != nil {
		return nil, err
	}
	for i := version; i < len(migrations); i++ {
		// databases from before versioning already have some columns
		if _, err := db.Exec(migrations[i]); err != nil && !strings.Contains(err.Error(), "duplicate column") {
			return nil, fmt.Errorf("migration %d: %w", i, err)
		}
		if _, err := db.Exec(fmt.Sprintf(`PRAGMA user_version = %d`, i+1)); err != nil {
			return nil, err
		}
	}
	s := &Store{db: db}
	s.me.Store(me)
	return s, nil
}

func (s *Store) canonical(key int64) int64 {
	var wa int64
	if s.db.QueryRow(`SELECT wa_key FROM hybrid WHERE fb_key=?`, key).Scan(&wa) == nil {
		return wa
	}
	return key
}

// predecessor is the pre-E2EE Lightspeed thread of an E2EE thread, if any.
func (s *Store) predecessor(key int64) int64 {
	var fb int64
	s.db.QueryRow(`SELECT fb_key FROM hybrid WHERE wa_key=?`, key).Scan(&fb)
	return fb
}

func (s *Store) setHybrid(fbKey, waKey int64) error {
	if fbKey == waKey || fbKey == 0 || waKey == 0 {
		return nil
	}
	// the old Lightspeed thread lives on as the E2EE one
	_, err := s.db.Exec(`INSERT OR REPLACE INTO hybrid VALUES (?,?);
		UPDATE OR IGNORE messages SET thread_key=? WHERE thread_key=?;
		DELETE FROM threads WHERE key=?`, fbKey, waKey, waKey, fbKey, fbKey)
	return err
}

// upsertThread keeps existing non-empty fields when the update carries blanks,
// because partial thread rows (e.g. from E2EE sync) often omit name/picture.
func (s *Store) upsertThread(t Thread) error {
	_, err := s.db.Exec(`INSERT INTO threads (key,name,type,snippet,last_activity,last_read,picture,emoji) VALUES (?,?,?,?,?,?,?,?)
		ON CONFLICT(key) DO UPDATE SET
			name=CASE WHEN excluded.name!='' THEN excluded.name ELSE name END,
			type=CASE WHEN type IN (15,16) OR excluded.type=0 THEN type ELSE excluded.type END, -- once E2EE, always E2EE: a stale Lightspeed row must not reroute sends
			snippet=CASE WHEN excluded.last_activity>=last_activity AND excluded.snippet!='' THEN excluded.snippet ELSE snippet END,
			last_activity=max(last_activity, excluded.last_activity),
			last_read=max(last_read, excluded.last_read),
			picture=CASE WHEN excluded.picture!='' THEN excluded.picture ELSE picture END,
			emoji=CASE WHEN excluded.emoji!='' THEN excluded.emoji ELSE emoji END`,
		t.Key, t.Name, t.Type, t.Snippet, t.LastActivity, t.LastRead, t.Picture, t.Emoji)
	return err
}

func (s *Store) upsertContact(id int64, name, picture string) error {
	_, err := s.db.Exec(`INSERT INTO contacts VALUES (?,?,?) ON CONFLICT(id) DO UPDATE SET
		name=CASE WHEN excluded.name!='' THEN excluded.name ELSE name END,
		picture=CASE WHEN excluded.picture!='' THEN excluded.picture ELSE picture END`, id, name, picture)
	return err
}

// addMessage inserts or updates a message; it returns false if nothing changed.
func (s *Store) addMessage(m Message) (bool, error) {
	media, mentions, effects := []byte("[]"), []byte("[]"), []byte("[]")
	if len(m.Media) > 0 {
		media, _ = json.Marshal(m.Media)
	}
	if len(m.Mentions) > 0 {
		mentions, _ = json.Marshal(m.Mentions)
	}
	if len(m.Effects) > 0 {
		effects, _ = json.Marshal(m.Effects)
	}
	// Lightspeed re-signs CDN links on every fetch. A message whose only change
	// is a fresher link gets it stored quietly instead of counting as changed,
	// or every chat refresh would rewrite and re-render all its media.
	var oldText, oldMedia, oldReply string
	if s.db.QueryRow(`SELECT text, media, reply_to FROM messages WHERE id=?`, m.ID).Scan(&oldText, &oldMedia, &oldReply) == nil {
		var old []Media
		json.Unmarshal([]byte(oldMedia), &old)
		if oldText == m.Text && mediaIdentity(old) == mediaIdentity(m.Media) && (m.ReplyTo == "" || m.ReplyTo == oldReply) {
			if oldMedia != string(media) {
				_, err := s.db.Exec(`UPDATE messages SET media=? WHERE id=?`, string(media), m.ID)
				return false, err
			}
			return false, nil
		}
	}
	res, err := s.db.Exec(`INSERT INTO messages (id,thread_key,sender,ts,text,e2ee,media,reply_to,reply_text,otid,mentions,effects) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
		ON CONFLICT(id) DO UPDATE SET text=excluded.text, media=excluded.media, mentions=excluded.mentions, effects=excluded.effects,
			reply_to=CASE WHEN excluded.reply_to!='' THEN excluded.reply_to ELSE reply_to END,
			reply_text=CASE WHEN excluded.reply_text!='' THEN excluded.reply_text ELSE reply_text END
		WHERE text!=excluded.text OR media!=excluded.media OR (excluded.reply_to!='' AND reply_to!=excluded.reply_to)`,
		m.ID, m.ThreadKey, m.Sender, m.TS, m.Text, m.E2EE, string(media), m.ReplyTo, m.ReplyText, m.Otid, string(mentions), string(effects))
	if err != nil {
		return false, err
	}
	n, _ := res.RowsAffected()
	if n > 0 {
		snippet := m.Text
		if snippet == "" && len(m.Media) > 0 {
			snippet = "[" + m.Media[0].Kind + "]"
		}
		// bump the thread so it sorts correctly even when no thread row update came with the message
		_, err = s.db.Exec(`INSERT INTO threads (key,snippet,last_activity) VALUES (?,?,?)
			ON CONFLICT(key) DO UPDATE SET snippet=excluded.snippet, last_activity=excluded.last_activity
			WHERE excluded.last_activity>=last_activity`, m.ThreadKey, snippet, m.TS)
	}
	return n > 0, err
}

// mediaIdentity is the attachments minus their (expiring) CDN links.
func mediaIdentity(ms []Media) string {
	c := make([]Media, len(ms))
	for i, m := range ms {
		m.URL = ""
		c[i] = m
	}
	b, _ := json.Marshal(c)
	return string(b)
}

// editMessage replaces a message's text; sender 0 skips the author check.
// Effects are dropped: their offsets point into the old text.
func (s *Store) editMessage(id string, sender int64, text string, mentions []Mention) (Message, bool) {
	mj, _ := json.Marshal(mentions)
	res, err := s.db.Exec(`UPDATE messages SET text=?1, mentions=?2, effects='[]' WHERE id=?3 AND (?4=0 OR sender=?4) AND text!=?1`, text, string(mj), id, sender)
	if err != nil {
		return Message{}, false
	}
	if n, _ := res.RowsAffected(); n == 0 {
		return Message{}, false
	}
	return s.message(id)
}

// setReaction reports whether anything changed; history pages repeat
// reactions we already have.
func (s *Store) setReaction(msgID string, actor int64, emoji string) (bool, error) {
	var res sql.Result
	var err error
	if emoji == "" {
		res, err = s.db.Exec(`DELETE FROM reactions WHERE message_id=? AND actor=?`, msgID, actor)
	} else {
		res, err = s.db.Exec(`INSERT INTO reactions VALUES (?,?,?)
			ON CONFLICT(message_id, actor) DO UPDATE SET emoji=excluded.emoji WHERE emoji!=excluded.emoji`, msgID, actor, emoji)
	}
	if err != nil {
		return false, err
	}
	n, _ := res.RowsAffected()
	return n > 0, nil
}

// setLastRead moves the read watermark forward; it reports whether it moved.
func (s *Store) setLastRead(key, ts int64) bool {
	res, err := s.db.Exec(`UPDATE threads SET last_read=? WHERE key=? AND last_read<?`, ts, key, ts)
	if err != nil {
		return false
	}
	n, _ := res.RowsAffected()
	return n > 0
}

// unreadFrom lists messages from others after the read watermark.
func (s *Store) unreadFrom(key int64) ([]Message, error) {
	return s.scanMessages(s.db.Query(messageSelect+` WHERE m.thread_key=? AND m.sender!=?
		AND m.ts > (SELECT last_read FROM threads WHERE key=?) ORDER BY m.ts`, key, s.me.Load(), key))
}

// hasOtid says whether a message sent with this client id is stored.
func (s *Store) hasOtid(key, otid int64) bool {
	var one int
	return s.db.QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND otid=?`, key, strconv.FormatInt(otid, 10)).Scan(&one) == nil
}

func (s *Store) threadType(key int64) int64 {
	var t int64
	s.db.QueryRow(`SELECT type FROM threads WHERE key=?`, key).Scan(&t)
	return t
}

func (s *Store) contactName(id int64) string {
	var n string
	s.db.QueryRow(`SELECT name FROM contacts WHERE id=?`, id).Scan(&n)
	return n
}

// Meta only sends member lists for recently synced groups, so people who
// posted in the thread stand in for the rest.
const memberIDs = `(SELECT contact_id AS id FROM participants WHERE thread_key=t.key
	UNION SELECT sender FROM messages WHERE thread_key=t.key) p`

// 1:1 threads usually have no name; the thread key is the other user's id.
// Groups without a name get up to four members (first names, then pictures,
// joined by newlines; names can't contain one) for the UI to compose from.
const threadSelect = `SELECT t.key, CASE WHEN t.name!='' THEN t.name
		ELSE coalesce(nullif((SELECT nickname FROM participants WHERE thread_key=t.key AND contact_id=t.key),''), c.name, '') END,
	t.type, t.snippet, t.last_activity,
	-- Unread means a message from someone else after your read mark. Meta's activity
	-- time can be up to a second past the newest stored message (encrypted messages
	-- carry whole seconds), so it only counts when it's further ahead: activity
	-- that isn't stored (yet).
	CASE WHEN EXISTS (SELECT 1 FROM messages WHERE thread_key=t.key AND ts >= t.last_activity - 1000)
			AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_key=t.key AND ts > t.last_read AND sender!=?1)
		THEN max(t.last_read, t.last_activity) ELSE t.last_read END,
	CASE WHEN t.picture!='' THEN t.picture ELSE coalesce(c.picture,'') END, t.emoji,
	coalesce((SELECT group_concat(substr(pc.name, 1, instr(pc.name||' ', ' ')-1), char(10))
		FROM (SELECT cc.name FROM ` + memberIDs + ` JOIN contacts cc ON cc.id=p.id
			WHERE p.id!=?1 AND cc.name!='' ORDER BY cc.name LIMIT 4) pc), ''),
	coalesce((SELECT group_concat(pp.picture, char(10))
		FROM (SELECT cc.picture FROM ` + memberIDs + ` JOIN contacts cc ON cc.id=p.id
			WHERE p.id!=?1 AND cc.picture!='' ORDER BY cc.name LIMIT 2) pp), '')
	FROM threads t LEFT JOIN contacts c ON c.id=t.key`

func scanThreads(rows *sql.Rows, err error) ([]Thread, error) {
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []Thread{}
	split := func(s string) []string {
		if s == "" {
			return nil
		}
		return strings.Split(s, "\n")
	}
	for rows.Next() {
		var t Thread
		var members, pics string
		if err := rows.Scan(&t.Key, &t.Name, &t.Type, &t.Snippet, &t.LastActivity, &t.LastRead, &t.Picture, &t.Emoji, &members, &pics); err != nil {
			return nil, err
		}
		t.Members, t.MemberPics = split(members), split(pics)
		out = append(out, t)
	}
	return out, rows.Err()
}

func (s *Store) threads() ([]Thread, error) {
	ts, err := scanThreads(s.db.Query(threadSelect+` ORDER BY t.last_activity DESC`, s.me.Load()))
	if err != nil {
		return nil, err
	}
	readers := s.readers(0)
	for i := range ts {
		ts[i].Readers = readers[ts[i].Key]
	}
	return ts, nil
}

// readers returns read positions by thread, for one thread or (key 0) all.
func (s *Store) readers(key int64) map[int64][]Reader {
	rows, err := s.db.Query(`SELECT p.thread_key, p.contact_id, coalesce(nullif(p.nickname,''), c.name, ''), coalesce(c.picture,''), p.read_ts
		FROM participants p LEFT JOIN contacts c ON c.id=p.contact_id
		WHERE p.read_ts>0 AND p.contact_id!=? AND (?=0 OR p.thread_key=?) ORDER BY p.read_ts`, s.me.Load(), key, key)
	out := map[int64][]Reader{}
	if err != nil {
		return out
	}
	defer rows.Close()
	for rows.Next() {
		var k int64
		var r Reader
		if rows.Scan(&k, &r.ID, &r.Name, &r.Picture, &r.TS) == nil {
			out[k] = append(out[k], r)
		}
	}
	return out
}

func (s *Store) addParticipant(thread, contact int64, nickname string, readTS int64) error {
	_, err := s.db.Exec(`INSERT INTO participants (thread_key,contact_id,nickname,read_ts) VALUES (?,?,?,?)
		ON CONFLICT(thread_key, contact_id) DO UPDATE SET nickname=excluded.nickname, read_ts=max(read_ts, excluded.read_ts)`,
		thread, contact, nickname, readTS)
	return err
}

// setReadMark moves someone's read position forward; it reports whether it moved.
func (s *Store) setReadMark(thread, contact, ts int64) bool {
	res, err := s.db.Exec(`INSERT INTO participants (thread_key,contact_id,read_ts) VALUES (?,?,?)
		ON CONFLICT(thread_key, contact_id) DO UPDATE SET read_ts=excluded.read_ts WHERE excluded.read_ts>read_ts`, thread, contact, ts)
	if err != nil {
		return false
	}
	n, _ := res.RowsAffected()
	return n > 0
}

func (s *Store) removeParticipant(thread, contact int64) error {
	_, err := s.db.Exec(`DELETE FROM participants WHERE thread_key=? AND contact_id=?`, thread, contact)
	return err
}

// thread is one chat's list entry; sql.ErrNoRows if the chat isn't stored.
func (s *Store) thread(key int64) (Thread, error) {
	ts, err := scanThreads(s.db.Query(threadSelect+` WHERE t.key=?2`, s.me.Load(), key))
	if err == nil && len(ts) == 0 {
		err = sql.ErrNoRows
	}
	if err != nil {
		return Thread{Key: key}, err
	}
	ts[0].Readers = s.readers(key)[key]
	return ts[0], nil
}

// Names are the chat's nickname for the person if one is set.
const messageSelect = `SELECT m.id, m.thread_key, m.sender, coalesce(nullif(pn.nickname,''), c.name, ''), m.ts, m.text, m.e2ee, m.media,
		m.otid, coalesce(c.picture,''), m.reply_to, m.reply_text,
		coalesce(q.sender,0), coalesce(nullif(qn.nickname,''), qc.name, ''), coalesce(q.text,''), coalesce(json_extract(q.media,'$[0].kind'),''), m.mentions, m.effects
	FROM messages m LEFT JOIN contacts c ON c.id=m.sender
	LEFT JOIN participants pn ON pn.thread_key=m.thread_key AND pn.contact_id=m.sender
	LEFT JOIN messages q ON m.reply_to!='' AND q.id=m.reply_to LEFT JOIN contacts qc ON qc.id=q.sender
	LEFT JOIN participants qn ON qn.thread_key=q.thread_key AND qn.contact_id=q.sender`

func (s *Store) scanMessages(rows *sql.Rows, err error) ([]Message, error) {
	if err != nil {
		return nil, err
	}
	out := []Message{}
	byID := map[string]int{}
	for rows.Next() {
		var m Message
		var media, qText, qKind, mentions, effects string
		var q ReplyPreview
		if err := rows.Scan(&m.ID, &m.ThreadKey, &m.Sender, &m.SenderName, &m.TS, &m.Text, &m.E2EE, &media,
			&m.Otid, &m.SenderPic, &m.ReplyTo, &m.ReplyText, &q.Sender, &q.SenderName, &qText, &qKind, &mentions, &effects); err != nil {
			rows.Close()
			return nil, err
		}
		json.Unmarshal([]byte(media), &m.Media)
		json.Unmarshal([]byte(mentions), &m.Mentions)
		json.Unmarshal([]byte(effects), &m.Effects)
		if m.ReplyTo != "" {
			q.ID, q.Text = m.ReplyTo, qText
			if q.Text == "" && qKind != "" {
				q.Text = "[" + qKind + "]"
			}
			if q.Sender == 0 { // original not stored (yet)
				q.Text = m.ReplyText
			}
			m.Reply = &q
		}
		m.Reactions = []Reaction{}
		byID[m.ID] = len(out)
		out = append(out, m)
	}
	rows.Close()
	if err := rows.Err(); err != nil || len(out) == 0 {
		return out, err
	}
	ids := make([]any, 0, len(out))
	for _, m := range out {
		ids = append(ids, m.ID)
	}
	rr, err := s.db.Query(`SELECT message_id, actor, emoji FROM reactions WHERE message_id IN (?`+strings.Repeat(",?", len(ids)-1)+`)`, ids...)
	if err != nil {
		return nil, err
	}
	defer rr.Close()
	for rr.Next() {
		var id string
		var r Reaction
		if err := rr.Scan(&id, &r.Actor, &r.Emoji); err != nil {
			return nil, err
		}
		m := &out[byID[id]]
		m.Reactions = append(m.Reactions, r)
	}
	return out, rr.Err()
}

// messages pages backwards from (before, beforeID). E2EE timestamps have
// one-second resolution, so ts alone isn't a cursor: a page boundary inside
// one second would skip the rest of it. id breaks the tie, the same way the
// UI orders them.
func (s *Store) messages(key, before int64, beforeID string, limit int) ([]Message, error) {
	return s.scanMessages(s.db.Query(`SELECT * FROM (`+messageSelect+`
		WHERE m.thread_key=? AND (m.ts, m.id) < (?, ?) ORDER BY m.ts DESC, m.id DESC LIMIT ?) ORDER BY ts, id`, key, before, beforeID, limit))
}

func (s *Store) message(id string) (Message, bool) {
	ms, err := s.scanMessages(s.db.Query(messageSelect+` WHERE m.id=?`, id))
	if err != nil || len(ms) == 0 {
		return Message{}, false
	}
	return ms[0], true
}

// oldestLSMessage is the paging anchor for Lightspeed history.
func (s *Store) oldestLSMessage(key int64) (id string, ts int64) {
	s.db.QueryRow(`SELECT id, ts FROM messages WHERE thread_key=? AND e2ee=0 ORDER BY ts LIMIT 1`, key).Scan(&id, &ts)
	return
}

func (s *Store) hasMessage(id string) bool {
	var one int
	return s.db.QueryRow(`SELECT 1 FROM messages WHERE id=?`, id).Scan(&one) == nil
}

// hasLSBefore reports whether a thread has a Lightspeed message older than ts.
func (s *Store) hasLSBefore(key, ts int64) bool {
	var one int
	return s.db.QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND e2ee=0 AND ts<? LIMIT 1`, key, ts).Scan(&one) == nil
}

func (s *Store) newestLS() int64 {
	var ts int64
	s.db.QueryRow(`SELECT COALESCE(MAX(ts),0) FROM messages WHERE e2ee=0`).Scan(&ts)
	return ts
}

type historyState struct {
	E2EEBefore int64
	E2EEDone   bool
	LSDone     bool
}

func (s *Store) history(key int64) (h historyState) {
	s.db.QueryRow(`SELECT e2ee_before, e2ee_done, ls_done FROM history WHERE thread_key=?`, key).Scan(&h.E2EEBefore, &h.E2EEDone, &h.LSDone)
	return
}

func (s *Store) setHistory(key int64, h historyState) error {
	_, err := s.db.Exec(`INSERT OR REPLACE INTO history VALUES (?,?,?,?)`, key, h.E2EEBefore, h.E2EEDone, h.LSDone)
	return err
}

func (s *Store) markLSDone(key int64) error {
	_, err := s.db.Exec(`INSERT INTO history (thread_key, ls_done) VALUES (?,1) ON CONFLICT(thread_key) DO UPDATE SET ls_done=1`, key)
	return err
}

func (s *Store) getJSON(key string, v any) bool {
	var raw string
	if s.db.QueryRow(`SELECT value FROM kv WHERE key=?`, key).Scan(&raw) != nil {
		return false
	}
	return json.Unmarshal([]byte(raw), v) == nil
}

func (s *Store) setJSON(key string, v any) error {
	raw, err := json.Marshal(v)
	if err != nil {
		return err
	}
	_, err = s.db.Exec(`INSERT OR REPLACE INTO kv VALUES (?,?)`, key, string(raw))
	return err
}

// Member is someone who can be tagged in a chat.
type Member struct {
	ID       int64  `json:"id,string"`
	Name     string `json:"name"` // nickname if set
	FullName string `json:"fullName"`
	Picture  string `json:"picture,omitempty"`
}

func (s *Store) members(key int64) ([]Member, error) {
	// same members as memberIDs, which only works correlated inside threadSelect
	rows, err := s.db.Query(`SELECT p.id, coalesce(nullif(pp.nickname,''), c.name), c.name, c.picture
		FROM (SELECT contact_id AS id FROM participants WHERE thread_key=?1
			UNION SELECT sender FROM messages WHERE thread_key=?1) p JOIN contacts c ON c.id=p.id
		LEFT JOIN participants pp ON pp.thread_key=?1 AND pp.contact_id=p.id
		WHERE p.id!=?2 AND c.name!='' ORDER BY 2`, key, s.me.Load())
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out := []Member{}
	for rows.Next() {
		var m Member
		if err := rows.Scan(&m.ID, &m.Name, &m.FullName, &m.Picture); err != nil {
			return nil, err
		}
		out = append(out, m)
	}
	return out, rows.Err()
}

// memberName is what a person is called in a chat: the nickname, else their name.
func (s *Store) memberName(key, id int64) string {
	var n string
	s.db.QueryRow(`SELECT coalesce(nullif(p.nickname,''), c.name, '') FROM contacts c
		LEFT JOIN participants p ON p.thread_key=? AND p.contact_id=c.id WHERE c.id=?`, key, id).Scan(&n)
	return n
}

// EffectWord is a word that has carried a word effect in a chat. Meta doesn't
// tell us a chat's effect list, but every message using one records it.
type EffectWord struct {
	Word  string `json:"word"`
	Emoji string `json:"emoji"`
}

func (s *Store) effectWords(key int64) ([]EffectWord, error) {
	rows, err := s.db.Query(`SELECT text, effects FROM messages WHERE thread_key=? AND effects!='[]' ORDER BY ts DESC`, key)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out, seen := []EffectWord{}, map[string]bool{}
	for rows.Next() {
		var text, raw string
		var fx []Effect
		if rows.Scan(&text, &raw) != nil || json.Unmarshal([]byte(raw), &fx) != nil {
			continue
		}
		u := utf16.Encode([]rune(text))
		for _, e := range fx {
			if e.Offset < 0 || e.Offset+e.Length > len(u) {
				continue
			}
			word := string(utf16.Decode(u[e.Offset : e.Offset+e.Length]))
			if k := strings.ToLower(word); !seen[k] { // newest use wins
				seen[k] = true
				out = append(out, EffectWord{word, e.Emoji})
			}
		}
	}
	return out, rows.Err()
}
