package main

import (
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"unicode/utf16"

	"go.mau.fi/util/variationselector"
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
-- unfilled holes between a newer contiguous run and older stored messages
CREATE TABLE IF NOT EXISTS gaps (
	thread_key INTEGER NOT NULL,
	before_ts INTEGER NOT NULL,
	before_id TEXT NOT NULL,
	e2ee INTEGER NOT NULL DEFAULT 0,
	cursor INTEGER NOT NULL DEFAULT 0,
	PRIMARY KEY (thread_key, before_ts, before_id)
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
	`ALTER TABLE threads ADD COLUMN synced_activity INTEGER NOT NULL DEFAULT 0`,
	`UPDATE threads SET synced_activity = last_activity`, // seed to avoid a refetch burst on upgrade
	`ALTER TABLE history ADD COLUMN pages INTEGER NOT NULL DEFAULT 0`,
	`CREATE INDEX IF NOT EXISTS messages_sender_ts ON messages(sender, ts)`,
	`CREATE INDEX IF NOT EXISTS messages_thread_ts_id ON messages(thread_key, ts DESC, id DESC)`,
	`CREATE INDEX IF NOT EXISTS messages_thread_effects ON messages(thread_key, ts DESC) WHERE effects != '[]'`,
	`CREATE INDEX IF NOT EXISTS threads_activity ON threads(last_activity DESC)`,
	`CREATE INDEX IF NOT EXISTS participants_read ON participants(thread_key, read_ts) WHERE read_ts > 0`,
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
	// set on live thread updates to advance synced_activity when already caught up
	syncedActivity int64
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
	// arrived on a live connection; only such a message may keep a caught-up
	// thread caught up, since a resync or a history page can skip a hole
	live bool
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
	db     *sql.DB
	readDB *sql.DB      // optional read-only WAL pool; nil falls back to db
	me     atomic.Int64 // 0 until the account is known
}

func (s *Store) rdb() *sql.DB {
	if s.readDB != nil {
		return s.readDB
	}
	return s.db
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
		tx, err := db.Begin()
		if err != nil {
			return nil, err
		}
		// databases from before versioning already have some columns
		if _, err := tx.Exec(migrations[i]); err != nil && !strings.Contains(err.Error(), "duplicate column") {
			tx.Rollback()
			return nil, fmt.Errorf("migration %d: %w", i, err)
		}
		if _, err := tx.Exec(fmt.Sprintf(`PRAGMA user_version = %d`, i+1)); err != nil {
			tx.Rollback()
			return nil, err
		}
		if err := tx.Commit(); err != nil {
			return nil, err
		}
	}
	s := &Store{db: db}
	s.me.Store(me)
	return s, nil
}

func (s *Store) canonical(key int64) int64 {
	return canonicalIn(s.rdb(), key)
}

// querier runs reads on the database or inside a transaction.
type querier interface {
	QueryRow(query string, args ...any) *sql.Row
}

func canonicalIn(q querier, key int64) int64 {
	var wa int64
	if q.QueryRow(`SELECT wa_key FROM hybrid WHERE fb_key=?`, key).Scan(&wa) == nil {
		return wa
	}
	return key
}

// predecessor is the pre-E2EE Lightspeed thread of an E2EE thread, if any.
func (s *Store) predecessor(key int64) int64 {
	var fb int64
	s.rdb().QueryRow(`SELECT fb_key FROM hybrid WHERE wa_key=?`, key).Scan(&fb)
	return fb
}

// setHybrid records that a Lightspeed thread moved to E2EE. listsChanged
// reports whether the chat was in Courier's chat lists, which then moved
// with it to the new key.
func (s *Store) setHybrid(fbKey, waKey int64) (listsChanged bool, err error) {
	if fbKey == waKey || fbKey == 0 || waKey == 0 {
		return false, nil
	}
	tx, err := s.db.Begin()
	if err != nil {
		return false, err
	}
	defer tx.Rollback()
	// the old Lightspeed thread lives on as the E2EE one
	if _, err := tx.Exec(`INSERT OR REPLACE INTO hybrid VALUES (?,?);
		UPDATE OR IGNORE messages SET thread_key=? WHERE thread_key=?;
		UPDATE OR IGNORE gaps SET thread_key=? WHERE thread_key=?;
		DELETE FROM gaps WHERE thread_key=?;
		INSERT INTO history (thread_key, e2ee_before, e2ee_done, ls_done, pages)
			SELECT ?, e2ee_before, e2ee_done, ls_done, pages FROM history WHERE thread_key=?
			ON CONFLICT(thread_key) DO UPDATE SET
				e2ee_before = CASE WHEN e2ee_before=0 THEN excluded.e2ee_before WHEN excluded.e2ee_before=0 THEN e2ee_before ELSE min(e2ee_before, excluded.e2ee_before) END,
				e2ee_done = max(e2ee_done, excluded.e2ee_done),
				ls_done = max(ls_done, excluded.ls_done),
				pages = pages + excluded.pages;
		DELETE FROM history WHERE thread_key=?;
		DELETE FROM threads WHERE key=?`,
		fbKey, waKey, waKey, fbKey, waKey, fbKey, fbKey, waKey, fbKey, fbKey, fbKey); err != nil {
		return false, err
	}
	// other code reads the lists raw from kv, so they must hold canonical keys
	for _, name := range []string{pinsKey, noBackfillKey} {
		keys, err := readKeys(tx, name)
		if err != nil {
			continue // a damaged list must not stop the chat's move; its load reports the damage
		}
		replaced := false
		for i, k := range keys {
			if k == fbKey {
				keys[i] = waKey
				replaced = true
			}
		}
		if !replaced {
			continue
		}
		if err := writeKeys(tx, name, uniqueKeys(keys)); err != nil {
			return false, err
		}
		listsChanged = true
	}
	return listsChanged, tx.Commit()
}

