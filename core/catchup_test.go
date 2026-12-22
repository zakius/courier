package main

import (
	"context"
	"database/sql"
	"fmt"
	"math"
	"slices"
	"testing"
	"testing/synctest"
	"time"

	_ "github.com/mattn/go-sqlite3"
	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/securehistory"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/types/events"
)

func testCore(t *testing.T, emit func(Event)) (*Core, *Store) {
	t.Helper()
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	t.Cleanup(func() { db.Close() })
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	if emit == nil {
		emit = func(Event) {}
	}
	c := &Core{store: s, emit: emit, wake: make(chan struct{}, 1)}
	c.cli.Store(&messagix.Client{})
	return c, s
}

func msgIDs(ms []Message) []string {
	out := make([]string, len(ms))
	for i, m := range ms {
		out[i] = m.ID
	}
	return out
}

func lsPageTable(key int64, moreBefore bool, msgs ...Message) *table.LSTable {
	rng := &table.LSInsertNewMessageRange{ThreadKey: key, HasMoreBefore: moreBefore}
	ups := make([]*table.LSUpsertMessage, len(msgs))
	for i, m := range msgs {
		ups[i] = &table.LSUpsertMessage{
			ThreadKey: key, MessageId: m.ID, TimestampMs: m.TS, SenderId: m.Sender, Text: m.Text,
		}
		if rng.MinTimestampMs == 0 || m.TS < rng.MinTimestampMs {
			rng.MinTimestampMs, rng.MinMessageId = m.TS, m.ID
		}
		if m.TS > rng.MaxTimestampMs {
			rng.MaxTimestampMs, rng.MaxMessageId = m.TS, m.ID
		}
	}
	return &table.LSTable{LSInsertNewMessageRange: []*table.LSInsertNewMessageRange{rng}, LSUpsertMessage: ups}
}

