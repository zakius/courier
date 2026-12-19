// The core of Courier (Mask Grimoire Courier), a Messenger client. This Go core speaks Meta's protocols (Lightspeed
// for regular chats, the WhatsApp-based protocol for E2EE ones) via
// mautrix-meta's messagix and keeps chats in SQLite. It is built as a C
// archive and linked into the GTK app (see api.go for the C API).
package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"maps"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	sqlite3 "github.com/mattn/go-sqlite3"
	"github.com/rs/zerolog"
	"go.mau.fi/whatsmeow/store/sqlstore"
	waLog "go.mau.fi/whatsmeow/util/log"

	"github.com/imroc/req/v3"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/dgw"
	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
	"go.mau.fi/mautrix-meta/pkg/messagix/useragent"
)

// A C archive needs a main package; the app's main is on the Rust side.
func main() {}

// start opens the data dir: takes its lock, opens the database and works out
// whose it is. Nothing here talks to Meta. In offline mode nothing ever does.
func start(dataDir string, offline bool, emit func(Event)) (*Core, error) {
	level := zerolog.InfoLevel
	if os.Getenv("MGC_DEBUG") != "" {
		level = zerolog.DebugLevel
	}
	log := zerolog.New(zerolog.NewConsoleWriter(func(w *zerolog.ConsoleWriter) { w.Out = os.Stderr })).
		Level(level).With().Timestamp().Logger()
	if err := os.MkdirAll(dataDir, 0o700); err != nil {
		return nil, err
	}
	// one core per data dir: two would share the E2EE device keys
	lock, err := os.OpenFile(filepath.Join(dataDir, "lock"), os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return nil, err
	}
	if err := lockDir(lock); err != nil {
		lock.Close()
		return nil, fmt.Errorf("another Courier is already using %s", dataDir)
	}
	ctx, cancel := context.WithCancel(log.WithContext(context.Background()))
	c := &Core{log: log, ctx: ctx, stop: cancel, lock: lock, offline: offline, emit: emit,
		cookiePath: filepath.Join(dataDir, "cookies.json"), mediaDir: filepath.Join(dataDir, "media"),
		wake: make(chan struct{}, 1)}
	if err := c.openDB(filepath.Join(dataDir, "mgc.db")); err != nil {
		cancel()
		lock.Close()
		return nil, err
	}
	go c.prunePictures()
	if !offline {
		go c.watchWake()
		go c.fillLoop()
	}
	return c, nil
}

func init() {
	sql.Register("sqlite3_mgc", &sqlite3.SQLiteDriver{
		ConnectHook: func(conn *sqlite3.SQLiteConn) error {
			_, err := conn.Exec("PRAGMA cache_size=-4000; PRAGMA temp_store=MEMORY;", nil)
			return err
		},
	})
	sql.Register("sqlite3_mgc_ro", &sqlite3.SQLiteDriver{
		ConnectHook: func(conn *sqlite3.SQLiteConn) error {
			_, err := conn.Exec("PRAGMA cache_size=-4000; PRAGMA temp_store=MEMORY; PRAGMA mmap_size=33554432;", nil)
			return err
		},
	})
}

func (c *Core) openDB(path string) error {
	if err := os.MkdirAll(c.mediaDir, 0o700); err != nil {
		return err
	}
	db, err := sql.Open("sqlite3_mgc", "file:"+path+"?_foreign_keys=on&_journal_mode=WAL&_synchronous=NORMAL&_busy_timeout=5000&_txlock=immediate&_stmt_cache_size=64")
	if err != nil {
		return err
	}
	c.container = sqlstore.NewWithDB(db, "sqlite3", waLog.Zerolog(c.log.With().Str("c", "whatsmeow").Logger()))
	err = c.container.Upgrade(c.ctx)
	if err == nil {
		c.store, err = openStore(db, 0)
	}
	if err == nil {
		var readDB *sql.DB
		readDB, err = sql.Open("sqlite3_mgc_ro", "file:"+path+"?mode=ro&_query_only=on&_busy_timeout=5000&_stmt_cache_size=64")
		if err == nil {
			readDB.SetMaxOpenConns(2)
			if err = readDB.Ping(); err != nil {
				readDB.Close()
			} else {
				c.store.readDB = readDB
			}
		}
	}
	if err == nil {
		c.account, err = c.findAccount()
	}
	if err != nil {
		if c.store != nil && c.store.readDB != nil {
			c.store.readDB.Close()
		}
		db.Close()
		return err
	}
	c.me.Store(c.account)
	c.store.me.Store(c.account)
	return nil
}