// upsertThread keeps existing non-empty fields when the update carries blanks,
// because partial thread rows (e.g. from E2EE sync) often omit name/picture.
func (s *Store) upsertThread(t Thread) error {
	_, err := s.db.Exec(`INSERT INTO threads (key,name,type,snippet,last_activity,last_read,picture,emoji) VALUES (?,?,?,?,?,?,?,?)
		ON CONFLICT(key) DO UPDATE SET
			name=CASE WHEN excluded.name!='' THEN excluded.name ELSE name END,
			type=CASE WHEN type IN (15,16) OR excluded.type=0 THEN type ELSE excluded.type END, -- once E2EE, always E2EE: a stale Lightspeed row must not reroute sends
			snippet=CASE WHEN excluded.last_activity>=last_activity AND excluded.snippet!='' THEN excluded.snippet ELSE snippet END,
			synced_activity=CASE WHEN synced_activity>0 AND synced_activity>=last_activity THEN max(synced_activity, ?) ELSE synced_activity END,
			last_activity=max(last_activity, excluded.last_activity),
			last_read=max(last_read, excluded.last_read),
			picture=CASE WHEN excluded.picture!='' THEN excluded.picture ELSE picture END,
			emoji=CASE WHEN excluded.emoji!='' THEN excluded.emoji ELSE emoji END`,
		t.Key, t.Name, t.Type, t.Snippet, t.LastActivity, t.LastRead, t.Picture, t.Emoji, t.syncedActivity)
	return err
}

// setThreadEmoji sets a thread's quick reaction emoji; "" is the default.
func (s *Store) setThreadEmoji(key int64, emoji string) error {
	_, err := s.db.Exec(`UPDATE threads SET emoji=? WHERE key=?`, emoji, key)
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
	// Word effects only add: one copy of a message (live or from the
	// archive) may carry them when another doesn't.
	var oldText, oldMedia, oldReply, oldEffects string
	if s.db.QueryRow(`SELECT text, media, reply_to, effects FROM messages WHERE id=?`, m.ID).Scan(&oldText, &oldMedia, &oldReply, &oldEffects) == nil {
		sameFx := len(m.Effects) == 0 || oldEffects == string(effects)
		if oldText == m.Text && (m.ReplyTo == "" || m.ReplyTo == oldReply) && sameFx {
			if oldMedia == string(media) {
				return false, nil
			}
			var old []Media
			json.Unmarshal([]byte(oldMedia), &old)
			if mediaIdentity(old) == mediaIdentity(m.Media) {
				_, err := s.db.Exec(`UPDATE messages SET media=? WHERE id=?`, string(media), m.ID)
				return false, err
			}
		}
	}
	res, err := s.db.Exec(`INSERT INTO messages (id,thread_key,sender,ts,text,e2ee,media,reply_to,reply_text,otid,mentions,effects) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)
		ON CONFLICT(id) DO UPDATE SET text=excluded.text, media=excluded.media, mentions=excluded.mentions,
			effects=CASE WHEN excluded.effects!='[]' OR text!=excluded.text THEN excluded.effects ELSE effects END,
			reply_to=CASE WHEN excluded.reply_to!='' THEN excluded.reply_to ELSE reply_to END,
			reply_text=CASE WHEN excluded.reply_text!='' THEN excluded.reply_text ELSE reply_text END
		WHERE text!=excluded.text OR media!=excluded.media OR (excluded.reply_to!='' AND reply_to!=excluded.reply_to)
			OR (excluded.effects!='[]' AND effects!=excluded.effects)`,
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
			ON CONFLICT(key) DO UPDATE SET snippet=excluded.snippet,
				synced_activity=CASE WHEN ? AND synced_activity>0 AND synced_activity>=last_activity THEN excluded.last_activity ELSE synced_activity END,
				last_activity=excluded.last_activity
			WHERE excluded.last_activity>=last_activity`, m.ThreadKey, snippet, m.TS, m.live)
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

type receiptMessage struct {
	ID         string
	Sender, TS int64
	E2EE       bool
}

// Read receipts only need the sender, protocol, message ID and watermark.
func (s *Store) unreadFrom(key, through int64) ([]receiptMessage, error) {
	rows, err := s.rdb().Query(`SELECT id,sender,ts,e2ee FROM messages WHERE thread_key=?1 AND sender!=?2
		AND ts > (SELECT last_read FROM threads WHERE key=?1) AND ts <= ?3 ORDER BY ts`, key, s.me.Load(), through)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var unread []receiptMessage
	for rows.Next() {
		var m receiptMessage
		if err := rows.Scan(&m.ID, &m.Sender, &m.TS, &m.E2EE); err != nil {
			return nil, err
		}
		unread = append(unread, m)
	}
	return unread, rows.Err()
}

// hasOtid says whether a message sent with this client id is stored.
func (s *Store) hasOtid(key, otid int64) bool {
	var one int
	return s.rdb().QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND otid=?`, key, strconv.FormatInt(otid, 10)).Scan(&one) == nil
}

