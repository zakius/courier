package main

import (
	"database/sql"
	"reflect"
	"strings"
	"testing"

	_ "github.com/mattn/go-sqlite3"
)

// Messages in one second must page without gaps, whatever the page size.
func TestMessagesPageThroughSameSecond(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	for _, id := range []string{"a", "b", "c", "d", "e"} {
		if _, err := s.addMessage(Message{ID: id, ThreadKey: 7, Sender: 2, TS: 1000, Text: id}); err != nil {
			t.Fatal(err)
		}
	}
	var seen []string
	before, beforeID := int64(1<<62), ""
	for range 10 {
		page, err := s.messages(7, before, beforeID, 2, nil)
		if err != nil {
			t.Fatal(err)
		}
		if len(page) == 0 {
			break
		}
		for i := len(page) - 1; i >= 0; i-- {
			seen = append(seen, page[i].ID)
		}
		before, beforeID = page[0].TS, page[0].ID
	}
	if got := len(seen); got != 5 || seen[0] != "e" || seen[4] != "a" {
		t.Fatalf("paged %v, want e d c b a", seen)
	}
}

// Only a message's author may edit it; sender 0 (Lightspeed) is trusted.
func TestEditChecksAuthor(t *testing.T) {
	db, _ := sql.Open("sqlite3", ":memory:")
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	s.addMessage(Message{ID: "m", ThreadKey: 7, Sender: 2, TS: 1, Text: "old", Effects: []Effect{{Offset: 0, Length: 3, Emoji: "🔥"}}})
	if _, ok := s.editMessage("m", 3, "hijacked", nil); ok {
		t.Fatal("someone else's edit applied")
	}
	if m, ok := s.editMessage("m", 2, "new", nil); !ok || m.Text != "new" || len(m.Effects) != 0 {
		t.Fatalf("author's edit: ok=%v text=%q effects=%v", ok, m.Text, m.Effects)
	}
	if m, ok := s.editMessage("m", 0, "server", nil); !ok || m.Text != "server" {
		t.Fatalf("Lightspeed edit: ok=%v text=%q", ok, m.Text)
	}
}

// One copy of a message may carry word effects when another (live or from
// the archive) doesn't: the effects stay, whichever comes first.
func TestEffectsSurviveCopies(t *testing.T) {
	db, _ := sql.Open("sqlite3", ":memory:")
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	fx := []Effect{{Offset: 0, Length: 2, Emoji: "🎉"}}
	plain := Message{ID: "m", ThreadKey: 7, Sender: 2, TS: 1, Text: "hi", E2EE: true}
	with := plain
	with.Effects = fx
	s.addMessage(plain)
	if changed, _ := s.addMessage(with); !changed {
		t.Fatal("effects arriving later don't count as a change")
	}
	s.addMessage(plain)
	if m, _ := s.message("m"); !reflect.DeepEqual(m.Effects, fx) {
		t.Fatalf("effects %v", m.Effects)
	}
}

// A chat is unread when someone else wrote after your read mark. Meta's
// activity time may run up to a second past the stored message (encrypted
// messages carry whole seconds); further ahead means activity not stored yet.
func TestUnreadFollowsMessages(t *testing.T) {
	db, _ := sql.Open("sqlite3", ":memory:")
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	unread := func() bool {
		th, _ := s.thread(7)
		return th.LastRead < th.LastActivity
	}
	s.addMessage(Message{ID: "mine", ThreadKey: 7, Sender: 1, TS: 5000, Text: "hi"})
	s.upsertThread(Thread{Key: 7, LastActivity: 5675})
	if unread() {
		t.Fatal("your own last message left the chat unread")
	}
	s.upsertThread(Thread{Key: 7, LastActivity: 9000})
	if !unread() {
		t.Fatal("activity not stored yet shows as read")
	}
	s.addMessage(Message{ID: "theirs", ThreadKey: 7, Sender: 2, TS: 9000, Text: "yo"})
	if !unread() {
		t.Fatal("their message shows as read")
	}
	s.setLastRead(7, 9000)                             // opened and read
	s.upsertThread(Thread{Key: 7, LastActivity: 9420}) // Meta's ms-precise time for the same message
	if unread() {
		t.Fatal("reading it didn't stick once Meta's later activity time arrived")
	}
}

