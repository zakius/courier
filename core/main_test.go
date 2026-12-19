package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"github.com/rs/zerolog"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/dgw"
	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

// A picture link must point at Meta's CDN, and its cache file follows the
// picture's path and size, not the signature in the rest of the query.
func TestPictureLinks(t *testing.T) {
	c := &Core{offline: true, mediaDir: t.TempDir(), ctx: context.Background()}
	for _, bad := range []string{"http://scontent.xx.fbcdn.net/a.jpg", "https://example.com/a.jpg", "https://fbcdn.net.example.com/a.jpg", "file:///etc/passwd"} {
		if _, err := c.picture(bad); err == nil || err == errOffline {
			t.Errorf("%s: %v", bad, err)
		}
	}
	key := func(addr string) string {
		u, _ := url.Parse(addr)
		sum := sha256.Sum256([]byte("picture " + u.Path + "?stp=" + u.Query().Get("stp")))
		return hex.EncodeToString(sum[:])
	}
	a := key("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=1&oe=2")
	if a != key("https://scontent-b.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=3&oe=4") {
		t.Error("a renewed signature makes a new cache file")
	}
	if a == key("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s200x200&oh=1&oe=2") {
		t.Error("two sizes share a cache file")
	}
	path := filepath.Join(c.mediaDir, "pic-"+a)
	os.WriteFile(path, []byte("x"), 0o600)
	if p, err := c.picture("https://scontent-a.xx.fbcdn.net/v/1_n.jpg?stp=dst-jpg_s100x100&oh=9"); err != nil || p != path {
		t.Errorf("cached picture: %s %v", p, err)
	}
	// unused for over a month: pruned; the media cache isn't touched
	old := time.Now().Add(-40 * 24 * time.Hour)
	os.Chtimes(path, old, old)
	other := filepath.Join(c.mediaDir, "abc")
	os.WriteFile(other, nil, 0o600)
	os.Chtimes(other, old, old)
	c.prunePictures()
	if _, err := os.Stat(path); err == nil {
		t.Error("old picture kept")
	}
	if _, err := os.Stat(other); err != nil {
		t.Error("media pruned")
	}
}

func TestGate(t *testing.T) {
	var g gate
	ctx := context.Background()
	if g.wait(ctx, time.Millisecond) || g.isOpen() {
		t.Fatal("open at first")
	}
	go func() {
		time.Sleep(10 * time.Millisecond)
		g.set(true)
	}()
	if !g.wait(ctx, 5*time.Second) {
		t.Fatal("didn't see it open")
	}
	g.set(false)
	if g.wait(ctx, time.Millisecond) {
		t.Fatal("still open after closing")
	}
}

// The account a data dir belongs to is saved at its first login, and only a
// login as that account is accepted afterwards.
func TestAccountIsKept(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 0)
	if err != nil {
		t.Fatal(err)
	}
	if err := s.setJSON(accountKey, int64(42)); err != nil {
		t.Fatal(err)
	}
	c := &Core{store: s, ctx: context.Background()}
	if id, err := c.findAccount(); err != nil || id != 42 {
		t.Fatalf("%d %v", id, err)
	}
	c.account = 42
	ck := &cookies.Cookies{Platform: types.Facebook}
	ck.UpdateValues(map[cookies.MetaCookieName]string{"c_user": "43", "xs": "x", "datr": "d"})
	if _, err := c.useCookies(ck, true); err == nil || !strings.Contains(err.Error(), "another account") {
		t.Fatalf("another account's login: %v", err)
	}
}

// A change to a chat that isn't stored (a member leaving one never synced)
// must not reach the chat list as an empty row.
func TestNoEventForUnknownThread(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	if err := s.upsertThread(Thread{Key: 5, Type: 1}); err != nil {
		t.Fatal(err)
	}
	var got []int64
	c := &Core{store: s, emit: func(e Event) { got = append(got, e.Thread.Key) }}
	c.touch(5)
	c.touch(99)
	c.flushThreads()
	if len(got) != 1 || got[0] != 5 {
		t.Fatalf("thread events for %v, want only 5", got)
	}
}

func TestLoginReason(t *testing.T) {
	if loginReason(fmt.Errorf("x: %w", httpclient.ErrTokenInvalidatedRedirect)) == "" || loginReason(httpclient.ErrCheckpointRequired) == "" {
		t.Error("an ended session doesn't ask for a login")
	}
	for _, err := range []error{httpclient.ErrRateLimited, httpclient.ErrTooManyRedirects, httpclient.ErrAccountSuspended, errors.New("dial tcp: timeout")} {
		if loginReason(err) != "" {
			t.Errorf("%v asks for a login", err)
		}
	}
}

func TestSaveCookies(t *testing.T) {
	dir := t.TempDir()
	c := &Core{cookiePath: filepath.Join(dir, "cookies.json")}
	ck := &cookies.Cookies{Platform: types.Facebook}
	ck.UpdateValues(map[cookies.MetaCookieName]string{"c_user": "43", "xs": "x", "datr": "d"})
	if err := c.saveCookies(ck); err != nil {
		t.Fatal(err)
	}
	st, err := os.Stat(c.cookiePath)
	if err != nil {
		t.Fatal(err)
	}
	// Windows has no such permission bits; its user profile keeps the file private
	if runtime.GOOS != "windows" && st.Mode().Perm() != 0o600 {
		t.Fatalf("mode %v", st.Mode())
	}
	back, err := loadCookies(c.cookiePath)
	if err != nil || back.GetUserID() != 43 {
		t.Fatalf("%v %v", back, err)
	}
	if ents, _ := os.ReadDir(dir); len(ents) != 1 {
		t.Fatalf("leftovers: %v", ents)
	}
}