func (s *Store) threadType(key int64) int64 {
	var t int64
	s.rdb().QueryRow(`SELECT type FROM threads WHERE key=?`, key).Scan(&t)
	return t
}

func (s *Store) contactName(id int64) string {
	var n string
	s.rdb().QueryRow(`SELECT name FROM contacts WHERE id=?`, id).Scan(&n)
	return n
}

// 1:1 threads usually have no name; the thread key is the other user's id.
// Groups without a name/picture get up to four first names and two pictures
// populated by batch queries in loadThreads.
const threadSelect = `SELECT t.key, t.name, coalesce(p.nickname,''), coalesce(c.name,''), t.type, t.snippet,
	t.last_activity, t.last_read, t.picture, coalesce(c.picture,''), t.emoji
	FROM threads t
	LEFT JOIN contacts c ON c.id=t.key
	LEFT JOIN participants p ON p.thread_key=t.key AND p.contact_id=t.key`

type groupPreviewNeed struct {
	idx         int
	key         int64
	needMembers bool
	needPics    bool
}

func (s *Store) loadThreads(onlyKey int64) ([]Thread, error) {
	var rows *sql.Rows
	var err error
	if onlyKey == 0 {
		rows, err = s.rdb().Query(threadSelect + ` ORDER BY t.last_activity DESC`)
	} else {
		rows, err = s.rdb().Query(threadSelect+` WHERE t.key=?`, onlyKey)
	}
	if err != nil {
		return nil, err
	}
	out := []Thread{}
	var unreadIdx []int
	var groupNeeds []groupPreviewNeed
	var t Thread
	var tName, pNick, cName, tPic, cPic string
	for rows.Next() {
		if err := rows.Scan(&t.Key, &tName, &pNick, &cName, &t.Type, &t.Snippet,
			&t.LastActivity, &t.LastRead, &tPic, &cPic, &t.Emoji); err != nil {
			rows.Close()
			return nil, err
		}
		t.Emoji = variationselector.FullyQualify(t.Emoji) // as for reactions
		if tName != "" {
			t.Name = tName
		} else if pNick != "" {
			t.Name = pNick
		} else {
			t.Name = cName
		}
		if tPic != "" {
			t.Picture = tPic
		} else {
			t.Picture = cPic
		}
		idx := len(out)
		out = append(out, t)
		if t.LastRead < t.LastActivity {
			unreadIdx = append(unreadIdx, idx)
		}
		if t.Type != 1 && t.Type != 15 {
			needMembers := tName == "" && cName == ""
			needPics := tPic == "" && cPic == ""
			if needMembers || needPics {
				groupNeeds = append(groupNeeds, groupPreviewNeed{
					idx:         idx,
					key:         t.Key,
					needMembers: needMembers,
					needPics:    needPics,
				})
			}
		}
	}
	rows.Close()
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if len(out) == 0 {
		return out, nil
	}

	me := s.me.Load()
	var idxByKey map[int64]int
	if len(unreadIdx) > 0 {
		idxByKey = make(map[int64]int, len(out))
		for i := range out {
			idxByKey[out[i].Key] = i
		}
	}

	// Unread means a message from someone else after your read mark. Meta's activity
	// time can be up to a second past the newest stored message (encrypted messages
	// carry whole seconds), so it only counts when it's further ahead: activity
	// that isn't stored (yet).
	const batchSize = 200
	for start := 0; start < len(unreadIdx); start += batchSize {
		chunk := unreadIdx[start:min(start+batchSize, len(unreadIdx))]
		var q strings.Builder
		q.WriteString(`WITH cand(k, act, rd) AS (VALUES `)
		args := make([]any, 0, len(chunk)*3+1)
		for i, idx := range chunk {
			if i > 0 {
				q.WriteByte(',')
			}
			q.WriteString(`(?,?,?)`)
			t := &out[idx]
			args = append(args, t.Key, t.LastActivity, t.LastRead)
		}
		q.WriteString(`) SELECT k FROM cand
			WHERE EXISTS (SELECT 1 FROM messages WHERE thread_key=k AND ts >= act - 1000)
			  AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_key=k AND ts > rd AND sender!=?)`)
		args = append(args, me)
		ur, err := s.rdb().Query(q.String(), args...)
		if err != nil {
			return nil, err
		}
		for ur.Next() {
			var k int64
			if err := ur.Scan(&k); err != nil {
				ur.Close()
				return nil, err
			}
			if idx, ok := idxByKey[k]; ok {
				out[idx].LastRead = out[idx].LastActivity
			}
		}
		ur.Close()
		if err := ur.Err(); err != nil {
			return nil, err
		}
	}

	// Meta only sends member lists for recently synced groups, so people who
	// posted in the thread stand in for the rest.
	if len(groupNeeds) > 0 {
		needByKey := make(map[int64]groupPreviewNeed, len(groupNeeds))
		for _, g := range groupNeeds {
			needByKey[g.key] = g
		}
		for start := 0; start < len(groupNeeds); start += batchSize {
			chunk := groupNeeds[start:min(start+batchSize, len(groupNeeds))]
			ph := "?" + strings.Repeat(",?", len(chunk)-1)
			args := make([]any, 0, len(chunk)*2+1)
			for _, g := range chunk {
				args = append(args, g.key)
			}
			for _, g := range chunk {
				args = append(args, g.key)
			}
			args = append(args, me)
			gr, err := s.rdb().Query(`SELECT p.thread_key, cc.name, cc.picture
				FROM (SELECT thread_key, contact_id AS id FROM participants WHERE thread_key IN (`+ph+`)
					UNION SELECT thread_key, sender AS id FROM messages WHERE thread_key IN (`+ph+`) GROUP BY thread_key, sender) p
				JOIN contacts cc ON cc.id=p.id
				WHERE p.id!=? AND (cc.name!='' OR cc.picture!='')
				ORDER BY p.thread_key, cc.name`, args...)
			if err != nil {
				return nil, err
			}
			var k int64
			var name, pic string
			for gr.Next() {
				if err := gr.Scan(&k, &name, &pic); err != nil {
					gr.Close()
					return nil, err
				}
				g := needByKey[k]
				t := &out[g.idx]
				if g.needMembers && name != "" && len(t.Members) < 4 {
					first, _, _ := strings.Cut(name, " ")
					t.Members = append(t.Members, first)
				}
				if g.needPics && pic != "" && len(t.MemberPics) < 2 {
					t.MemberPics = append(t.MemberPics, pic)
				}
			}
			gr.Close()
			if err := gr.Err(); err != nil {
				return nil, err
			}
		}
		for _, g := range groupNeeds {
			if t := &out[g.idx]; len(t.Members) == 1 && t.Members[0] == "" {
				t.Members = nil
			}
		}
	}

	readers := map[int64][]Reader{}
	s.loadReaders(onlyKey, readers)
	for i := range out {
		out[i].Readers = readers[out[i].Key]
	}
	return out, nil
}