func TestNextBehindAndLiveSync(t *testing.T) {
	c, s := testCore(t, nil)
	// Bare resync insert (while !lsReady) leaves last_activity > synced_activity without a gap.
	s.upsertThread(Thread{Key: 1, Type: 2, LastActivity: 1000})
	s.addMessage(Message{ID: "m1", ThreadKey: 1, TS: 1000})
	s.markSyncedActivity(1, 1000)
	c.handleTable(&table.LSTable{
		LSDeleteThenInsertThread: []*table.LSDeleteThenInsertThread{{ThreadKey: 1, ThreadType: 2, LastActivityTimestampMs: 5000}},
		LSInsertMessage:          []*table.LSInsertMessage{{ThreadKey: 1, MessageId: "m5", TimestampMs: 5000, Text: "resync"}},
	})
	if g, ok := s.activeGapAtOrBefore(1, math.MaxInt64, "", func(int64, gapMark) bool { return true }); ok {
		t.Fatalf("bare resync insert created gap: %+v", g)
	}

	// Live thread-row updates (reactions/admin events) on caught-up chats advance synced_activity;
	// resync updates (SyncStatusResync), anything in the resync window after one, and updates
	// on already-behind chats keep them behind.
	c.lsReady.set(true)
	s.upsertThread(Thread{Key: 2, Type: 2, LastActivity: 4000})
	s.addMessage(Message{ID: "m2", ThreadKey: 2, TS: 4000})
	s.markSyncedActivity(2, 4000)
	c.handleTable(&table.LSTable{
		LSUpdateOrInsertThread: []*table.LSUpdateOrInsertThread{{ThreadKey: 2, ThreadType: 2, LastActivityTimestampMs: 4500}},
	})
	s.upsertThread(Thread{Key: 3, Type: 2, LastActivity: 4000})
	s.addMessage(Message{ID: "m3", ThreadKey: 3, TS: 4000})
	s.markSyncedActivity(3, 4000)
	// Chat 9's resync brings only its newest message, no thread row: the hole must stay visible.
	s.upsertThread(Thread{Key: 9, Type: 2, LastActivity: 4000})
	s.addMessage(Message{ID: "m9", ThreadKey: 9, TS: 4000})
	s.markSyncedActivity(9, 4000)
	// Chat 8's newest message comes in a later page of the same resync, which looks live.
	s.upsertThread(Thread{Key: 8, Type: 2, LastActivity: 4000})
	s.addMessage(Message{ID: "m8", ThreadKey: 8, TS: 4000})
	s.markSyncedActivity(8, 4000)
	c.handleTable(&table.LSTable{
		LSExecuteFirstBlockForSyncTransactionV4: []*table.LSExecuteFirstBlockForSyncTransactionV4{{SyncStatus: table.SyncStatusResync}},
		LSUpdateOrInsertThread:                  []*table.LSUpdateOrInsertThread{{ThreadKey: 3, ThreadType: 2, LastActivityTimestampMs: 4600}},
		LSInsertMessage:                         []*table.LSInsertMessage{{ThreadKey: 9, MessageId: "m9b", TimestampMs: 4700}},
	})
	c.handleTable(&table.LSTable{
		LSInsertMessage: []*table.LSInsertMessage{{ThreadKey: 8, MessageId: "m8b", TimestampMs: 4650}},
	})
	c.resyncUntil.Store(0) // the window has passed; what follows is live
	c.handleTable(&table.LSTable{
		LSUpdateOrInsertThread: []*table.LSUpdateOrInsertThread{{ThreadKey: 1, ThreadType: 2, LastActivityTimestampMs: 5500}},
		LSInsertMessage:        []*table.LSInsertMessage{{ThreadKey: 1, MessageId: "m5b", TimestampMs: 5500}},
	})

	// Live E2EE thread-row updates advance synced_activity only when e2eeSynced is true.
	s.upsertThread(Thread{Key: 6, Type: 15, LastActivity: 4000})
	s.addMessage(Message{ID: "e6", ThreadKey: 6, TS: 4000, E2EE: true})
	s.markSyncedActivity(6, 4000)
	c.handleTable(&table.LSTable{
		LSUpdateOrInsertThread: []*table.LSUpdateOrInsertThread{{ThreadKey: 6, ThreadType: 15, LastActivityTimestampMs: 7000}},
	})
	c.e2eeSynced.Store(true)
	s.upsertThread(Thread{Key: 7, Type: 15, LastActivity: 4000})
	s.addMessage(Message{ID: "e7", ThreadKey: 7, TS: 4000, E2EE: true})
	s.markSyncedActivity(7, 4000)
	s.addMessage(Message{ID: "e7b", ThreadKey: 7, TS: 5000, E2EE: true, live: true})
	c.handleTable(&table.LSTable{
		LSUpdateOrInsertThread: []*table.LSUpdateOrInsertThread{{ThreadKey: 7, ThreadType: 15, LastActivityTimestampMs: 7500}},
	})

	// E2EE within 1s slop vs behind
	s.upsertThread(Thread{Key: 4, Type: 15, LastActivity: 6485})
	s.addMessage(Message{ID: "e4", ThreadKey: 4, TS: 6000, E2EE: true})
	s.upsertThread(Thread{Key: 5, Type: 15, LastActivity: 9000})
	s.addMessage(Message{ID: "e5", ThreadKey: 5, TS: 6000, E2EE: true})
	// Fill top 25 with caught-up chats so ancient empty chat 200 falls outside.
	for i := int64(10); i < 35; i++ {
		ts := 2000 + i
		s.upsertThread(Thread{Key: i, Type: 2, LastActivity: ts})
		s.addMessage(Message{ID: fmt.Sprintf("fill-%d", i), ThreadKey: i, TS: ts})
		s.markSyncedActivity(i, ts)
	}
	s.upsertThread(Thread{Key: 100, Type: 2, LastActivity: 8000}) // empty inside top 25
	s.upsertThread(Thread{Key: 200, Type: 2, LastActivity: 100})  // empty outside top 25
	s.upsertThread(Thread{Key: 201, Type: 2, LastActivity: 500})  // active behind outside top 25
	s.addMessage(Message{ID: "m201", ThreadKey: 201, TS: 200})
	s.upsertThread(Thread{Key: 999, Type: 6, LastActivity: 99999}) // folder row

	// Open chat (even ancient empty chat 200) always wins nextBehind; otherwise newest activity first.
	if k, e2ee, ok := s.nextBehind(200, true, true, nil); !ok || k != 200 || e2ee {
		t.Fatalf("open ancient chat = (%d, %v, %v), want (200, false, true)", k, e2ee, ok)
	}
	var order []int64
	for {
		k, _, ok := s.nextBehind(0, true, true, nil)
		if !ok {
			break
		}
		order = append(order, k)
		act, _ := s.threadActivity(k)
		s.markSyncedActivity(k, act)
	}
	if want := []int64{5, 100, 6, 1, 9, 8, 3, 201}; !slices.Equal(order, want) {
		t.Fatalf("behind order = %v, want %v", order, want)
	}
}