func newTestStore(t *testing.T) (*Store, *sql.DB) {
	db, _ := sql.Open("sqlite3", ":memory:")
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	return s, db
}

func rawKV(db *sql.DB, key string) string {
	var raw string
	db.QueryRow(`SELECT value FROM kv WHERE key=?`, key).Scan(&raw)
	return raw
}

// Pins keep their order; a bad key is refused.
func TestPinsKeepOrder(t *testing.T) {
	s, _ := newTestStore(t)
	if got, err := s.keyList(pinsKey); err != nil || len(got) != 0 {
		t.Fatalf("fresh store pins %v, %v", got, err)
	}
	got, err := s.setKeyList(pinsKey, []string{"30", "10", "20"})
	if err != nil || strings.Join(got, " ") != "30 10 20" {
		t.Fatalf("set answered %v, %v", got, err)
	}
	if got, err := s.keyList(pinsKey); err != nil || strings.Join(got, " ") != "30 10 20" {
		t.Fatalf("read %v, %v", got, err)
	}
	if _, err := s.setKeyList(pinsKey, []string{"x"}); err == nil {
		t.Fatal("bad key accepted")
	}
}

// A list that can't be read is an error, not an empty list the app would
// then save over.
func TestKeyListUnreadableIsError(t *testing.T) {
	s, db := newTestStore(t)
	db.Exec(`INSERT INTO kv VALUES ('pins', 'not json')`)
	if got, err := s.keyList(pinsKey); err == nil {
		t.Fatalf("corrupt list read as %v", got)
	}
	db.Close()
	if got, err := s.keyList(noBackfillKey); err == nil {
		t.Fatalf("closed db read as %v", got)
	}
}

// An E2EE move rewrites the raw kv lists that held the old key, one entry per
// chat at its higher place, and reports it; lists without it stay untouched.
func TestHybridMoveRewritesKeyLists(t *testing.T) {
	s, db := newTestStore(t)
	s.setKeyList(pinsKey, []string{"99", "30", "10", "20"})
	s.setKeyList(noBackfillKey, []string{"20"})
	changed, err := s.setHybrid(10, 99)
	if err != nil || !changed {
		t.Fatalf("move: changed=%v err=%v", changed, err)
	}
	if got := rawKV(db, pinsKey); got != "[99,30,20]" {
		t.Fatalf("pins stored %s, want [99,30,20]", got)
	}
	if got := rawKV(db, noBackfillKey); got != "[20]" {
		t.Fatalf("no_backfill stored %s, want [20]", got)
	}
	// the same move again, and a move of a chat in no list: nothing to report
	for _, m := range [][2]int64{{10, 99}, {50, 97}} {
		if changed, err := s.setHybrid(m[0], m[1]); err != nil || changed {
			t.Fatalf("move %v: changed=%v err=%v", m, changed, err)
		}
	}
	if got := rawKV(db, pinsKey); got != "[99,30,20]" {
		t.Fatalf("pins stored %s after unrelated moves", got)
	}
	s.setKeyList(noBackfillKey, []string{"40", "20"})
	if changed, err := s.setHybrid(40, 98); err != nil || !changed {
		t.Fatalf("move 40: changed=%v err=%v", changed, err)
	}
	if got := rawKV(db, noBackfillKey); got != "[98,20]" {
		t.Fatalf("no_backfill stored %s, want [98,20]", got)
	}
}

// A list the app sends with a chat's old key (from before a live E2EE move)
// is stored canonical and deduped, and the answer gives the app the new key.
func TestSetKeyListCanonicalizesAndDedupes(t *testing.T) {
	s, db := newTestStore(t)
	s.setHybrid(10, 99)
	got, err := s.setKeyList(noBackfillKey, []string{"99", "20", "10"})
	if err != nil {
		t.Fatal(err)
	}
	if strings.Join(got, " ") != "99 20" {
		t.Fatalf("answered %v, want 99 20", got)
	}
	if raw := rawKV(db, noBackfillKey); raw != "[99,20]" {
		t.Fatalf("stored %s, want [99,20]", raw)
	}
}