// accountKey holds the id of the account the data dir belongs to, saved at
// its first login. Older data dirs have only their E2EE device to tell.
const accountKey = "account"

func (c *Core) findAccount() (int64, error) {
	var id int64
	if c.store.getJSON(accountKey, &id) && id != 0 {
		return id, nil
	}
	dev, err := c.container.GetFirstDevice(c.ctx)
	if err != nil || dev.ID == nil {
		return 0, err
	}
	return strconv.ParseInt(dev.ID.User, 10, 64)
}

// connectResult answers "connect" and "login": the account once it's in use,
// or that a login is needed first (and why, when cookies stopped working).
type connectResult struct {
	Me    string       `json:"me,omitempty"`
	Login *loginParams `json:"login,omitempty"`
}

// loginParams is the bridge's "facebook" cookie login: log in on facebook.com
// in a web view with this user agent; once the page is at WaitForURL, the
// named cookies are the session.
type loginParams struct {
	URL        string   `json:"url"`
	UserAgent  string   `json:"userAgent"`
	WaitForURL string   `json:"waitForUrl"`
	Cookies    []string `json:"cookies"`
	Reason     string   `json:"reason,omitempty"`
}

func loginNeeded(reason string) connectResult {
	names := make([]string, len(cookies.FBRequiredCookies))
	for i, n := range cookies.FBRequiredCookies {
		names[i] = string(n)
	}
	return connectResult{Login: &loginParams{
		URL:        "https://www.facebook.com/",
		UserAgent:  useragent.UserAgent,
		WaitForURL: `^https://www\.facebook\.com/(?:messages/(?:e2ee/)?(?:t/[0-9]+/?)?)?(?:\?.*)?$`,
		Cookies:    names,
		Reason:     reason,
	}}
}

// connect logs in with the saved cookies and connects to Meta.
func (c *Core) connect() (connectResult, error) {
	if c.offline {
		if c.me.Load() == 0 {
			return connectResult{Login: &loginParams{Reason: "Offline mode: this data folder has no account, and logging in is off."}}, nil
		}
		c.emit(Event{Type: "status", Status: "offline mode"})
		return connectResult{Me: idString(c.me.Load())}, nil
	}
	if c.online.isOpen() {
		return connectResult{Me: idString(c.me.Load())}, nil
	}
	ck, err := loadCookies(c.cookiePath)
	if errors.Is(err, fs.ErrNotExist) {
		return loginNeeded(""), nil
	} else if err != nil {
		return loginNeeded("The saved login can't be used (" + err.Error() + "). Log in again."), nil
	}
	return c.useCookies(ck, false)
}

// login takes the cookies of a fresh login, checks them with Meta and only
// then saves them. It also replaces a session that has ended.
func (c *Core) login(values map[string]string) (connectResult, error) {
	if c.offline {
		return connectResult{}, errOffline
	}
	ck := &cookies.Cookies{Platform: types.Facebook}
	vals := map[cookies.MetaCookieName]string{}
	for k, v := range values {
		vals[cookies.MetaCookieName(k)] = v
	}
	ck.UpdateValues(vals)
	if missing := ck.GetMissingCookieNames(); len(missing) > 0 {
		return connectResult{}, fmt.Errorf("the login didn't finish (missing cookies %v)", missing)
	}
	return c.useCookies(ck, true)
}

// loginReason says why a login is needed after err, or "" when logging in
// again wouldn't help (the network, rate limits: those are retried).
func loginReason(err error) string {
	switch {
	case errors.Is(err, httpclient.ErrCheckpointRequired), errors.Is(err, httpclient.ErrChallengeRequired), errors.Is(err, httpclient.ErrConsentRequired):
		return "Facebook wants you to confirm something. Log in to see what."
	case dgw.IsUnauthorized(err), errors.Is(err, types.ErrPleaseLogIn), errors.Is(err, httpclient.ErrTokenInvalidated):
		return "Your Facebook session has ended. Log in again."
	}
	return ""
}