// Upgrading from a pre-catchup DB seeds synced_activity = last_activity so
// existing chats don't trigger a refetch burst.
func TestMigrationSeedsSyncedActivity(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	defer db.Close()
	if _, err := db.Exec(schema); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 14; i++ {
		if _, err := db.Exec(migrations[i]); err != nil {
			t.Fatalf("migration %d: %v", i, err)
		}
		db.Exec(fmt.Sprintf(`PRAGMA user_version = %d`, i+1))
	}
	db.Exec(`INSERT INTO threads (key, type, last_activity) VALUES (7, 2, 5000)`)
	db.Exec(`INSERT INTO messages (id, thread_key, sender, ts, text) VALUES ('m1', 7, 2, 1000, 'old')`)

	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	if act, synced := s.threadActivity(7); act != 5000 || synced != 5000 {
		t.Fatalf("seeded activity/synced = %d/%d, want 5000/5000", act, synced)
	}
	if k, _, ok := s.nextBehind(0, true, true, nil); ok {
		t.Fatalf("upgrade caused refetch burst: thread %d", k)
	}
}

func TestGapPagingAndDeadGaps(t *testing.T) {
	var emitted []string
	c, s := testCore(t, func(e Event) {
		if e.Type == "message" && e.Message != nil {
			emitted = append(emitted, e.Message.ID)
		}
	})
	c.lsReady.set(true)

	s.upsertThread(Thread{Key: 7, Type: 2, LastActivity: 600})
	s.addMessage(Message{ID: "m1", ThreadKey: 7, Sender: 2, TS: 100})
	s.addMessage(Message{ID: "m2", ThreadKey: 7, Sender: 2, TS: 101})

	// Unsent oldest message must not become the gap anchor.
	tbl := lsPageTable(7, true, Message{ID: "m6", TS: 600}, Message{ID: "m5", TS: 500})
	tbl.LSUpsertMessage = append(tbl.LSUpsertMessage, &table.LSUpsertMessage{
		ThreadKey: 7, MessageId: "unsent", TimestampMs: 450, IsUnsent: true,
	})
	c.handleTable(tbl)
	if g, ok := s.activeGapAtOrBefore(7, math.MaxInt64, "", c.canFetchGap); !ok || g.BeforeID != "m5" {
		t.Fatalf("gap = %+v %v, want m5", g, ok)
	}
	if ms, _ := s.messages(7, math.MaxInt64, "", 100, c.canFetchGap); !slices.Equal(msgIDs(ms), []string{"m5", "m6"}) {
		t.Fatalf("newest run = %v, want [m5 m6]", msgIDs(ms))
	}

	// Re-fetching an overlapping latest page preserves the gap at m5 (exclusive >).
	c.handleTable(lsPageTable(7, true, Message{ID: "m5", TS: 500}, Message{ID: "m6", TS: 600}, Message{ID: "m7", TS: 700}))
	if g, ok := s.activeGapAtOrBefore(7, math.MaxInt64, "", c.canFetchGap); !ok || g.BeforeID != "m5" {
		t.Fatalf("gap at m5 lost: %+v %v", g, ok)
	}

	// Offline mode ignores all gaps.
	c.offline = true
	if ms, _ := s.messages(7, math.MaxInt64, "", 100, c.canFetchGap); !slices.Equal(msgIDs(ms), []string{"m1", "m2", "m5", "m6", "m7"}) {
		t.Fatalf("offline messages = %v, want all stored", msgIDs(ms))
	}
	c.offline = false

	// Both LS and E2EE gaps stop hiding stored history after maxPageTries failed attempts,
	// and E2EE gaps aren't fetchable until e2eeSynced is set.
	c.pageTry(false, 7, 500, "m5", true)
	c.pageTry(false, 7, 500, "m5", true)
	if ms, _ := s.messages(7, 500, "m5", 100, c.canFetchGap); !slices.Equal(msgIDs(ms), []string{"m1", "m2"}) {
		t.Fatalf("dead LS gap hid history: %v", msgIDs(ms))
	}
	c.historyDev = &securehistory.Device{ID: "dev1"}
	s.addMessage(Message{ID: "e1", ThreadKey: 11, TS: 100, E2EE: true})
	s.addMessage(Message{ID: "e5", ThreadKey: 11, TS: 500, E2EE: true})
	s.setGap(11, gapMark{BeforeTS: 500, BeforeID: "e5", E2EE: true})
	if c.canFetchGap(11, gapMark{BeforeTS: 500, BeforeID: "e5", E2EE: true}) {
		t.Fatal("E2EE gap fetchable before OfflineSyncCompleted")
	}
	c.handleE2EE(&events.OfflineSyncCompleted{})
	if !c.canFetchGap(11, gapMark{BeforeTS: 500, BeforeID: "e5", E2EE: true}) {
		t.Fatal("E2EE gap not fetchable after OfflineSyncCompleted")
	}
	c.pageTry(true, 11, 500, "e5", true)
	c.pageTry(true, 11, 500, "e5", true)
	if ms, _ := s.messages(11, math.MaxInt64, "", 100, c.canFetchGap); !slices.Equal(msgIDs(ms), []string{"e1", "e5"}) {
		t.Fatalf("dead E2EE gap hid history: %v", msgIDs(ms))
	}

	// Reconnect clears dead pageTries; filling a hole emits the newly fetched rows.
	c.handleMeta(c.client(), nil, &messagix.ReconnectedEvent{})
	if !c.canFetchGap(7, gapMark{BeforeTS: 500, BeforeID: "m5"}) {
		t.Fatal("ReconnectedEvent did not clear pageTries")
	}
	emitted = nil
	c.handleTable(lsPageTable(7, true, Message{ID: "m3", TS: 300}, Message{ID: "m4", TS: 400}))
	if !slices.Equal(emitted, []string{"m3", "m4"}) {
		t.Fatalf("filled hole emitted = %v, want [m3 m4]", emitted)
	}

	// LSUpdateExistingMessageRange's bool2 && !bool3 is ambiguous and never clears gaps.
	c.handleTable(&table.LSTable{
		LSUpdateExistingMessageRange: []*table.LSUpdateExistingMessageRange{{
			ThreadKey: 7, TimestampMS: 300, UnknownBool2: true, UnknownBool3: false,
		}},
	})
	if g, ok := s.activeGapAtOrBefore(7, 500, "m5", c.canFetchGap); !ok || g.BeforeID != "m3" {
		t.Fatalf("range update cleared gap: %+v %v", g, ok)
	}

	// Out-of-order open/close calls are ordered by seq.
	c.openChat(7, 6)
	c.openChat(0, 5) // stale close arriving late must be ignored
	if got := c.lastOpened.Load(); got != 7 {
		t.Fatalf("stale close overwrote lastOpened: got %d, want 7", got)
	}
	c.openChat(0, 7)
	if got := c.lastOpened.Load(); got != 0 {
		t.Fatalf("newer close did not clear lastOpened: got %d", got)
	}
}