func (s *Store) threads() ([]Thread, error) {
	return s.loadThreads(0)
}

// loadReaders collects read positions by thread, for one thread or (key 0) all.
func (s *Store) loadReaders(key int64, out map[int64][]Reader) {
	const query = `SELECT p.thread_key, p.contact_id, coalesce(nullif(p.nickname,''), c.name, ''), coalesce(c.picture,''), p.read_ts
		FROM participants p LEFT JOIN contacts c ON c.id=p.contact_id
		WHERE p.read_ts>0 AND p.contact_id!=?`
	var rows *sql.Rows
	var err error
	if key == 0 {
		rows, err = s.rdb().Query(query+` ORDER BY p.read_ts`, s.me.Load())
	} else {
		rows, err = s.rdb().Query(query+` AND p.thread_key=? ORDER BY p.read_ts`, s.me.Load(), key)
	}
	if err != nil {
		return
	}
	defer rows.Close()
	var k int64
	var r Reader
	for rows.Next() {
		if rows.Scan(&k, &r.ID, &r.Name, &r.Picture, &r.TS) == nil {
			out[k] = append(out[k], r)
		}
	}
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
	ts, err := s.loadThreads(key)
	if err == nil && len(ts) == 0 {
		err = sql.ErrNoRows
	}
	if err != nil {
		return Thread{Key: key}, err
	}
	return ts[0], nil
}

// Names are the chat's nickname for the person if one is set.
const messageSelect = `SELECT m.id, m.thread_key, m.sender, coalesce(nullif(pn.nickname,''), c.name, ''), m.ts, m.text, m.e2ee, m.media,
		m.otid, coalesce(c.picture,''), m.reply_to, m.reply_text,
		coalesce(q.sender,0), coalesce(nullif(qn.nickname,''), qc.name, ''), coalesce(q.text,''), coalesce(json_extract(q.media,'$[0].kind'),''), m.mentions, m.effects
	FROM messages m LEFT JOIN contacts c ON c.id=m.sender
	LEFT JOIN participants pn ON pn.thread_key=m.thread_key AND pn.contact_id=m.sender
	LEFT JOIN messages q ON q.id=nullif(m.reply_to,'') LEFT JOIN contacts qc ON qc.id=q.sender
	LEFT JOIN participants qn ON qn.thread_key=q.thread_key AND qn.contact_id=q.sender`

