package main

import (
	"database/sql"
	"errors"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestMessagesBinRoundtrip(t *testing.T) {
	in := []Message{
		{
			ID:         "mid.1",
			Otid:       "999001",
			ThreadKey:  12345678901234,
			Sender:     42,
			SenderName: "Żółć 🎉",
			SenderPic:  "https://example.com/pic.jpg",
			TS:         1700000001000,
			Text:       "hello @world 🔥 café",
			E2EE:       true,
			Reply: &ReplyPreview{
				ID:         "mid.0",
				Sender:     7,
				SenderName: "Alice",
				Text:       "quoted 日本語",
			},
			Media: []Media{
				{
					Kind: "image",
					Mime: "image/jpeg",
					Name: "photo 1.jpg",
					W:    1920,
					H:    1080,
					URL:  "https://cdn.example.com/secret",
				},
				{
					Kind:  "link",
					Mime:  "",
					Title: "Example Title",
					Desc:  "Description with emoji ✨",
					Href:  "https://example.com/post",
					WA:    []byte{0x01, 0x02, 0x03},
				},
				{
					Kind: "file",
					Mime: "application/pdf",
					Name: "doc.pdf",
				},
			},
			Reactions: []Reaction{
				{Actor: 42, Emoji: "❤️"},
				{Actor: 99, Emoji: "😂"},
			},
			Mentions: []Mention{
				{ID: 99, Offset: 6, Length: 6},
			},
			Effects: []Effect{
				{Offset: 0, Length: 5, Emoji: "🎉"},
			},
		},
		{
			// minimal / empty fields + reply without stored original sender
			ID:        "mid.2",
			ThreadKey: 12345678901234,
			Sender:    0,
			TS:        1700000002000,
			Reply: &ReplyPreview{
				ID:   "mid.missing",
				Text: "snippet only",
			},
			Media:     []Media{},
			Reactions: []Reaction{},
		},
	}

	raw := encodeMessagesBin(in, nil)
	if len(raw) != messagesBinSize(in) {
		t.Fatal("message size disagrees with wire format")
	}
	got, err := decodeMessagesBin(raw)
	if err != nil {
		t.Fatalf("decode failed: %v", err)
	}
	if len(got) != len(in) {
		t.Fatalf("got %d messages, want %d", len(got), len(in))
	}
	// Media URL/WA are encoded as presence flags; normalize expected before DeepEqual.
	want := make([]Message, len(in))
	copy(want, in)
	want[0].Media = append([]Media(nil), in[0].Media...)
	want[0].Media[0].URL = "1"
	want[0].Media[1].WA = []byte{1}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("roundtrip mismatch:\n got: %#v\nwant: %#v", got, want)
	}
}

func TestMessagesBinEmptyAndError(t *testing.T) {
	raw := encodeMessagesBin(nil, nil)
	got, err := decodeMessagesBin(raw)
	if err != nil {
		t.Fatalf("empty decode failed: %v", err)
	}
	if len(got) != 0 {
		t.Fatalf("expected 0 messages, got %d", len(got))
	}

	rawErr := encodeMessagesBin(nil, errors.New("db locked: busy"))
	if _, err := decodeMessagesBin(rawErr); err == nil || err.Error() != "db locked: busy" {
		t.Fatalf("error decode got %v, want 'db locked: busy'", err)
	}
}

func TestThreadsBinRoundtrip(t *testing.T) {
	in := []Thread{
		{
			Key:          98765432109876,
			Name:         "Family 🎉",
			Type:         16,
			Snippet:      "see you at 8 café",
			LastActivity: 1700000005000,
			LastRead:     1700000004000,
			Picture:      "https://example.com/group.jpg",
			Emoji:        "❤️",
			Members:      []string{"Alice", "Żółć", "Bob"},
			MemberPics:   []string{"https://example.com/a.jpg", "https://example.com/b.jpg"},
			Readers: []Reader{
				{ID: 7, Name: "Alice", Picture: "https://example.com/a.jpg", TS: 1700000004500},
				{ID: 9, Name: "Bob", TS: 1700000005000},
			},
		},
		{
			// minimal 1:1 thread with empty optional slices/strings
			Key:          42,
			Name:         "Jane Doe",
			Type:         1,
			LastActivity: 1700000001000,
			LastRead:     1700000001000,
		},
	}

	raw := encodeThreadsBin(in, nil)
	if len(raw) != threadsBinSize(in) {
		t.Fatal("thread size disagrees with wire format")
	}
	got, err := decodeThreadsBin(raw)
	if err != nil {
		t.Fatalf("decode threads failed: %v", err)
	}
	if !reflect.DeepEqual(got, in) {
		t.Fatalf("threads roundtrip mismatch:\n got: %#v\nwant: %#v", got, in)
	}
}