// setReaction is idempotent so persisting immediately on SendReactionTask success
// makes the subsequent Lightspeed echo a no-op with changed=false.
func TestSetReactionIdempotent(t *testing.T) {
	s, _ := newTestStore(t)
	if _, err := s.addMessage(Message{ID: "m1", ThreadKey: 7, Sender: 2, TS: 1000, Text: "hi"}); err != nil {
		t.Fatal(err)
	}
	if changed, err := s.setReaction("m1", 1, "👍"); err != nil || !changed {
		t.Fatalf("insert reaction: changed=%v err=%v", changed, err)
	}
	if changed, err := s.setReaction("m1", 1, "👍"); err != nil || changed {
		t.Fatalf("duplicate reaction: changed=%v err=%v", changed, err)
	}
	if changed, err := s.setReaction("m1", 1, "❤️"); err != nil || !changed {
		t.Fatalf("update reaction: changed=%v err=%v", changed, err)
	}
	if changed, err := s.setReaction("m1", 1, ""); err != nil || !changed {
		t.Fatalf("delete reaction: changed=%v err=%v", changed, err)
	}
	if changed, err := s.setReaction("m1", 1, ""); err != nil || changed {
		t.Fatalf("duplicate delete: changed=%v err=%v", changed, err)
	}
}

// Meta sends emoji without U+FE0F. The app gets them with it, so ❤ has its
// color form and counts as the same reaction as the ❤️ Courier sends.
func TestEmojiFullyQualified(t *testing.T) {
	s, _ := newTestStore(t)
	if _, err := s.addMessage(Message{ID: "m1", ThreadKey: 7, Sender: 2, TS: 1000, Text: "hi"}); err != nil {
		t.Fatal(err)
	}
	want := []string{"\u2764\ufe0f", "\u2764\ufe0f", "\u2764\ufe0f\u200d\U0001f525", "😆", "👍🏽"}
	for i, sent := range []string{"\u2764", "\u2764\ufe0f", "\u2764\u200d\U0001f525", "😆", "👍🏽"} {
		if _, err := s.setReaction("m1", int64(i), sent); err != nil {
			t.Fatal(err)
		}
	}
	m, ok := s.message("m1")
	if !ok || len(m.Reactions) != len(want) {
		t.Fatalf("message: ok=%v reactions=%+v", ok, m.Reactions)
	}
	for _, r := range m.Reactions {
		if r.Emoji != want[r.Actor] {
			t.Errorf("reaction %d: got %+q, want %+q", r.Actor, r.Emoji, want[r.Actor])
		}
	}

	if err := s.upsertThread(Thread{Key: 7, Emoji: "\u2764"}); err != nil {
		t.Fatal(err)
	}
	if th, err := s.thread(7); err != nil || th.Emoji != "\u2764\ufe0f" {
		t.Errorf("thread emoji: err=%v got %+q", err, th.Emoji)
	}
}