func (s *Store) scanMessages(rows *sql.Rows, err error) ([]Message, error) {
	if err != nil {
		return nil, err
	}
	out := []Message{}
	byID := map[string]int{}
	var m Message
	var media, qText, qKind, mentions, effects string
	var q ReplyPreview
	for rows.Next() {
		m = Message{}
		if err := rows.Scan(&m.ID, &m.ThreadKey, &m.Sender, &m.SenderName, &m.TS, &m.Text, &m.E2EE, &media,
			&m.Otid, &m.SenderPic, &m.ReplyTo, &m.ReplyText, &q.Sender, &q.SenderName, &qText, &qKind, &mentions, &effects); err != nil {
			rows.Close()
			return nil, err
		}
		if media != "" && media != "[]" {
			json.Unmarshal([]byte(media), &m.Media)
		}
		if m.Media == nil {
			m.Media = []Media{}
		}
		if mentions != "" && mentions != "[]" {
			json.Unmarshal([]byte(mentions), &m.Mentions)
		}
		if effects != "" && effects != "[]" {
			json.Unmarshal([]byte(effects), &m.Effects)
		}
		if m.ReplyTo != "" {
			q.ID, q.Text = m.ReplyTo, qText
			if q.Text == "" && qKind != "" {
				q.Text = "[" + qKind + "]"
			}
			if q.Sender == 0 { // original not stored (yet)
				q.Text = m.ReplyText
			}
			reply := q
			m.Reply = &reply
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
	for i := range out {
		ids = append(ids, out[i].ID)
	}
	rr, err := s.rdb().Query(`SELECT message_id, actor, emoji FROM reactions WHERE message_id IN (?`+strings.Repeat(",?", len(ids)-1)+`)`, ids...)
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
		// Meta sends emoji without U+FE0F, and a bare ❤ is drawn as a text glyph
		r.Emoji = variationselector.FullyQualify(r.Emoji)
		m := &out[byID[id]]
		m.Reactions = append(m.Reactions, r)
	}
	return out, rr.Err()
}

// messages pages backwards from (before, beforeID), stopping at any fetchable
// gap so the view never jumps across missing history (offline mode and silent
// gaps pass through via allowGap). E2EE timestamps have one-second resolution,
// so id breaks ties the same way the UI orders them.
func (s *Store) messages(key, before int64, beforeID string, limit int, allowGap func(int64, gapMark) bool) ([]Message, error) {
	var rows *sql.Rows
	var err error
	if g, ok := s.activeGapAtOrBefore(key, before, beforeID, allowGap); ok {
		rows, err = s.rdb().Query(messageSelect+`
			WHERE m.thread_key=? AND (m.ts, m.id) < (?, ?) AND (m.ts, m.id) >= (?, ?)
			ORDER BY m.ts DESC, m.id DESC LIMIT ?`, key, before, beforeID, g.BeforeTS, g.BeforeID, limit)
	} else {
		rows, err = s.rdb().Query(messageSelect+`
			WHERE m.thread_key=? AND (m.ts, m.id) < (?, ?)
			ORDER BY m.ts DESC, m.id DESC LIMIT ?`, key, before, beforeID, limit)
	}
	out, err := s.scanMessages(rows, err)
	if err != nil {
		return nil, err
	}
	slices.Reverse(out)
	return out, nil
}

func (s *Store) message(id string) (Message, bool) {
	ms, err := s.scanMessages(s.rdb().Query(messageSelect+` WHERE m.id=?`, id))
	if err != nil || len(ms) == 0 {
		return Message{}, false
	}
	return ms[0], true
}

// Keep the index check even for cached files: an unsent message loses its media.
func (s *Store) attachment(id string, i int) (Media, bool) {
	var raw string
	var media []Media
	if i < 0 || s.rdb().QueryRow(`SELECT media FROM messages WHERE id=?`, id).Scan(&raw) != nil ||
		json.Unmarshal([]byte(raw), &media) != nil || i >= len(media) {
		return Media{}, false
	}
	return media[i], true
}

// Replies and reactions only need the original message's addressing fields.
func (s *Store) messageTarget(id string) (Message, bool) {
	m := Message{ID: id}
	err := s.rdb().QueryRow(`SELECT thread_key,sender,e2ee FROM messages WHERE id=?`, id).Scan(&m.ThreadKey, &m.Sender, &m.E2EE)
	return m, err == nil
}

// oldestLSMessage is the paging anchor for Lightspeed history.
func (s *Store) oldestLSMessage(key int64) (id string, ts int64) {
	s.rdb().QueryRow(`SELECT id, ts FROM messages WHERE thread_key=? AND e2ee=0 ORDER BY ts, id LIMIT 1`, key).Scan(&id, &ts)
	return
}

func (s *Store) newestLSMessage(key int64) (id string, ts int64) {
	s.rdb().QueryRow(`SELECT id, ts FROM messages WHERE thread_key=? AND e2ee=0 ORDER BY ts DESC, id DESC LIMIT 1`, key).Scan(&id, &ts)
	return
}

func (s *Store) hasMessage(id string) bool {
	var one int
	return s.rdb().QueryRow(`SELECT 1 FROM messages WHERE id=?`, id).Scan(&one) == nil
}

func (s *Store) oldestE2EETime(key int64) (ts int64) {
	s.rdb().QueryRow(`SELECT COALESCE(MIN(ts), 0) FROM messages WHERE thread_key=? AND e2ee=1`, key).Scan(&ts)
	return
}

// hasMessagesBefore reports whether a thread has any stored message older than
// (ts, id), regardless of protocol, so hybrid threads don't jump from E2EE
// history straight to pre-migration Lightspeed messages.
func (s *Store) hasMessagesBefore(key, ts int64, id string) bool {
	var one int
	return s.rdb().QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND (ts, id) < (?, ?) LIMIT 1`, key, ts, id).Scan(&one) == nil
}

func (s *Store) hasMessageIn(key, loTS int64, loID string, hiTS int64, hiID string) bool {
	var one int
	return s.rdb().QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND (ts, id) >= (?, ?) AND (ts, id) <= (?, ?) LIMIT 1`,
		key, loTS, loID, hiTS, hiID).Scan(&one) == nil
}