func TestThreadsBinEmptyAndError(t *testing.T) {
	raw := encodeThreadsBin(nil, nil)
	got, err := decodeThreadsBin(raw)
	if err != nil {
		t.Fatalf("empty threads decode failed: %v", err)
	}
	if len(got) != 0 {
		t.Fatalf("expected 0 threads, got %d", len(got))
	}

	rawErr := encodeThreadsBin(nil, errors.New("not started"))
	if _, err := decodeThreadsBin(rawErr); err == nil || err.Error() != "not started" {
		t.Fatalf("error decode got %v, want 'not started'", err)
	}
}

func TestReadDBWALAndIndexes(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "test.db")
	db, err := sql.Open("sqlite3_mgc", "file:"+path+"?_foreign_keys=on&_journal_mode=WAL&_synchronous=NORMAL&_busy_timeout=5000&_txlock=immediate&_stmt_cache_size=64")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	readDB, err := sql.Open("sqlite3_mgc_ro", "file:"+path+"?mode=ro&_query_only=on&_busy_timeout=5000&_stmt_cache_size=64")
	if err != nil {
		t.Fatal(err)
	}
	defer readDB.Close()
	readDB.SetMaxOpenConns(2)
	if err := readDB.Ping(); err != nil {
		t.Fatalf("readDB ping: %v", err)
	}
	s.readDB = readDB

	// Verify PRAGMAs applied on write db and readDB.
	var tempStore, cacheSize int
	var mmapSize int64
	if err := db.QueryRow(`PRAGMA cache_size`).Scan(&cacheSize); err != nil || cacheSize != -4000 {
		t.Fatalf("db cache_size = %d, err=%v (want -4000)", cacheSize, err)
	}
	if err := db.QueryRow(`PRAGMA mmap_size`).Scan(&mmapSize); err != nil || mmapSize != 0 {
		t.Fatalf("db mmap_size = %d, err=%v (want 0)", mmapSize, err)
	}
	if err := readDB.QueryRow(`PRAGMA temp_store`).Scan(&tempStore); err != nil || tempStore != 2 {
		t.Fatalf("readDB temp_store = %d, err=%v (want 2=MEMORY)", tempStore, err)
	}
	if err := readDB.QueryRow(`PRAGMA cache_size`).Scan(&cacheSize); err != nil || cacheSize != -4000 {
		t.Fatalf("readDB cache_size = %d, err=%v (want -4000)", cacheSize, err)
	}
	if err := readDB.QueryRow(`PRAGMA mmap_size`).Scan(&mmapSize); err != nil || mmapSize != 33554432 {
		t.Fatalf("readDB mmap_size = %d, err=%v (want 33554432)", mmapSize, err)
	}

	// Verify writes on write DB are visible through readDB, and messages return ascending order.
	s.upsertContact(2, "Bob Smith", "https://pic/bob")
	s.upsertContact(3, "Carol Jones", "https://pic/carol")
	s.upsertThread(Thread{Key: 2, Type: 1, LastActivity: 2000, LastRead: 2000})
	s.upsertThread(Thread{Key: 100, Type: 2, LastActivity: 3000, LastRead: 1000})
	s.addParticipant(100, 2, "", 1500)
	s.addParticipant(100, 3, "", 0)
	for _, m := range []Message{
		{ID: "m1", ThreadKey: 100, Sender: 2, TS: 1000, Text: "first"},
		{ID: "m2", ThreadKey: 100, Sender: 3, TS: 1000, Text: "second"},
		{ID: "m3", ThreadKey: 100, Sender: 1, TS: 2000, Text: "third"},
	} {
		if _, err := s.addMessage(m); err != nil {
			t.Fatal(err)
		}
	}
	s.setReaction("m2", 1, "👍")

	ms, err := s.messages(100, 1<<62, "", 10, nil)
	if err != nil {
		t.Fatal(err)
	}
	if len(ms) != 3 || ms[0].ID != "m1" || ms[1].ID != "m2" || ms[2].ID != "m3" {
		t.Fatalf("unexpected message order: %+v", ms)
	}
	if len(ms[1].Reactions) != 1 || ms[1].Reactions[0].Emoji != "👍" {
		t.Fatalf("reactions missing: %+v", ms[1].Reactions)
	}
	if ms[0].Media == nil {
		t.Fatalf("expected non-nil empty Media slice for JSON safety")
	}

	// Verify 1:1 thread skips memberIDs while unnamed group populates Members & MemberPics.
	ts, err := s.threads()
	if err != nil {
		t.Fatal(err)
	}
	if len(ts) != 2 {
		t.Fatalf("got %d threads, want 2", len(ts))
	}
	// Ordered by last_activity DESC: thread 100 first, thread 2 second.
	if ts[0].Key != 100 || !reflect.DeepEqual(ts[0].Members, []string{"Bob", "Carol"}) || len(ts[0].MemberPics) != 2 {
		t.Fatalf("unnamed group mismatch: %+v", ts[0])
	}
	if ts[1].Key != 2 || ts[1].Name != "Bob Smith" || len(ts[1].Members) != 0 || len(ts[1].MemberPics) != 0 {
		t.Fatalf("1:1 thread mismatch: %+v", ts[1])
	}

	// Verify EXPLAIN QUERY PLAN uses our indexes without temp B-tree sorts on hot reads.
	explain := func(q string, args ...any) string {
		rows, err := readDB.Query("EXPLAIN QUERY PLAN "+q, args...)
		if err != nil {
			t.Fatalf("explain %q: %v", q, err)
		}
		defer rows.Close()
		var out string
		for rows.Next() {
			var id, parent, notused int
			var detail string
			if err := rows.Scan(&id, &parent, &notused, &detail); err != nil {
				t.Fatal(err)
			}
			out += detail + "\n"
		}
		return out
	}

	msgPlan := explain(messageSelect+` WHERE m.thread_key=? AND (m.ts, m.id) < (?, ?) ORDER BY m.ts DESC, m.id DESC LIMIT ?`, 100, 1<<62, "", 100)
	if !strings.Contains(msgPlan, "messages_thread_ts_id") || strings.Contains(msgPlan, "TEMP B-TREE") {
		t.Fatalf("messages query plan did not use index cleanly:\n%s", msgPlan)
	}
	fxPlan := explain(`SELECT text, effects FROM messages WHERE thread_key=? AND effects!='[]' ORDER BY ts DESC`, 100)
	if !strings.Contains(fxPlan, "messages_thread_effects") || strings.Contains(fxPlan, "TEMP B-TREE") {
		t.Fatalf("effectWords query plan did not use partial index cleanly:\n%s", fxPlan)
	}
	thPlan := explain(threadSelect + ` ORDER BY t.last_activity DESC`)
	if !strings.Contains(thPlan, "threads_activity") || strings.Contains(thPlan, "TEMP B-TREE") {
		t.Fatalf("threads query plan did not use threads_activity cleanly:\n%s", thPlan)
	}
	unreadPlan := explain(`WITH cand(k, act, rd) AS (VALUES (?,?,?))
		SELECT k FROM cand
		WHERE EXISTS (SELECT 1 FROM messages WHERE thread_key=k AND ts >= act - 1000)
		  AND NOT EXISTS (SELECT 1 FROM messages WHERE thread_key=k AND ts > rd AND sender!=?)`, 100, 3000, 1000, 1)
	if !strings.Contains(unreadPlan, "messages_thread_ts") {
		t.Fatalf("unread batch query plan did not use messages_thread_ts:\n%s", unreadPlan)
	}
	grpPlan := explain(`SELECT p.thread_key, cc.name, cc.picture
		FROM (SELECT thread_key, contact_id AS id FROM participants WHERE thread_key IN (?)
			UNION SELECT thread_key, sender AS id FROM messages WHERE thread_key IN (?)) p
		JOIN contacts cc ON cc.id=p.id
		WHERE p.id!=? AND (cc.name!='' OR cc.picture!='')
		ORDER BY p.thread_key, cc.name`, 100, 100, 1)
	if !strings.Contains(grpPlan, "messages_thread_sender") {
		t.Fatalf("group preview batch query plan did not use messages_thread_sender:\n%s", grpPlan)
	}
	rdPlan := explain(`SELECT p.thread_key, p.contact_id, coalesce(nullif(p.nickname,''), c.name, ''), coalesce(c.picture,''), p.read_ts
		FROM participants p LEFT JOIN contacts c ON c.id=p.contact_id
		WHERE p.read_ts>0 AND p.contact_id!=? AND (?=0 OR p.thread_key=?) ORDER BY p.read_ts`, 1, 0, 0)
	if !strings.Contains(rdPlan, "participants_read") {
		t.Fatalf("readers query plan did not use participants_read:\n%s", rdPlan)
	}
}