// Verify batched Store.threads() and Store.thread() match the exact semantics of
// the legacy correlated-subquery query across nicknames, unread slop, unnamed/unpictured
// groups, empty-name contacts with pictures, 1:1 E2EE threads, and readers.
func TestThreadsBatchParity(t *testing.T) {
	s, db := newTestStore(t)

	// Contacts (me = 1)
	s.upsertContact(1, "Me Myself", "https://pic/me")
	s.upsertContact(2, "Alice Smith", "https://pic/alice")
	s.upsertContact(3, "Bob Jones", "")
	s.upsertContact(4, "Carol Lee", "https://pic/carol")
	s.upsertContact(5, "Dave Kim", "https://pic/dave")
	s.upsertContact(6, "Eve Park", "https://pic/eve")
	s.upsertContact(7, "", "https://pic/nameless") // empty name, has picture -> sorts first for MemberPics!

	// 1) 1:1 with participant nickname overriding contact name; own last msg within 1s slop -> read
	s.upsertThread(Thread{Key: 2, Type: 1, LastActivity: 5600, LastRead: 0, Emoji: "🔥"})
	s.addParticipant(2, 2, "Ali", 5000)
	s.addMessage(Message{ID: "m1", ThreadKey: 2, Sender: 1, TS: 5000, Text: "mine"})

	// 2) E2EE 1:1 without name or contact -> must NOT populate Members/MemberPics; activity >1s ahead -> unread
	s.upsertThread(Thread{Key: 99, Type: 15, LastActivity: 9000, LastRead: 1000})
	s.addMessage(Message{ID: "m2", ThreadKey: 99, Sender: 1, TS: 5000, Text: "old"})

	// 3) Unnamed & unpictured group with >4 members across participants + messages + me + nameless-with-pic
	s.upsertThread(Thread{Key: 200, Type: 2, LastActivity: 8000, LastRead: 7000})
	s.addParticipant(200, 1, "", 0)
	s.addParticipant(200, 2, "", 7500)                                                       // Alice Smith, pic
	s.addParticipant(200, 3, "", 0)                                                          // Bob Jones, no pic
	s.addParticipant(200, 7, "", 0)                                                          // "", pic -> sorts first!
	s.addMessage(Message{ID: "g1", ThreadKey: 200, Sender: 4, TS: 7500, Text: "from carol"}) // Carol Lee (not in participants)
	s.addMessage(Message{ID: "g2", ThreadKey: 200, Sender: 5, TS: 7600, Text: "from dave"})  // Dave Kim
	s.addMessage(Message{ID: "g3", ThreadKey: 200, Sender: 6, TS: 7700, Text: "from eve"})   // Eve Park (5th -> cut off)

	// 4) Named group without picture -> Members nil, MemberPics populated (max 2)
	s.upsertThread(Thread{Key: 201, Name: "Project", Type: 16, LastActivity: 6000, LastRead: 6000})
	s.addParticipant(201, 4, "", 6000)
	s.addParticipant(201, 5, "", 0)
	s.addParticipant(201, 6, "", 0)

	// 5) Unnamed group WITH picture -> Members populated, MemberPics nil; no messages -> stays unread
	s.upsertThread(Thread{Key: 202, Picture: "https://pic/grp", Type: 2, LastActivity: 4000, LastRead: 1000})
	s.addParticipant(202, 2, "", 0)
	s.addParticipant(202, 3, "", 0)

	// 6) Read chat whose Meta last_activity jumped +400ms after reading
	s.upsertThread(Thread{Key: 3, Type: 1, LastActivity: 3400, LastRead: 3000})
	s.addMessage(Message{ID: "m3", ThreadKey: 3, Sender: 3, TS: 3000, Text: "hi"})

	// Reference legacy query (exact original correlated-subquery SQL)
	const legacyMemberIDs = `(SELECT contact_id AS id FROM participants WHERE thread_key=t.key
		UNION SELECT sender FROM messages WHERE thread_key=t.key) p`
	const legacyQuery = `SELECT t.key, CASE WHEN t.name!='' THEN t.name
			ELSE coalesce(nullif((SELECT nickname FROM participants WHERE thread_key=t.key AND contact_id=t.key),''), c.name, '') END,
		t.type, t.snippet, t.last_activity,
		CASE WHEN t.last_read < t.last_activity
				AND EXISTS (SELECT 1 FROM messages WHERE thread_key=t.key AND ts >= t.last_activity - 1000)
				AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_key=t.key AND ts > t.last_read AND sender!=?1)
			THEN t.last_activity ELSE t.last_read END,
		CASE WHEN t.picture!='' THEN t.picture ELSE coalesce(c.picture,'') END, t.emoji,
		CASE WHEN t.name='' AND coalesce(c.name,'')='' AND t.type NOT IN (1, 15) THEN
			coalesce((SELECT group_concat(substr(pc.name, 1, instr(pc.name||' ', ' ')-1), char(10))
				FROM (SELECT cc.name FROM ` + legacyMemberIDs + ` JOIN contacts cc ON cc.id=p.id
					WHERE p.id!=?1 AND cc.name!='' ORDER BY cc.name LIMIT 4) pc), '')
		ELSE '' END,
		CASE WHEN t.picture='' AND coalesce(c.picture,'')='' AND t.type NOT IN (1, 15) THEN
			coalesce((SELECT group_concat(pp.picture, char(10))
				FROM (SELECT cc.picture FROM ` + legacyMemberIDs + ` JOIN contacts cc ON cc.id=p.id
					WHERE p.id!=?1 AND cc.picture!='' ORDER BY cc.name LIMIT 2) pp), '')
		ELSE '' END
		FROM threads t LEFT JOIN contacts c ON c.id=t.key ORDER BY t.last_activity DESC`

	readers := map[int64][]Reader{}
	s.loadReaders(0, readers)
	rows, err := db.Query(legacyQuery, int64(1))
	if err != nil {
		t.Fatal(err)
	}
	var want []Thread
	for rows.Next() {
		var th Thread
		var members, pics string
		if err := rows.Scan(&th.Key, &th.Name, &th.Type, &th.Snippet, &th.LastActivity, &th.LastRead, &th.Picture, &th.Emoji, &members, &pics); err != nil {
			rows.Close()
			t.Fatal(err)
		}
		if members != "" {
			th.Members = strings.Split(members, "\n")
		}
		if pics != "" {
			th.MemberPics = strings.Split(pics, "\n")
		}
		th.Readers = readers[th.Key]
		want = append(want, th)
	}
	rows.Close()

	got, err := s.threads()
	if err != nil {
		t.Fatal(err)
	}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("threads() mismatch vs legacy SQL:\n got: %#v\nwant: %#v", got, want)
	}

	// Spot-check key invariants explicitly
	byKey := map[int64]Thread{}
	for _, th := range got {
		byKey[th.Key] = th
		single, err := s.thread(th.Key)
		if err != nil {
			t.Fatalf("thread(%d): %v", th.Key, err)
		}
		if !reflect.DeepEqual(single, th) {
			t.Fatalf("thread(%d) mismatch vs threads():\n single: %#v\n  batch: %#v", th.Key, single, th)
		}
	}
	if byKey[2].Name != "Ali" || byKey[2].LastRead != 5600 {
		t.Fatalf("thread 2 unexpected: %+v", byKey[2])
	}
	if byKey[99].LastRead != 1000 || len(byKey[99].Members) != 0 || len(byKey[99].MemberPics) != 0 {
		t.Fatalf("thread 99 unexpected: %+v", byKey[99])
	}
	if !reflect.DeepEqual(byKey[200].Members, []string{"Alice", "Bob", "Carol", "Dave"}) {
		t.Fatalf("thread 200 members = %v", byKey[200].Members)
	}
	if !reflect.DeepEqual(byKey[200].MemberPics, []string{"https://pic/nameless", "https://pic/alice"}) {
		t.Fatalf("thread 200 memberPics = %v", byKey[200].MemberPics)
	}
	if byKey[200].LastRead != 7000 {
		t.Fatalf("thread 200 should stay unread (other wrote at 7500..7700): %+v", byKey[200])
	}
	if len(byKey[201].Members) != 0 || !reflect.DeepEqual(byKey[201].MemberPics, []string{"https://pic/carol", "https://pic/dave"}) {
		t.Fatalf("thread 201 unexpected: %+v", byKey[201])
	}
	if !reflect.DeepEqual(byKey[202].Members, []string{"Alice", "Bob"}) || len(byKey[202].MemberPics) != 0 || byKey[202].LastRead != 1000 {
		t.Fatalf("thread 202 unexpected: %+v", byKey[202])
	}
	if byKey[3].LastRead != 3400 {
		t.Fatalf("thread 3 should stay read within 1s slop: %+v", byKey[3])
	}
}