func TestPickWorkPrioritiesAndCaps(t *testing.T) {
	c, s := testCore(t, nil)
	c.historyDev = &securehistory.Device{ID: "dev1"}
	now := time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC).UnixMilli()
	day := int64(24 * time.Hour / time.Millisecond)

	seed := func(key, typ, act, oldestTS int64, h historyState) {
		s.upsertThread(Thread{Key: key, Type: typ, LastActivity: act})
		s.markSyncedActivity(key, act)
		s.setHistory(key, h)
		if oldestTS > 0 {
			s.addMessage(Message{ID: fmt.Sprintf("old-%d", key), ThreadKey: key, Sender: 2, TS: oldestTS, E2EE: typ == 15})
		}
	}

	// Group 1 candidate (open chat): oldest message > 1y AND >= 250 pages, still uncapped while open.
	seed(1, 2, now-10*day, now-500*day, historyState{Pages: 300})
	s.setGap(1, gapMark{BeforeTS: now - 20*day, BeforeID: "g1a"})
	s.setGap(1, gapMark{BeforeTS: now - 5*day, BeforeID: "g1b"})
	// Group 2 (user wrote within last 7 days): chat 2 has a gap, chat 3 has E2EE crawl, chat 4 hit 250-page cap.
	seed(2, 2, now-2*day, now-10*day, historyState{})
	s.addMessage(Message{ID: "me2", ThreadKey: 2, Sender: 1, TS: now - 2*day})
	s.setGap(2, gapMark{BeforeTS: now - 3*day, BeforeID: "g2"})
	seed(3, 15, now-1*day, now-4*day, historyState{})
	s.addMessage(Message{ID: "me3", ThreadKey: 3, Sender: 1, TS: now - 1*day, E2EE: true})
	seed(4, 2, now-1*day, now-2*day, historyState{Pages: bgMaxPages})
	s.addMessage(Message{ID: "me4", ThreadKey: 4, Sender: 1, TS: now - 1*day})
	s.setGap(4, gapMark{BeforeTS: now - day, BeforeID: "g4"}) // capped by bgMaxPages in background
	// Group 3 (other chats): chat 5 newer oldest-message than chat 6; chat 7 older than 1 year (capped).
	seed(5, 2, now-30*day, now-35*day, historyState{})
	seed(6, 15, now-60*day, now-65*day, historyState{})
	seed(7, 2, now-400*day, now-400*day, historyState{})
	// Behind chat 8 (Priority 0 latest-page refresh).
	s.upsertThread(Thread{Key: 8, Type: 2, LastActivity: now - day})
	s.addMessage(Message{ID: "m8", ThreadKey: 8, Sender: 2, TS: now - 10*day})

	// Priority 0: behind chat 8 runs first; opening chat 1 jumps ahead by resetting synced_activity=0.
	if it := c.pickWork(now, true, true); it.kind != workRefresh || it.key != 8 {
		t.Fatalf("priority 0 = %+v, want refresh 8", it)
	}
	c.openChat(1, 1)
	if it := c.pickWork(now, true, true); it.kind != workRefresh || it.key != 1 || !it.open {
		t.Fatalf("open refresh = %+v, want open refresh 1", it)
	}
	s.markSyncedActivity(1, now)
	s.markSyncedActivity(8, now-day)
	s.markLSDone(8)

	// Group 1 (open chat 1): newest gap first (g1b), then uncapped crawl past 1y & 250 pages.
	if it := c.pickWork(now, true, true); it.kind != workGap || it.key != 1 || it.gap.BeforeID != "g1b" || !it.open {
		t.Fatalf("group 1 newest gap = %+v, want g1b", it)
	}
	s.clearGapsUpTo(1, false, now, maxMsgID)
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 1 || !it.open {
		t.Fatalf("group 1 uncapped crawl = %+v, want open crawl 1", it)
	}

	// Closing chat 1 moves to Group 2: gap in chat 2 first, then chat 3 (newest missing page), skipping chat 4 (250 pages).
	c.openChat(0, 2)
	if it := c.pickWork(now, true, true); it.kind != workGap || it.key != 2 || it.open {
		t.Fatalf("group 2 gap = %+v, want gap 2", it)
	}
	s.clearGapsUpTo(2, false, now, maxMsgID)
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 3 || !it.e2ee {
		t.Fatalf("group 2 newest crawl = %+v, want e2ee crawl 3", it)
	}
	s.setHistory(3, historyState{E2EEDone: true})
	s.markLSDone(2)

	// Group 3: chat 5 (now-35d) before chat 6 (now-65d); chat 7 (>1y) and chat 4 (>=250 pages) skipped.
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 5 {
		t.Fatalf("group 3 first = %+v, want crawl 5", it)
	}
	s.markLSDone(5)
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 6 || !it.e2ee {
		t.Fatalf("group 3 second = %+v, want e2ee crawl 6", it)
	}
	s.setHistory(6, historyState{E2EEDone: true})
	if it := c.pickWork(now, true, true); it.kind != workNone {
		t.Fatalf("expected workNone once only capped chats remain, got %+v", it)
	}
}

