package main

import (
	"database/sql"
	"testing"

	_ "github.com/mattn/go-sqlite3"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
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
		page, err := s.messages(7, before, beforeID, 2)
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

// A catch-up page that doesn't reach what's stored leaves a hole to fill;
// one that meets it, or that is plain older history, doesn't.
func TestLeavesGap(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	c := &Core{store: s}
	if _, err := s.addMessage(Message{ID: "old", ThreadKey: 7, Sender: 2, TS: 1000}); err != nil {
		t.Fatal(err)
	}
	page := func(more bool, ids ...string) *table.UpsertMessages {
		u := &table.UpsertMessages{Range: &table.LSInsertNewMessageRange{ThreadKey: 7, HasMoreBefore: more}}
		for i, id := range ids {
			u.Messages = append(u.Messages, &table.WrappedMessage{LSInsertMessage: &table.LSInsertMessage{MessageId: id, ThreadKey: 7, TimestampMs: int64(2000 + i)}})
		}
		return u
	}
	if id, _, ok := c.leavesGap(page(true, "n1", "n2")); !ok || id != "n1" {
		t.Fatal("catch-up page past a hole:", id, ok)
	}
	if _, _, ok := c.leavesGap(page(false, "n1", "n2")); ok {
		t.Fatal("start of the thread")
	}
	met := page(true, "n1")
	met.Messages = append(met.Messages, &table.WrappedMessage{LSInsertMessage: &table.LSInsertMessage{MessageId: "old", ThreadKey: 7, TimestampMs: 1000}})
	if _, _, ok := c.leavesGap(met); ok {
		t.Fatal("page meets what's stored")
	}
	older := &table.UpsertMessages{Range: &table.LSInsertNewMessageRange{ThreadKey: 7, HasMoreBefore: true},
		Messages: []*table.WrappedMessage{{LSInsertMessage: &table.LSInsertMessage{MessageId: "older", ThreadKey: 7, TimestampMs: 500}}}}
	if _, _, ok := c.leavesGap(older); ok {
		t.Fatal("older history")
	}
}

// After a reconnect, each thread that got messages since the drop is checked
// from its oldest new one back.
func TestCatchUp(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	c := &Core{store: s}
	c.gapOnce.Do(func() { // no worker: the test reads the queue
		c.gapQueue = make(chan gapFill, 10)
		c.gapQueued = map[int64]bool{}
	})
	for _, m := range []Message{{ID: "a", ThreadKey: 7, TS: 1000}, {ID: "b", ThreadKey: 8, TS: 900}} {
		s.addMessage(m)
	}
	since := s.newestLS()
	for _, m := range []Message{{ID: "n2", ThreadKey: 7, TS: 3000}, {ID: "n1", ThreadKey: 7, TS: 2000}} {
		s.addMessage(m)
	}
	c.catchUp(since)
	if len(c.gapQueue) != 1 {
		t.Fatal("queued", len(c.gapQueue))
	}
	if g := <-c.gapQueue; g.key != 7 || g.id != "n1" {
		t.Fatal(g)
	}
	c.catchUp(0)
	if len(c.gapQueue) != 0 {
		t.Fatal("no drop, nothing to check")
	}
}
