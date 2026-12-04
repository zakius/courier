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