func TestNoBackfillExclusion(t *testing.T) {
	c, s := testCore(t, nil)
	c.lsReady.set(true)
	now := time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC).UnixMilli()
	day := int64(24 * time.Hour / time.Millisecond)

	if err := s.setJSON(noBackfillKey, []int64{7}); err != nil {
		t.Fatal(err)
	}
	s.upsertThread(Thread{Key: 7, Type: 2, LastActivity: now})
	s.addMessage(Message{ID: "m1", ThreadKey: 7, Sender: 1, TS: now - day})
	s.setGap(7, gapMark{BeforeTS: now - day, BeforeID: "m1"})

	// Excluded chat STILL gets Priority 0 latest-page catch-up when behind.
	if it := c.pickWork(now, true, false); it.kind != workRefresh || it.key != 7 {
		t.Fatalf("excluded behind chat = %+v, want workRefresh 7", it)
	}
	s.markSyncedActivity(7, now)

	// Excluded chat is NOT filled in background (Groups 2/3) and NOT even while open (Group 1).
	if it := c.pickWork(now, true, false); it.kind != workNone {
		t.Fatalf("excluded chat picked in background: %+v", it)
	}
	c.openChat(7, 1)
	s.markSyncedActivity(7, now) // simulate refresh finishing
	if it := c.pickWork(now, true, false); it.kind != workNone {
		t.Fatalf("excluded chat picked while open: %+v", it)
	}

	// Manual scroll-up paging still sees the gap for fetchOlder.
	if g, ok := s.activeGapAtOrBefore(7, now-day, "m1", c.canFetchGap); !ok || g.BeforeID != "m1" {
		t.Fatalf("manual scroll gap missing on excluded chat: %+v %v", g, ok)
	}
}