func (c *Core) useCookies(ck *cookies.Cookies, save bool) (connectResult, error) {
	c.connectMu.Lock()
	defer c.connectMu.Unlock()
	if c.online.isOpen() {
		if save {
			return connectResult{}, fmt.Errorf("already logged in")
		}
		return connectResult{Me: idString(c.me.Load())}, nil
	}
	// the database's chats and E2EE device belong to one account
	if c.account != 0 && ck.GetUserID() != c.account {
		return connectResult{}, fmt.Errorf("this data folder belongs to another account (%d); log in as that account, or start Courier with MGC_DATA set to another folder", c.account)
	}
	cli := messagix.NewClient(ck, c.log.With().Str("c", "messagix").Logger(), &messagix.Config{})
	cli.SetEventHandler(func(ctx context.Context, evt any) { c.handleMeta(cli, ctx, evt) })
	me, initial, err := cli.LoadMessagesPage(c.ctx)
	if err != nil {
		c.log.Warn().Err(err).Msg("loading facebook.com/messages")
		if reason := loginReason(err); reason != "" {
			return loginNeeded(reason), nil
		}
		return connectResult{}, fmt.Errorf("can't load facebook.com/messages: %w", err)
	}
	if me.GetFBID() != ck.GetUserID() {
		return connectResult{}, fmt.Errorf("the logged-in account doesn't match the cookies")
	}
	// also when they came from the file: loading the page may have rotated them
	if err := c.saveCookies(ck); err != nil {
		if save {
			return connectResult{}, err
		}
		c.log.Err(err).Msg("saving cookies") // the session works; the file keeps the older ones
	}
	if err := c.watchCookies(cli); err != nil {
		return connectResult{}, err
	}
	if c.account == 0 {
		if err := c.store.setJSON(accountKey, ck.GetUserID()); err != nil {
			return connectResult{}, err
		}
		c.account = ck.GetUserID()
		c.me.Store(c.account)
		c.store.me.Store(c.account)
	}
	c.log.Info().Str("name", me.GetName()).Msg("logged in")
	// a session that ended: its clients make way for the new ones
	c.e2eeMu.Lock()
	old := c.cli.Swap(cli)
	c.uploadPage.Store(cli)
	wa := c.e2ee.Swap(nil)
	c.e2eeUp.set(false)
	c.e2eeSynced.Store(false)
	c.e2eeMu.Unlock()
	if old != nil {
		old.Disconnect()
	}
	if wa != nil {
		wa.Disconnect()
	}
	c.lsReady.set(false)
	c.handleTable(initial)
	// A permanent disconnect can arrive as soon as Connect starts its goroutine.
	c.online.set(true)
	if err := cli.Connect(c.ctx); err != nil {
		c.online.set(false)
		return connectResult{}, fmt.Errorf("can't connect to Messenger: %w", err)
	}
	go c.keepE2EE(cli)
	return connectResult{Me: idString(c.me.Load())}, nil
}

// watchCookies keeps our own copy of session cli's cookies and saves it the
// moment Meta changes one: messagix updates its copy only from some
// responses and has no hook for changes, so every response its HTTP client
// gets passes through here (redirect hops too, as in a browser; uploads and
// the websocket handshake use clients of their own and aren't watched).
func (c *Core) watchCookies(cli *messagix.Client) error {
	jar := &cookies.Cookies{Platform: types.Facebook}
	jar.UpdateValues(cli.GetCookies().GetAll())
	c.cookieMu.Lock()
	c.cookieJar = jar // from now on only this session's cookies are saved
	c.cookieMu.Unlock()
	// wrapped in place, so the client keeps its own transport (and its uploads theirs)
	t, ok := cli.GetHTTP().HTTP.Transport.(*req.Transport)
	if !ok {
		return fmt.Errorf("can't watch cookies: unexpected transport %T", cli.GetHTTP().HTTP.Transport)
	}
	t.WrapRoundTripFunc(func(next http.RoundTripper) req.HttpRoundTripFunc {
		return func(r *http.Request) (*http.Response, error) {
			resp, err := next.RoundTrip(r)
			if err == nil && len(resp.Header.Values("Set-Cookie")) > 0 && isMetaHost(r.URL.Hostname()) {
				before := jar.GetAll()
				jar.UpdateFromResponse(resp)
				// Meta re-sends unchanged cookies on most answers: only a change is saved
				if !maps.Equal(before, jar.GetAll()) {
					c.cookiesChanged()
				}
			}
			return resp, err
		}
	})
	return nil
}

// cookiesChanged saves the first change at once; changes within the next
// cookieGap wait and are saved together at its end, so a burst of rotated
// cookies costs at most two writes.
func (c *Core) cookiesChanged() {
	c.cookieTimerMu.Lock()
	defer c.cookieTimerMu.Unlock()
	if c.cookieLater {
		return // the save already waiting takes the cookies as they are then
	}
	wait := time.Until(c.cookieNext)
	if wait <= 0 {
		c.cookieNext = time.Now().Add(cookieGap)
		go c.saveSessionCookies()
		return
	}
	c.cookieLater = true
	time.AfterFunc(wait, func() {
		c.cookieTimerMu.Lock()
		c.cookieLater = false
		c.cookieNext = time.Now().Add(cookieGap)
		c.cookieTimerMu.Unlock()
		c.saveSessionCookies()
	})
}