// The cookie watch hooks into messagix's own HTTP transport; a library update
// that changes that transport must fail here, not silently stop saving.
func TestCookieWatchInstalls(t *testing.T) {
	ck := &cookies.Cookies{Platform: types.Facebook}
	ck.UpdateValues(map[cookies.MetaCookieName]string{"xs": "1", "c_user": "2", "datr": "3"})
	cli := messagix.NewClient(ck, zerolog.Nop(), &messagix.Config{})
	if err := (&Core{}).watchCookies(cli); err != nil {
		t.Fatal(err)
	}
	for h, want := range map[string]bool{"www.facebook.com": true, "facebook.com": true, "edge-chat.messenger.com": true, "notfacebook.com": false, "facebook.com.evil.net": false} {
		if isMetaHost(h) != want {
			t.Errorf("isMetaHost(%q) = %v", h, !want)
		}
	}
}

// Saving rewrites the file only when the cookies changed.
func TestSaveCookiesOnlyWhenChanged(t *testing.T) {
	c := &Core{cookiePath: filepath.Join(t.TempDir(), "cookies.json")}
	ck := &cookies.Cookies{Platform: types.Facebook}
	ck.UpdateValues(map[cookies.MetaCookieName]string{"xs": "1"})
	if err := c.saveCookies(ck); err != nil {
		t.Fatal(err)
	}
	before, _ := os.Stat(c.cookiePath)
	if err := c.saveCookies(ck); err != nil {
		t.Fatal(err)
	}
	if after, _ := os.Stat(c.cookiePath); !os.SameFile(before, after) {
		t.Error("unchanged cookies were written again")
	}
	ck.Set("xs", "2")
	c.saveCookies(ck)
	if raw, _ := os.ReadFile(c.cookiePath); string(raw) != `{"xs":"2"}` {
		t.Errorf("saved %s", raw)
	}
}

// The first cookie change is saved at once; a burst after it is saved once,
// with its last state, when the gap ends.
func TestCookieSavesThrottled(t *testing.T) {
	gap := cookieGap
	cookieGap = 300 * time.Millisecond
	t.Cleanup(func() { cookieGap = gap })
	c := &Core{cookiePath: filepath.Join(t.TempDir(), "cookies.json")}
	jar := &cookies.Cookies{Platform: types.Facebook}
	jar.UpdateValues(map[cookies.MetaCookieName]string{"xs": "1", "c_user": "2", "datr": "3"})
	c.cookieJar = jar
	saved := func() string {
		c.cookieMu.Lock()
		defer c.cookieMu.Unlock()
		var m map[string]string
		json.Unmarshal(c.savedCookies, &m)
		return m["xs"]
	}
	waitFor := func(want string) time.Duration {
		start := time.Now()
		for saved() != want {
			if time.Since(start) > 5*time.Second {
				t.Fatalf("xs %q never saved; have %q", want, saved())
			}
			time.Sleep(5 * time.Millisecond)
		}
		return time.Since(start)
	}
	c.cookiesChanged()
	if d := waitFor("1"); d > 250*time.Millisecond {
		t.Errorf("first change took %v, not at once", d)
	}
	jar.Set("xs", "2")
	c.cookiesChanged()
	jar.Set("xs", "3")
	c.cookiesChanged()
	if got := saved(); got != "1" {
		t.Fatalf("burst saved before the gap ended: %q", got)
	}
	waitFor("3")
}

// Only complete cookies are saved, and a new login stops the old session's.
func TestSessionCookieSaveGuards(t *testing.T) {
	c := &Core{cookiePath: filepath.Join(t.TempDir(), "cookies.json")}
	jar := func(xs string) *cookies.Cookies {
		j := &cookies.Cookies{Platform: types.Facebook}
		j.UpdateValues(map[cookies.MetaCookieName]string{"xs": xs, "c_user": "2", "datr": "3"})
		return j
	}
	old := jar("old")
	c.cookieJar = old
	if err := c.saveCookies(jar("new")); err != nil { // a new login
		t.Fatal(err)
	}
	c.saveSessionCookies() // the old session's late change
	cur := jar("new")
	c.cookieJar = cur
	cur.Set("xs", "")
	c.saveSessionCookies()
	if raw, _ := os.ReadFile(c.cookiePath); !strings.Contains(string(raw), `"xs":"new"`) {
		t.Fatalf("saved %s", raw)
	}
}

func TestPermanentUnauthorizedOffersLogin(t *testing.T) {
	for _, err := range []error{dgw.ErrUnauthorized, types.ErrPleaseLogIn} {
		var got Event
		c, _ := testCore(t, func(e Event) { got = e })
		c.online.set(true)
		c.lsReady.set(true)
		c.handleMeta(c.client(), t.Context(), &messagix.PermanentErrorEvent{Err: fmt.Errorf("wrapped: %w", err)})
		if c.online.isOpen() || c.lsReady.isOpen() || got.Type != "login" || got.Login == nil {
			t.Fatalf("%v left session online or failed to offer login: %+v", err, got)
		}
	}
}