func TestHybridMovesHistoryAndArchiveCursor(t *testing.T) {
	c, s := testCore(t, nil)
	s.upsertThread(Thread{Key: 111, Type: 1, LastActivity: 100})
	s.addMessage(Message{ID: "ls1", ThreadKey: 111, TS: 100})
	s.setGap(111, gapMark{BeforeTS: 100, BeforeID: "ls1"})
	s.setHistory(111, historyState{LSDone: true, Pages: 7})

	s.upsertThread(Thread{Key: 222, Type: 15, LastActivity: 5000})
	s.setHistory(222, historyState{E2EEBefore: 3000, Pages: 3})
	if _, err := s.setHybrid(111, 222); err != nil {
		t.Fatal(err)
	}
	if g, ok := s.activeGapAtOrBefore(222, math.MaxInt64, "", func(int64, gapMark) bool { return true }); !ok || g.BeforeID != "ls1" {
		t.Fatalf("gap not migrated: %+v %v", g, ok)
	}
	if h := s.history(222); !h.LSDone || h.E2EEBefore != 3000 || h.Pages != 10 {
		t.Fatalf("history not merged on setHybrid: %+v", h)
	}
	if h := s.history(111); h.LSDone || h.Pages != 0 {
		t.Fatalf("old history row left behind on 111: %+v", h)
	}

	// Only crawl pages move the archive cursor: a catch-up page whose range
	// came back empty must not mark the archive done.
	c.applyArchivePage(222, nil, false, 0, false)
	if h := s.history(222); h.E2EEBefore != 3000 || h.Pages != 10 || h.E2EEDone {
		t.Fatalf("catch-up page moved the crawl: %+v", h)
	}
	c.applyArchivePage(222, nil, true, 2500, true)
	if h := s.history(222); h.E2EEBefore != 2500 || h.Pages != 11 || h.E2EEDone {
		t.Fatalf("archive cursor = %+v, want before=2500 pages=11 done=false", h)
	}
	c.applyArchivePage(222, nil, false, 0, true)
	if h := s.history(222); !h.E2EEDone || h.Pages != 12 {
		t.Fatalf("last crawl page = %+v, want done pages=12", h)
	}

	// Filling the gap at a crawl page's bottom is the crawl's next page.
	s.upsertThread(Thread{Key: 333, Type: 15, LastActivity: 9000})
	s.addMessage(Message{ID: "ls-old", ThreadKey: 333, TS: 100})
	s.setHistory(333, historyState{E2EEBefore: 4000})
	atCrawl := gapMark{BeforeTS: 5000, BeforeID: "e50", E2EE: true, Cursor: 4000}
	c.applyArchiveGap(333, atCrawl, nil, true, 3000)
	if h := s.history(333); h.E2EEBefore != 3000 || h.Pages != 1 {
		t.Fatalf("gap at crawl cursor = %+v, want before=3000 pages=1", h)
	}
	elsewhere := gapMark{BeforeTS: 8000, BeforeID: "e80", E2EE: true, Cursor: 7000}
	c.applyArchiveGap(333, elsewhere, nil, true, 6000)
	if h := s.history(333); h.E2EEBefore != 3000 || h.Pages != 2 {
		t.Fatalf("other gap moved the crawl: %+v", h)
	}
}

// A live E2EE message is stored at whole seconds; its archive copy carries
// milliseconds. The archive page must still join it, not open a gap.
func TestArchivePageJoinsSecondResolutionCopy(t *testing.T) {
	c, s := testCore(t, nil)
	s.addMessage(Message{ID: "e1", ThreadKey: 5, TS: 1000, E2EE: true})
	s.addMessage(Message{ID: "e5", ThreadKey: 5, TS: 12000, E2EE: true, live: true})
	c.reconcilePage(5, true, true, 12345, "e5", 13000, "e6", 11000)
	if g, ok := s.activeGapAtOrBefore(5, math.MaxInt64, "", func(int64, gapMark) bool { return true }); ok {
		t.Fatalf("spurious gap at the live copy: %+v", g)
	}
}