// gapMark is the oldest message of a contiguous run that still has missing
// history below it. Cursor holds the E2EE archive timestamp cursor (0 for LS).
type gapMark struct {
	BeforeTS int64
	BeforeID string
	E2EE     bool
	Cursor   int64
}

func (s *Store) activeGapAtOrBefore(key, before int64, beforeID string, allow func(int64, gapMark) bool) (gapMark, bool) {
	if allow == nil {
		return gapMark{}, false
	}
	rows, err := s.rdb().Query(`SELECT before_ts, before_id, e2ee, cursor FROM gaps
		WHERE thread_key=? AND (before_ts, before_id) <= (?, ?)
		ORDER BY before_ts DESC, before_id DESC`, key, before, beforeID)
	if err != nil {
		return gapMark{}, false
	}
	var gs []gapMark
	for rows.Next() {
		var g gapMark
		if rows.Scan(&g.BeforeTS, &g.BeforeID, &g.E2EE, &g.Cursor) == nil {
			gs = append(gs, g)
		}
	}
	rows.Close()
	for _, g := range gs {
		if allow(key, g) {
			return g, true
		}
	}
	return gapMark{}, false
}

// adjacentGapAbove returns the lowest gap of the same protocol strictly above
// (ts, id) if no stored message sits strictly between (ts, id) and that gap.
func (s *Store) adjacentGapAbove(key int64, e2ee bool, ts int64, id string) (g gapMark, ok bool) {
	err := s.rdb().QueryRow(`SELECT before_ts, before_id, e2ee, cursor FROM gaps
		WHERE thread_key=? AND e2ee=? AND (before_ts, before_id) > (?, ?)
		ORDER BY before_ts, before_id LIMIT 1`, key, e2ee, ts, id).Scan(&g.BeforeTS, &g.BeforeID, &g.E2EE, &g.Cursor)
	if err != nil {
		return gapMark{}, false
	}
	var between int
	if s.rdb().QueryRow(`SELECT 1 FROM messages WHERE thread_key=? AND (ts, id) > (?, ?) AND (ts, id) < (?, ?) LIMIT 1`,
		key, ts, id, g.BeforeTS, g.BeforeID).Scan(&between) == nil {
		return gapMark{}, false
	}
	return g, true
}

func (s *Store) setGap(key int64, g gapMark) error {
	_, err := s.db.Exec(`INSERT OR REPLACE INTO gaps (thread_key, before_ts, before_id, e2ee, cursor) VALUES (?,?,?,?,?)`,
		key, g.BeforeTS, g.BeforeID, g.E2EE, g.Cursor)
	return err
}

func (s *Store) clearGapsUpTo(key int64, e2ee bool, upTS int64, upID string) error {
	_, err := s.db.Exec(`DELETE FROM gaps WHERE thread_key=? AND e2ee=? AND (before_ts, before_id) <= (?, ?)`, key, e2ee, upTS, upID)
	return err
}

func (s *Store) clearGapsBetween(key int64, e2ee bool, loTS int64, loID string, hiTS int64, hiID string) error {
	_, err := s.db.Exec(`DELETE FROM gaps WHERE thread_key=? AND e2ee=?
		AND (before_ts, before_id) > (?, ?) AND (before_ts, before_id) <= (?, ?)`, key, e2ee, loTS, loID, hiTS, hiID)
	return err
}

const (
	e2eeActivitySlop = 1000         // live E2EE timestamps carry whole seconds
	maxMsgID         = "\U0010ffff" // sorts after every normal UTF-8 message id
)

// nextBehind returns the highest-priority behind chat (open chat first, then
// newest last_activity) for whichever protocols are currently up, passing
// over those skip rejects.
func (s *Store) nextBehind(open int64, lsUp, e2eeUp bool, skip func(key int64, e2ee bool) bool) (key int64, e2ee bool, ok bool) {
	var parts []string
	if lsUp {
		parts = append(parts, `(t.type IN (1, 2) AND (
			t.key = ?1
			OR EXISTS (SELECT 1 FROM messages WHERE thread_key = t.key)
			OR t.key IN (SELECT key FROM threads WHERE type IN (1, 2, 15, 16) ORDER BY last_activity DESC LIMIT 25)
		))`)
	}
	if e2eeUp {
		parts = append(parts, fmt.Sprintf(`(t.type IN (15, 16) AND (
			t.last_activity > (SELECT MAX(ts) FROM messages WHERE thread_key = t.key) + %d
			OR (NOT EXISTS (SELECT 1 FROM messages WHERE thread_key = t.key)
				AND (t.key = ?1 OR t.key IN (SELECT key FROM threads WHERE type IN (1, 2, 15, 16) ORDER BY last_activity DESC LIMIT 25)))
		))`, e2eeActivitySlop))
	}
	if len(parts) == 0 {
		return 0, false, false
	}
	rows, err := s.rdb().Query(`SELECT t.key, t.type FROM threads t
		WHERE t.last_activity > t.synced_activity AND (`+strings.Join(parts, " OR ")+`)
		ORDER BY t.key = ?1 DESC, t.last_activity DESC`, open)
	if err != nil {
		return 0, false, false
	}
	defer rows.Close()
	for rows.Next() {
		var typ int64
		if rows.Scan(&key, &typ) != nil {
			return 0, false, false
		}
		e2ee = typ == 15 || typ == 16
		if skip == nil || !skip(key, e2ee) {
			return key, e2ee, true
		}
	}
	return 0, false, false
}