var cookieGap = 5 * time.Second // a var for the test

// saveSessionCookies saves the current session's cookies if they have every
// one a session needs: a session that's ending loses them, keep the last good
// ones. It checks what it writes, under the write lock, so a jar that has
// just lost xs can't slip through.
func (c *Core) saveSessionCookies() {
	c.cookieMu.Lock()
	defer c.cookieMu.Unlock()
	if c.cookieJar == nil {
		return
	}
	vals := c.cookieJar.GetAll()
	for _, name := range cookies.FBRequiredCookies {
		if vals[name] == "" {
			return
		}
	}
	if err := c.writeCookies(vals); err != nil {
		c.log.Err(err).Msg("saving cookies")
	}
}

func isMetaHost(h string) bool {
	for _, d := range []string{"facebook.com", "messenger.com"} {
		if h == d || strings.HasSuffix(h, "."+d) {
			return true
		}
	}
	return false
}

// keepE2EE connects the E2EE side of session cli; whatsmeow reconnects by
// itself only after a first successful connect.
func (c *Core) keepE2EE(cli *messagix.Client) {
	for wait := 5 * time.Second; c.client() == cli; wait = min(2*wait, 5*time.Minute) {
		err := c.connectE2EE(c.ctx, cli)
		if err == nil {
			return
		}
		c.log.Err(err).Dur("retry_in", wait).Msg("E2EE connect failed; encrypted chats unavailable")
		c.emit(Event{Type: "status", Status: "E2EE unavailable: " + err.Error()})
		select {
		case <-c.ctx.Done():
			return
		case <-time.After(wait):
		}
	}
}

// saveCookies writes a new session's cookies; the session before it stops
// being saved in the same step, so its late changes can't overwrite these.
func (c *Core) saveCookies(ck *cookies.Cookies) error {
	c.cookieMu.Lock()
	defer c.cookieMu.Unlock()
	c.cookieJar = nil
	return c.writeCookies(ck.GetAll()) // a copy: the session updates the cookies concurrently
}

// writeCookies writes vals unless the file already holds them. It replaces
// cookies.json in one step: written aside, synced, renamed. Under cookieMu.
func (c *Core) writeCookies(vals map[cookies.MetaCookieName]string) error {
	raw, err := json.Marshal(vals)
	if err != nil {
		return err
	}
	if bytes.Equal(raw, c.savedCookies) {
		return nil
	}
	tmp, err := os.CreateTemp(filepath.Dir(c.cookiePath), "cookies-*") // 0600
	if err != nil {
		return err
	}
	_, err = tmp.Write(raw)
	if err == nil {
		err = tmp.Sync()
	}
	if cerr := tmp.Close(); err == nil {
		err = cerr
	}
	if err == nil {
		err = os.Rename(tmp.Name(), c.cookiePath)
	}
	if err != nil {
		os.Remove(tmp.Name())
		return err
	}
	c.savedCookies = raw
	return nil
}

// shutdown disconnects, saves the cookies if a change is still waiting, then
// closes the database (which folds its write-ahead log back in) and gives up
// the data dir's lock. The core can't be used afterwards.
func (c *Core) shutdown() {
	c.log.Info().Msg("shutting down")
	c.stop()
	if cli := c.client(); cli != nil {
		cli.Disconnect()
		if wa := c.e2ee.Load(); wa != nil {
			wa.Disconnect()
		}
		c.saveSessionCookies() // a change still waiting out the gap
	}
	if c.store.readDB != nil {
		if err := c.store.readDB.Close(); err != nil {
			c.log.Err(err).Msg("closing the read database")
		}
	}
	if err := c.store.db.Close(); err != nil {
		c.log.Err(err).Msg("closing the database")
	}
	c.lock.Close()
}

// loadCookies accepts {"name": "value"} with values as strings or bare numbers
// (c_user is often pasted as a number).
func loadCookies(path string) (*cookies.Cookies, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var vals map[string]any
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber() // keeps big ids exact
	if err := dec.Decode(&vals); err != nil {
		return nil, fmt.Errorf("cookies: %w", err)
	}
	strVals := make(map[string]string, len(vals))
	for k, v := range vals {
		strVals[k] = strings.TrimSpace(fmt.Sprint(v))
	}
	strRaw, _ := json.Marshal(strVals)
	ck := &cookies.Cookies{Platform: types.Facebook}
	if err := json.Unmarshal(strRaw, ck); err != nil {
		return nil, err
	}
	if missing := ck.GetMissingCookieNames(); len(missing) > 0 {
		return nil, fmt.Errorf("missing cookies: %v", missing)
	}
	return ck, nil
}