// A chat whose catch-up or E2EE crawl keeps failing is skipped after
// maxPageTries until reconnect, so it can't starve the others or the open chat.
func TestFailingItemsStopAfterMaxTries(t *testing.T) {
	c, s := testCore(t, nil)
	c.historyDev = &securehistory.Device{ID: "dev1"}
	now := time.Date(2026, 12, 3, 10, 0, 0, 0, time.UTC).UnixMilli()

	s.upsertThread(Thread{Key: 1, Type: 2, LastActivity: now - 1000})
	s.addMessage(Message{ID: "m1", ThreadKey: 1, Sender: 2, TS: now - 2000})
	s.upsertThread(Thread{Key: 2, Type: 2, LastActivity: now - 3000})
	s.addMessage(Message{ID: "m2", ThreadKey: 2, Sender: 2, TS: now - 4000})
	if it := c.pickWork(now, true, true); it.kind != workRefresh || it.key != 1 {
		t.Fatalf("first refresh = %+v, want 1", it)
	}
	c.pageTry(false, 1, 0, refreshTry, true)
	c.pageTry(false, 1, 0, refreshTry, true)
	c.openChat(1, 1)
	// Tries count per chat: new activity in a chat whose refresh never lands buys no more.
	s.upsertThread(Thread{Key: 1, Type: 2, LastActivity: now - 500})
	if it := c.pickWork(now, true, true); it.kind != workRefresh || it.key != 2 {
		t.Fatalf("after chat 1 failed twice = %+v, want refresh 2", it)
	}
	// E2EE reconnecting leaves Lightspeed tries alone.
	c.handleE2EE(&events.OfflineSyncCompleted{})
	if !c.pageTry(false, 1, 0, refreshTry, false) {
		t.Fatal("OfflineSyncCompleted cleared Lightspeed refresh tries")
	}

	// A refresh's page, even one arriving later over the socket, marks the chat
	// synced; an older page for the chat landing meanwhile doesn't.
	c.pageTry(false, 2, 0, refreshTry, true)
	c.refreshing.Store(int64(2), now-3000)
	c.handleTable(lsPageTable(2, true, Message{ID: "m2a", TS: now - 5000}))
	if act, synced := s.threadActivity(2); synced == act {
		t.Fatal("older page marked chat 2 synced")
	}
	c.handleTable(lsPageTable(2, true, Message{ID: "m2b", TS: now - 3500}, Message{ID: "m2", TS: now - 4000}))
	if act, synced := s.threadActivity(2); synced != act {
		t.Fatalf("refresh page left chat 2 behind: %d/%d", act, synced)
	}
	// A refresh that landed gives the chat its tries back, so opening it again refreshes.
	if c.pageTry(false, 2, 0, refreshTry, true) {
		t.Fatal("successful refresh still counted against chat 2")
	}

	// The E2EE catch-up marks synced only as far as the archive page reached.
	s.upsertThread(Thread{Key: 4, Type: 15, LastActivity: 9000})
	c.pageTry(true, 4, 0, refreshTry, true)
	c.markArchiveCaughtUp(4, 5000, 9000)
	if _, synced := s.threadActivity(4); synced != 5000+e2eeActivitySlop {
		t.Fatalf("partial archive page synced chat 4 to %d", synced)
	}
	if c.pageTry(true, 4, 0, refreshTry, true) == false {
		t.Fatal("partial catch-up reset chat 4's tries; it could loop")
	}
	c.clearPageTries(true)
	c.pageTry(true, 4, 0, refreshTry, true)
	c.markArchiveCaughtUp(4, 8500, 9000)
	if _, synced := s.threadActivity(4); synced != 9000 {
		t.Fatalf("full archive page synced chat 4 to %d, want 9000", synced)
	}
	if c.pageTry(true, 4, 0, refreshTry, true) {
		t.Fatal("caught-up chat 4 kept its used refresh try")
	}
	s.markSyncedActivity(4, 9000)

	// E2EE crawl tries are counted at the crawl cursor.
	s.clearGapsUpTo(2, false, now, maxMsgID)
	c.openChat(0, 2)
	s.markSyncedActivity(1, now)
	s.markLSDone(1)
	s.markLSDone(2)
	s.upsertThread(Thread{Key: 3, Type: 15, LastActivity: now - 5000})
	s.markSyncedActivity(3, now)
	s.setHistory(3, historyState{E2EEBefore: now - 6000})
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 3 || !it.e2ee {
		t.Fatalf("e2ee crawl = %+v, want crawl 3", it)
	}
	c.pageTry(true, 3, now-6000, e2eeCrawlTry, true)
	c.pageTry(true, 3, now-6000, e2eeCrawlTry, true)
	if it := c.pickWork(now, true, true); it.kind != workNone {
		t.Fatalf("failing e2ee crawl still picked: %+v", it)
	}
	c.handleE2EE(&events.OfflineSyncCompleted{}) // a reconnect retries it
	if it := c.pickWork(now, true, true); it.kind != workCrawl || it.key != 3 {
		t.Fatalf("e2ee crawl after reconnect = %+v, want crawl 3", it)
	}
}