func TestMessagePageAndReceiptFields(t *testing.T) {
	s, db := newTestStore(t)
	defer db.Close()
	for _, m := range []Message{
		{ID: "old", ThreadKey: 7, Sender: 2, TS: 1, Text: "first"},
		{ID: "ls", ThreadKey: 7, Sender: 3, TS: 2, Text: "second", ReplyTo: "old"},
		{ID: "own", ThreadKey: 7, Sender: 1, TS: 3, Text: "mine"},
		{ID: "wa", ThreadKey: 7, Sender: 4, TS: 4, E2EE: true, Text: "👋 hi", ReplyTo: "ls", Effects: []Effect{{3, 2, "🎉"}}},
	} {
		if _, err := s.addMessage(m); err != nil {
			t.Fatal(err)
		}
	}
	s.setLastRead(7, 1)
	unread, err := s.unreadFrom(7, 4)
	want := []receiptMessage{{"ls", 3, 2, false}, {"wa", 4, 4, true}}
	if err != nil || !reflect.DeepEqual(unread, want) {
		t.Fatalf("unread %v, %v", unread, err)
	}
	for _, r := range want {
		m, ok := s.messageTarget(r.ID)
		if !ok || m.ID != r.ID || m.ThreadKey != 7 || m.Sender != r.Sender || m.E2EE != r.E2EE {
			t.Fatalf("target for %s: %+v", r.ID, m)
		}
	}
	page, err := s.messages(7, 5, "", 4, nil)
	if err != nil || len(page) != 4 {
		t.Fatalf("page size %d, %v", len(page), err)
	}
	if page[1].Reply == nil || page[1].Reply.Text != "first" || page[3].Reply == nil || page[3].Reply.Text != "second" || page[2].Reply != nil || len(page[2].Effects) != 0 {
		t.Fatalf("reply or effect leaked across rows: %+v", page)
	}
}