func (s *Store) threadActivity(key int64) (activity, synced int64) {
	s.rdb().QueryRow(`SELECT last_activity, synced_activity FROM threads WHERE key = ?`, key).Scan(&activity, &synced)
	return
}

// markSyncedActivity records that we refreshed up to ts, so threads whose
// latest activity isn't a message (a reaction, admin event) aren't refetched
// on every reconnect.
func (s *Store) markSyncedActivity(key, ts int64) error {
	_, err := s.db.Exec(`UPDATE threads SET synced_activity = max(synced_activity, ?) WHERE key=?`, ts, key)
	return err
}

func (s *Store) resetSyncedActivity(key int64) error {
	_, err := s.db.Exec(`UPDATE threads SET synced_activity = 0 WHERE key=?`, key)
	return err
}

func (s *Store) noBackfill() map[int64]bool {
	var ids []int64
	if !s.getJSON(noBackfillKey, &ids) || len(ids) == 0 {
		return nil
	}
	out := make(map[int64]bool, len(ids))
	for _, id := range ids {
		out[id] = true
	}
	return out
}

type threadGap struct {
	Key   int64
	Gap   gapMark
	Pages int
}

func (s *Store) allGaps() ([]threadGap, error) {
	rows, err := s.rdb().Query(`SELECT g.thread_key, g.before_ts, g.before_id, g.e2ee, g.cursor, COALESCE(h.pages, 0)
		FROM gaps g LEFT JOIN history h ON h.thread_key = g.thread_key
		ORDER BY g.before_ts DESC, g.before_id DESC`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []threadGap
	for rows.Next() {
		var tg threadGap
		if err := rows.Scan(&tg.Key, &tg.Gap.BeforeTS, &tg.Gap.BeforeID, &tg.Gap.E2EE, &tg.Gap.Cursor, &tg.Pages); err != nil {
			return nil, err
		}
		out = append(out, tg)
	}
	return out, rows.Err()
}

type crawlThread struct {
	Key          int64
	Type         int64
	LastActivity int64
	Predecessor  int64
	OldestLSTS   int64
	OldestLSID   string
	OldestE2EE   int64
	History      historyState
}

func (s *Store) crawlThreads() ([]crawlThread, error) {
	rows, err := s.rdb().Query(`SELECT t.key, t.type, t.last_activity, COALESCE(hy.fb_key, 0),
			COALESCE((SELECT printf('%d/%s', ts, id) FROM messages WHERE thread_key = t.key AND e2ee = 0 ORDER BY ts, id LIMIT 1), ''),
			COALESCE((SELECT MIN(ts) FROM messages WHERE thread_key = t.key AND e2ee = 1), 0),
			COALESCE(h.e2ee_before, 0), COALESCE(h.e2ee_done, 0), COALESCE(h.ls_done, 0), COALESCE(h.pages, 0)
		FROM threads t
		LEFT JOIN history h ON h.thread_key = t.key
		LEFT JOIN hybrid hy ON hy.wa_key = t.key
		WHERE t.type IN (1, 2, 15, 16)
		  AND (COALESCE(h.ls_done, 0) = 0 OR (t.type IN (15, 16) AND COALESCE(h.e2ee_done, 0) = 0))`)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []crawlThread
	for rows.Next() {
		var ct crawlThread
		var oldestLS string
		if err := rows.Scan(&ct.Key, &ct.Type, &ct.LastActivity, &ct.Predecessor,
			&oldestLS, &ct.OldestE2EE,
			&ct.History.E2EEBefore, &ct.History.E2EEDone, &ct.History.LSDone, &ct.History.Pages); err != nil {
			return nil, err
		}
		if tsStr, id, ok := strings.Cut(oldestLS, "/"); ok {
			ct.OldestLSTS, _ = strconv.ParseInt(tsStr, 10, 64)
			ct.OldestLSID = id
		}
		out = append(out, ct)
	}
	return out, rows.Err()
}

func (s *Store) recentWrittenThreads(since int64) map[int64]bool {
	me := s.me.Load()
	if me == 0 {
		return nil
	}
	rows, err := s.rdb().Query(`SELECT DISTINCT thread_key FROM messages WHERE sender = ? AND ts >= ?`, me, since)
	if err != nil {
		return nil
	}
	defer rows.Close()
	out := map[int64]bool{}
	for rows.Next() {
		var k int64
		if rows.Scan(&k) == nil {
			out[k] = true
		}
	}
	return out
}

type historyState struct {
	E2EEBefore int64
	E2EEDone   bool
	LSDone     bool
	Pages      int
}

func (s *Store) history(key int64) (h historyState) {
	s.rdb().QueryRow(`SELECT e2ee_before, e2ee_done, ls_done, pages FROM history WHERE thread_key=?`, key).
		Scan(&h.E2EEBefore, &h.E2EEDone, &h.LSDone, &h.Pages)
	return
}

func (s *Store) setHistory(key int64, h historyState) error {
	_, err := s.db.Exec(`INSERT OR REPLACE INTO history (thread_key, e2ee_before, e2ee_done, ls_done, pages) VALUES (?,?,?,?,?)`,
		key, h.E2EEBefore, h.E2EEDone, h.LSDone, h.Pages)
	return err
}

func (s *Store) incHistoryPages(key int64) error {
	_, err := s.db.Exec(`INSERT INTO history (thread_key, pages) VALUES (?,1) ON CONFLICT(thread_key) DO UPDATE SET pages=pages+1`, key)
	return err
}

func (s *Store) markLSDone(key int64) error {
	_, err := s.db.Exec(`INSERT INTO history (thread_key, ls_done) VALUES (?,1) ON CONFLICT(thread_key) DO UPDATE SET ls_done=1`, key)
	return err
}

func (s *Store) getJSON(key string, v any) bool {
	var raw string
	if s.rdb().QueryRow(`SELECT value FROM kv WHERE key=?`, key).Scan(&raw) != nil {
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

// Chat lists that are Courier's own settings, kept in kv as JSON arrays of
// canonical thread keys and never sent to Meta.
const (
	pinsKey       = "pins"        // pinned chats, top first
	noBackfillKey = "no_backfill" // chats history filling skips
)

func (s *Store) keyList(name string) ([]string, error) {
	keys, err := readKeys(s.rdb(), name)
	return keyStrings(keys), err
}

// setKeyList stores a list and answers what was stored, so the app can
// replace its copy: a key it still has from before an E2EE move comes back
// as the new one. One transaction, so a concurrent setHybrid can't leave an
// old key in the stored list.
func (s *Store) setKeyList(name string, keys []string) ([]string, error) {
	tx, err := s.db.Begin()
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	ids := []int64{}
	for _, k := range keys {
		id, err := strconv.ParseInt(k, 10, 64)
		if err != nil {
			return nil, fmt.Errorf("bad chat key %q", k)
		}
		ids = append(ids, canonicalIn(tx, id))
	}
	ids = uniqueKeys(ids)
	if err := writeKeys(tx, name, ids); err != nil {
		return nil, err
	}
	return keyStrings(ids), tx.Commit()
}

// readKeys reads a chat list; only a list never set is empty. Anything else
// that goes wrong is an error, so the app doesn't take it for an empty list
// and save over it.
func readKeys(q querier, name string) ([]int64, error) {
	var raw string
	err := q.QueryRow(`SELECT value FROM kv WHERE key=?`, name).Scan(&raw)
	if errors.Is(err, sql.ErrNoRows) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	var keys []int64
	if err := json.Unmarshal([]byte(raw), &keys); err != nil {
		return nil, fmt.Errorf("%s: %w", name, err)
	}
	return keys, nil
}

func writeKeys(tx *sql.Tx, name string, keys []int64) error {
	raw, err := json.Marshal(keys)
	if err != nil {
		return err
	}
	_, err = tx.Exec(`INSERT OR REPLACE INTO kv VALUES (?,?)`, name, string(raw))
	return err
}

func keyStrings(keys []int64) []string {
	out := []string{}
	for _, k := range keys {
		out = append(out, strconv.FormatInt(k, 10))
	}
	return out
}

// uniqueKeys drops repeats; the first place a key has is kept.
func uniqueKeys(keys []int64) []int64 {
	out, seen := []int64{}, map[int64]bool{}
	for _, k := range keys {
		if !seen[k] {
			seen[k] = true
			out = append(out, k)
		}
	}
	return out
}

// Member is someone who can be tagged in a chat.
type Member struct {
	ID       int64  `json:"id,string"`
	Name     string `json:"name"` // nickname if set
	FullName string `json:"fullName"`
	Picture  string `json:"picture,omitempty"`
}

func (s *Store) members(key int64) ([]Member, error) {
	// same member set as group previews in loadThreads
	rows, err := s.rdb().Query(`SELECT p.id, coalesce(nullif(pp.nickname,''), c.name), c.name, c.picture
		FROM (SELECT contact_id AS id FROM participants WHERE thread_key=?1
			UNION SELECT sender FROM messages WHERE thread_key=?1 GROUP BY sender) p JOIN contacts c ON c.id=p.id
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
	s.rdb().QueryRow(`SELECT coalesce(nullif(p.nickname,''), c.name, '') FROM contacts c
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
	rows, err := s.rdb().Query(`SELECT text, effects FROM messages WHERE thread_key=? AND effects!='[]' ORDER BY ts DESC`, key)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	out, seen := []EffectWord{}, map[string]bool{}
	var text, raw string
	var fx []Effect
	var u []uint16
	for rows.Next() {
		// JSON leaves absent fields untouched when decoding into an existing slice.
		clear(fx)
		if rows.Scan(&text, &raw) != nil || json.Unmarshal([]byte(raw), &fx) != nil {
			continue
		}
		u = u[:0]
		for _, r := range text {
			u = utf16.AppendRune(u, r)
		}
		for _, e := range fx {
			if e.Offset < 0 || e.Length <= 0 || e.Offset > len(u)-e.Length {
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