// A confirmed send whose message never came back puts its chat up for a
// refresh, even one whose tries are used up; one that came back doesn't.
func TestFetchMissingEcho(t *testing.T) {
	c, s := testCore(t, nil)
	now := time.Date(2026, 12, 22, 16, 45, 0, 0, time.UTC).UnixMilli()
	s.upsertThread(Thread{Key: 1, Type: 2, LastActivity: now})
	s.addMessage(Message{ID: "photo", Otid: "43", ThreadKey: 1, Sender: 1, TS: now})
	s.markSyncedActivity(1, now)
	s.markLSDone(1)

	c.fetchMissingEcho(1, []*socket.SendMessageTask{{Otid: 43}})
	if it := c.pickWork(now, true, true); it.kind != workNone {
		t.Fatalf("send that came back = %+v, want no work", it)
	}

	c.pageTry(false, 1, 0, refreshTry, true)
	c.pageTry(false, 1, 0, refreshTry, true)
	c.fetchMissingEcho(1, []*socket.SendMessageTask{{Otid: 43}, {Otid: 42}})
	if it := c.pickWork(now, true, true); it.kind != workRefresh || it.key != 1 {
		t.Fatalf("send that didn't come back = %+v, want refresh 1", it)
	}
	select {
	case <-c.wake:
	default:
		t.Fatal("worker not woken")
	}
}

// A quick reaction change arrives as its own procedure call (rows as Meta
// sent them); a reset to the default leaves the emoji undefined.
func TestQuickReactionChange(t *testing.T) {
	c, s := testCore(t, nil)
	s.upsertThread(Thread{Key: 900, Type: 2})
	changes := []struct{ emoji, want string }{{`"🩵"`, "🩵"}, {`[9]`, ""}}
	for _, ch := range changes {
		resp := messagix.PublishResponseData{
			Payload: `{"step":[1,[5,"updateThreadCustomEmoji",[19,"900"],` + ch.emoji + `,[9]]]}`,
			Sp:      []string{"updateThreadCustomEmoji"},
		}
		tbl, err := resp.Parse(t.Context())
		if err != nil {
			t.Fatal(err)
		}
		c.handleTable(tbl)
		th, _ := s.thread(900)
		if th.Emoji != ch.want {
			t.Fatalf("after %s: emoji %q, want %q", ch.emoji, th.Emoji, ch.want)
		}
	}
}

func TestReplacedE2EESession(t *testing.T) {
	c, _ := testCore(t, nil)
	c.ctx = t.Context()
	c.online.set(true)
	old := &whatsmeow.Client{}
	c.sessionE2EE(old, &events.Connected{})
	c.sessionE2EE(old, &events.OfflineSyncCompleted{})
	if c.e2eeUp.isOpen() || c.e2eeSynced.Load() {
		t.Fatal("late events opened gates after logout")
	}
	c.e2eeUp.set(true)
	if _, err := c.waClient(); err == nil {
		t.Fatal("returned a missing client after gate opened")
	}
	current := &whatsmeow.Client{}
	c.e2ee.Store(current)
	c.sessionE2EE(old, &events.Disconnected{})
	if !c.e2eeUp.isOpen() {
		t.Fatal("old disconnect closed new session")
	}
}

func TestRetryWait(t *testing.T) {
	synctest.Test(t, func(t *testing.T) {
		c := &Core{ctx: t.Context(), wake: make(chan struct{}, 1)}
		c.wakeWorker()
		start := time.Now()
		if !c.retryWait(maxErrorBackoff) || time.Since(start) != maxErrorBackoff {
			t.Fatal("ordinary reconnect changed backoff")
		}
		ctx, cancel := context.WithCancel(t.Context())
		c.ctx = ctx
		cancel()
		if c.retryWait(maxErrorBackoff) {
			t.Fatal("shutdown didn't interrupt backoff")
		}
	})
}