func TestRefreshAttachment(t *testing.T) {
	s, db := newTestStore(t)
	defer db.Close()
	m := Message{ID: "img", ThreadKey: 7, Sender: 2, TS: 1, Media: []Media{{Kind: "image", URL: "original"}}}
	if _, err := s.addMessage(m); err != nil {
		t.Fatal(err)
	}
	m.Media[0].URL = "renewed"
	if changed, err := s.addMessage(m); err != nil || changed {
		t.Fatalf("URL refresh changed message: %v, %v", changed, err)
	}
	if a, ok := s.attachment("img", 0); !ok || a.URL != "renewed" {
		t.Fatalf("attachment %+v", a)
	}
	for _, i := range []int{-1, 1} {
		if _, ok := s.attachment("img", i); ok {
			t.Fatalf("accepted index %d", i)
		}
	}
	m.Media = nil
	if changed, err := s.addMessage(m); err != nil || !changed {
		t.Fatalf("attachment removal: %v, %v", changed, err)
	}
	if _, ok := s.attachment("img", 0); ok {
		t.Fatal("removed attachment still available")
	}
}

func TestEffectWordsUseNewestSpellingAndUTF16(t *testing.T) {
	s, db := newTestStore(t)
	defer db.Close()
	for _, m := range []Message{
		{ID: "a", ThreadKey: 7, TS: 1, Text: "Hi all", Effects: []Effect{{0, 2, "🙂"}, {3, 3, "🌍"}}},
		{ID: "b", ThreadKey: 7, TS: 2, Text: "👋 HI", Effects: []Effect{{3, 2, "🎉"}}},
	} {
		if _, err := s.addMessage(m); err != nil {
			t.Fatal(err)
		}
	}
	words, err := s.effectWords(7)
	if err != nil || !reflect.DeepEqual(words, []EffectWord{{"HI", "🎉"}, {"all", "🌍"}}) {
		t.Fatalf("effect words %v, %v", words, err)
	}
}

func TestQueuedReadLeavesNewArrivalsUnread(t *testing.T) {
	c, s := testCore(t, nil)
	for _, m := range []Message{
		{ID: "shown", ThreadKey: 7, Sender: 2, TS: 10},
		{ID: "arrived", ThreadKey: 7, Sender: 2, TS: 20, E2EE: true},
	} {
		if _, err := s.addMessage(m); err != nil {
			t.Fatal(err)
		}
	}
	got, err := s.unreadFrom(7, 10)
	if err != nil || len(got) != 1 || got[0].ID != "shown" {
		t.Fatalf("receipts: %v, %v", got, err)
	}
	c.markSeenLocally(7, 10)
	got, err = s.unreadFrom(7, 20)
	if err != nil || len(got) != 1 || got[0].ID != "arrived" {
		t.Fatalf("remaining unread: %v, %v", got, err)
	}
}
