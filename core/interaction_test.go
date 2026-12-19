package main

import (
	"bytes"
	"crypto/sha256"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// Exercise the local part of interactions with the same WAL pools and
// statement cache as the app. No account, external files or network required.
func BenchmarkChat(b *testing.B) {
	c, err := start(b.TempDir(), true, func(Event) {})
	if err != nil {
		b.Fatal(err)
	}
	defer c.shutdown()
	s := c.store
	s.me.Store(1)
	_, err = s.db.Exec(`
		WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<500)
		INSERT INTO contacts(id,name,picture) SELECT i, 'Contact '||i, 'https://example.fbcdn.net/avatar/'||i||'?stp=dst-jpg_s200x200&signature=0123456789abcdef' FROM n;
		INSERT INTO threads(key,type,last_activity,last_read,snippet)
			SELECT id,15,12000000,CASE WHEN id%3=0 THEN 11999000 ELSE 12000000 END,'See you at the station tomorrow!' FROM contacts;
		INSERT INTO threads(key,type,last_activity,last_read) VALUES(600,16,12000000,11900000);
		INSERT INTO participants(thread_key,contact_id,nickname,read_ts) SELECT id,id,'',11999000 FROM contacts;
		INSERT INTO participants(thread_key,contact_id,nickname,read_ts) SELECT 600,id,'',11999000 FROM contacts WHERE id<=20;

		WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<12000)
		INSERT INTO messages(id,thread_key,sender,ts,text,e2ee,otid,media,effects,reply_to)
			SELECT 'mid.'||i,600,i%24+1,i*1000,'Hello 👋 See you at the station tomorrow!',1,1000000000000000+i,
			CASE WHEN i%10=0 THEN '[{"kind":"image","mime":"image/jpeg","url":"https://example.org/a.jpg"}]' ELSE '[]' END,
			CASE WHEN i%30=0 THEN '[{"o":0,"l":5,"emoji":"🎉"}]' ELSE '[]' END,
			CASE WHEN i%7=0 THEN 'mid.'||(i-1) ELSE '' END FROM n;
		INSERT INTO reactions(message_id,actor,emoji) SELECT id,5,'❤️' FROM messages WHERE ts%5000=0;`)
	if err != nil {
		b.Fatal(err)
	}
	page, err := s.messages(600, 1<<62, "", 36, c.canFetchGap)
	if err != nil || len(page) != 36 {
		b.Fatal(err)
	}
	threads, err := s.threads()
	if err != nil || len(threads) != 501 {
		b.Fatal(err)
	}
	if err = c.cacheMedia("mid.12000", 0, []byte("cached")); err != nil {
		b.Fatal(err)
	}
	b.Run("Open", func(b *testing.B) {
		for b.Loop() {
			ms, err := s.messages(600, 1<<62, "", 36, c.canFetchGap)
			if err != nil || len(ms) != 36 {
				b.Fatal(err)
			}
			encodeMessagesBin(ms, nil)
		}
	})
	b.Run("Page", func(b *testing.B) {
		for b.Loop() {
			ms, err := s.messages(600, 11965000, "mid.11965", 100, c.canFetchGap)
			if err != nil || len(ms) != 100 {
				b.Fatal(err)
			}
		}
	})
	b.Run("EncodePage", func(b *testing.B) {
		for b.Loop() {
			encodeMessagesBin(page, nil)
		}
	})
	b.Run("EncodeSidebar", func(b *testing.B) {
		for b.Loop() {
			encodeThreadsBin(threads, nil)
		}
	})
	b.Run("Sidebar", func(b *testing.B) {
		for b.Loop() {
			ts, err := s.threads()
			if err != nil || len(ts) != 501 {
				b.Fatal(err)
			}
		}
	})
	b.Run("Group", func(b *testing.B) {
		for b.Loop() {
			t, err := s.thread(600)
			if err != nil || len(t.Members) != 4 {
				b.Fatal(err)
			}
		}
	})
	b.Run("Direct", func(b *testing.B) {
		for b.Loop() {
			t, err := s.thread(300)
			if err != nil || len(t.Readers) != 1 {
				b.Fatal(err)
			}
		}
	})
	b.Run("Readers", func(b *testing.B) {
		for b.Loop() {
			readers := map[int64][]Reader{}
			s.loadReaders(600, readers)
			if len(readers[600]) != 19 {
				b.Fatal("readers")
			}
		}
	})
	b.Run("Members", func(b *testing.B) {
		for b.Loop() {
			ms, err := s.members(600)
			if err != nil || len(ms) != 23 {
				b.Fatal(err)
			}
		}
	})
	b.Run("Effects", func(b *testing.B) {
		for b.Loop() {
			fx, err := s.effectWords(600)
			if err != nil || len(fx) != 1 {
				b.Fatal(err)
			}
		}
	})
	b.Run("Receipts", func(b *testing.B) {
		for b.Loop() {
			ms, err := s.unreadFrom(600, 12000000)
			if err != nil || len(ms) != 95 {
				b.Fatal(err, len(ms))
			}
		}
	})
	b.Run("Seen", func(b *testing.B) {
		for b.Loop() {
			c.markSeenLocally(301, 12000000)
		}
	})
	b.Run("Media", func(b *testing.B) {
		for b.Loop() {
			if _, err := c.mediaFile("mid.12000", 0); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("ReplyTarget", func(b *testing.B) {
		for b.Loop() {
			m, ok := s.messageTarget("mid.12000")
			if !ok || !m.E2EE {
				b.Fatal("target")
			}
		}
	})
	b.Run("Retry", func(b *testing.B) {
		for b.Loop() {
			if !s.hasMessage("mid.12000") {
				b.Fatal("missing")
			}
		}
	})
	b.Run("Refresh", func(b *testing.B) {
		m := page[len(page)-1]
		for b.Loop() {
			if changed, err := s.addMessage(m); changed || err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("Pins", func(b *testing.B) {
		keys := []string{"2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13"}
		for b.Loop() {
			if _, err := s.setKeyList(pinsKey, keys); err != nil {
				b.Fatal(err)
			}
		}
	})
}

func BenchmarkFiles(b *testing.B) {
	c := &Core{mediaDir: b.TempDir(), offline: true, ctx: b.Context()}
	write := func(name string, data []byte) string {
		path := filepath.Join(c.mediaDir, name)
		if err := os.WriteFile(path, data, 0600); err != nil {
			b.Fatal(err)
		}
		return path
	}
	link := "https://example.org/preview.jpg"
	write(fmt.Sprintf("pic-%x", sha256.Sum256([]byte("web "+link))), nil)
	b.Run("Picture", func(b *testing.B) {
		for b.Loop() {
			if _, err := c.webFile(link, false); err != nil {
				b.Fatal(err)
			}
		}
	})
	b.Run("Prune", func(b *testing.B) {
		for i := range 500 {
			write(fmt.Sprintf("%064x", i), nil)
		}
		for b.Loop() {
			c.prunePictures()
		}
	})
	b.Run("Attach", func(b *testing.B) {
		paths := []string{write("attachment.pdf", bytes.Repeat([]byte("a"), 1<<20))}
		for b.Loop() {
			if _, err := readUploads(paths); err != nil {
				b.Fatal(err)
			}
		}
	})
}

func BenchmarkText(b *testing.B) {
	const text = "Hello @Anna 👋 Have you booked the tickets for tomorrow? I'll be there around eight."
	ms := []Mention{{123456789, 6, 5}}
	fx := []Effect{{0, 5, "👋"}, {21, 6, "🎫"}, {45, 8, "📆"}, {77, 5, "🕗"}}
	wire, jids := waMentionText(text, ms)
	b.Run("Receive", func(b *testing.B) {
		for b.Loop() {
			resolveWAMentions(wire, jids, func(int64) string { return "Anna" })
		}
	})
	b.Run("ValidateTags", func(b *testing.B) {
		for b.Loop() {
			if !validMentions(text, ms) {
				b.Fatal("tags")
			}
		}
	})
	b.Run("ValidatePlain", func(b *testing.B) {
		for b.Loop() {
			if !validMentions(text, nil) || !validEffects(text, nil) {
				b.Fatal("text")
			}
		}
	})
	b.Run("Plain", func(b *testing.B) {
		for b.Loop() {
			waMentionText(text, nil)
		}
	})
	b.Run("Tagged", func(b *testing.B) {
		for b.Loop() {
			waMentionText(text, ms)
		}
	})
	b.Run("SendEffects", func(b *testing.B) {
		for b.Loop() {
			wordEffectsData(fx)
		}
	})
	b.Run("Redirect", func(b *testing.B) {
		for b.Loop() {
			unwrapFBRedirect("https://l.facebook.com/l.php?u=https%3A%2F%2Fexample.org%2Fpage&h=abc&s=1")
		}
	})
	b.Run("Preview", func(b *testing.B) {
		body := []byte("<head><title>News</title></head><body>" + strings.Repeat("article ", 16000) + "</body>")
		for b.Loop() {
			openGraph(bytes.NewReader(body), "https://example.org/")
		}
	})
}
