package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strconv"
	"sync"
	"sync/atomic"
	"time"

	"github.com/rs/zerolog"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waCommon"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	"go.mau.fi/whatsmeow/store/sqlstore"
	waTypes "go.mau.fi/whatsmeow/types"
	"go.mau.fi/whatsmeow/types/events"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/httpclient"
	"go.mau.fi/mautrix-meta/pkg/messagix/methods"
	"go.mau.fi/mautrix-meta/pkg/messagix/securehistory"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

// Reads on another device of chats with an E2EE side arrive as this LS
// procedure, (thread_key, watermark_ms), same args as markThreadReadV2.
func init() { table.SPTable["receiveMarkThreadReadNative"] = "LSMarkThreadReadV2" }

// Event is pushed to the app through the event callback.
type Event struct {
	Type    string       `json:"type"` // "message" | "thread" | "status" | "history" | "login"
	Message *Message     `json:"message,omitempty"`
	Thread  *Thread      `json:"thread,omitempty"`
	Status  string       `json:"status,omitempty"`
	Login   *loginParams `json:"login,omitempty"` // the session ended: log in again
}

type Core struct {
	log      zerolog.Logger
	ctx      context.Context // until shutdown
	stop     context.CancelFunc
	lock     *os.File                         // the data dir's lock, held while the core runs
	offline  bool                             // never talk to Meta (MGC_OFFLINE)
	online   gate                             // logged in and connected
	cli      atomic.Pointer[messagix.Client]  // the session's; a new login replaces it
	e2ee     atomic.Pointer[whatsmeow.Client] // nil until connected
	e2eeUp   gate
	store    *Store
	me       atomic.Int64 // 0 until the account is known
	emit     func(Event)
	mediaDir string

	container     *sqlstore.Container
	cookiePath    string
	cookieMu      sync.Mutex       // one cookies.json write at a time
	savedCookies  []byte           // what cookies.json holds, under cookieMu
	cookieJar     *cookies.Cookies // the current session's, under cookieMu
	cookieTimerMu sync.Mutex
	cookieNext    time.Time  // when the next cookie save may run at once
	cookieLater   bool       // a save is waiting for cookieNext
	connectMu     sync.Mutex // one login at a time; guards account
	account       int64      // whose the data dir is, 0 for a new one

	// holes to fill, one page at a time; gapQueued holds the threads waiting
	gapOnce   sync.Once
	gapQueue  chan gapFill
	gapMu     sync.Mutex
	gapQueued map[int64]bool
	// newest Lightspeed message stored when the socket dropped; 0 while connected
	droppedAt atomic.Int64

	// threads whose list entry changed; flushed as one event each per batch
	dirtyMu sync.Mutex
	dirty   map[int64]bool

	// oldest thread row seen since the last reset, per kind (E2EE or not):
	// how backfillThreads tells that the page it asked for has arrived
	pageMu  sync.Mutex
	pageMin [2]threadCursor

	historyMu     sync.Mutex
	historyDev    *securehistory.Device
	historyBackup *securehistory.Backup // non-nil: a PIN backup exists that we haven't enrolled into
}

func (c *Core) client() *messagix.Client { return c.cli.Load() }

// gate is a state others wait for, such as being connected.
type gate struct {
	mu   sync.Mutex
	ch   chan struct{} // closed while open
	open bool
}

func (g *gate) set(open bool) {
	g.mu.Lock()
	defer g.mu.Unlock()
	if g.ch == nil {
		g.ch = make(chan struct{})
	}
	if open && !g.open {
		close(g.ch)
	} else if !open && g.open {
		g.ch = make(chan struct{})
	}
	g.open = open
}

func (g *gate) isOpen() bool {
	g.mu.Lock()
	defer g.mu.Unlock()
	return g.open
}

// wait reports whether the gate is open, or opens within d.
func (g *gate) wait(ctx context.Context, d time.Duration) bool {
	g.mu.Lock()
	if g.ch == nil {
		g.ch = make(chan struct{})
	}
	ch := g.ch
	g.mu.Unlock()
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case <-ch:
		return true
	case <-t.C:
	case <-ctx.Done():
	}
	return false
}

// connectWait is how long a call that needs Meta waits for a connection
// that's still being made (at startup, or a login) before giving up.
const connectWait = 30 * time.Second

// needOnline waits for the connection to Meta; in offline mode it refuses.
func (c *Core) needOnline() error {
	if c.offline {
		return errOffline
	}
	if !c.online.wait(c.ctx, connectWait) {
		return fmt.Errorf("not connected to Messenger")
	}
	return nil
}

// waClient waits for the E2EE connection, which comes up after the main one.
func (c *Core) waClient() (*whatsmeow.Client, error) {
	if err := c.needOnline(); err != nil {
		return nil, err
	}
	if !c.e2eeUp.wait(c.ctx, connectWait) {
		return nil, fmt.Errorf("E2EE not connected")
	}
	return c.e2ee.Load(), nil
}

// handleMeta handles one session's events; those of a replaced client are ignored.
func (c *Core) handleMeta(cli *messagix.Client, ctx context.Context, evt any) {
	if c.client() != cli {
		return
	}
	switch evt := evt.(type) {
	case *table.LSTable:
		c.handleTable(evt)
	case *messagix.ConnectedEvent:
		c.emit(Event{Type: "status", Status: "connected"})
		c.droppedAt.Store(0) // a first sync, which backfills instead
		go c.backfillThreads(ctx, cli)
	case *messagix.ReconnectedEvent:
		c.emit(Event{Type: "status", Status: "connected"})
		c.catchUp(c.droppedAt.Swap(0))
	case *messagix.TransientDisconnectEvent:
		c.emit(Event{Type: "status", Status: "reconnecting"})
		if c.droppedAt.Load() == 0 {
			c.droppedAt.Store(c.store.newestLS())
		}
	case *messagix.PermanentErrorEvent:
		c.log.Err(evt.Err).Msg("permanent socket error")
		if reason := loginReason(evt.Err); reason != "" {
			// the session is over; a new login replaces this client
			c.online.set(false)
			c.emit(Event{Type: "login", Login: loginNeeded(reason).Login})
			return
		}
		c.emit(Event{Type: "status", Status: "error: " + evt.Err.Error()})
	}
}

// backfillThreads pages the thread list: sync group 1 is the regular inbox,
// 95 holds the E2EE threads (that's where 1:1 chats live nowadays). It pages
// session cli, and stops if a new login replaces it.
func (c *Core) backfillThreads(ctx context.Context, cli *messagix.Client) {
	// Meta's first snapshot holds only the few most recent threads; the rest,
	// including any that changed while we were offline, come from walking the
	// whole list again. Pages arrive asynchronously over the socket, and for
	// E2EE (group 95) Meta sends no range update, so the library's next-page
	// marker never moves: advance it ourselves from the oldest row the page
	// brought, and stop when a page brings nothing older. What's already
	// stored can't be the signal: it would skip straight past the middle.
	for _, group := range []int64{1, 95} {
		e2ee := group == 95
		// known limit: 20 pages (some hundreds of threads); older chats aren't listed
		for page := 0; page < 20 && c.client() == cli; page++ {
			ks := cli.GetSyncGroupKeyStore(group)
			if ks == nil || !ks.HasMoreBefore {
				break
			}
			before := ks.MinLastActivityTimestampMs
			c.resetPageMin(e2ee)
			_, tbl, err := cli.FetchMoreThreads(ctx, group)
			if err != nil {
				c.log.Err(err).Int64("group", group).Msg("fetch threads")
				break
			}
			c.handleTable(tbl) // the reply may carry rows besides the ones sent over the socket
			var got threadCursor
			for i := 0; i < 20; i++ { // up to 10s for the page to arrive
				got = c.pageMinOf(e2ee)
				if (got.ts != 0 && got.ts < before) || ks.MinLastActivityTimestampMs != before {
					break
				}
				time.Sleep(500 * time.Millisecond)
			}
			if ks.MinLastActivityTimestampMs == before { // library didn't advance it
				if got.ts == 0 || got.ts >= before {
					break
				}
				ks.MinThreadKey, ks.MinLastActivityTimestampMs = got.key, got.ts
			}
			c.log.Debug().Int64("group", group).Int("page", page).Int64("min_ts", ks.MinLastActivityTimestampMs).Msg("thread page")
		}
	}
	if c.client() != cli {
		return // the new session runs its own backfill
	}
	c.log.Info().Msg("thread backfill done")
	c.prefetchRecent(ctx)
	c.repairGaps()
}

// repairGaps fills holes left before leavesGap caught them. A recent reply
// whose original isn't stored, in a thread with older messages stored, is
// the sign of one; the fill starts at the thread's newest such reply. A reply
// to something older than what's stored costs one page on each start, for as
// long as it is recent.
func (c *Core) repairGaps() {
	week := time.Now().Add(-7 * 24 * time.Hour).UnixMilli()
	rows, err := c.store.db.Query(`SELECT m.thread_key, m.id, MAX(m.ts) FROM messages m
		WHERE m.e2ee=0 AND m.reply_to!='' AND m.ts>?
		AND NOT EXISTS (SELECT 1 FROM messages r WHERE r.id=m.reply_to)
		AND EXISTS (SELECT 1 FROM messages o WHERE o.thread_key=m.thread_key AND o.e2ee=0 AND o.ts<m.ts)
		GROUP BY m.thread_key`, week)
	if err != nil {
		c.log.Err(err).Msg("repair gaps")
		return
	}
	var fills []gapFill
	for rows.Next() {
		var g gapFill
		rows.Scan(&g.key, &g.id, &g.ts)
		fills = append(fills, g)
	}
	rows.Close()
	for _, g := range fills {
		if fb := c.store.predecessor(g.key); fb != 0 {
			g.key = fb // the Lightspeed thread an E2EE one was migrated from
		}
		c.queueGap(g)
	}
}

// catchUp checks behind what a reconnect brought. Meta's resync sends only
// each thread's newest message, not a page with a range, so leavesGap never
// sees it; the page before the oldest message that came in since the drop
// either meets what's stored or starts the fill.
func (c *Core) catchUp(since int64) {
	if since == 0 {
		return
	}
	rows, err := c.store.db.Query(`SELECT thread_key, id, MIN(ts) FROM messages
		WHERE e2ee=0 AND ts>? GROUP BY thread_key`, since)
	if err != nil {
		c.log.Err(err).Msg("catch up")
		return
	}
	var fills []gapFill
	for rows.Next() {
		var g gapFill
		rows.Scan(&g.key, &g.id, &g.ts)
		fills = append(fills, g)
	}
	rows.Close()
	for _, g := range fills {
		if fb := c.store.predecessor(g.key); fb != 0 {
			g.key = fb
		}
		c.queueGap(g)
	}
}

type threadCursor struct{ key, ts int64 }

func kindIndex(e2ee bool) int {
	if e2ee {
		return 1
	}
	return 0
}

func (c *Core) resetPageMin(e2ee bool) {
	c.pageMu.Lock()
	c.pageMin[kindIndex(e2ee)] = threadCursor{}
	c.pageMu.Unlock()
}

func (c *Core) pageMinOf(e2ee bool) threadCursor {
	c.pageMu.Lock()
	defer c.pageMu.Unlock()
	return c.pageMin[kindIndex(e2ee)]
}

func (c *Core) notePageRow(e2ee bool, key, ts int64) {
	if ts <= 0 {
		return
	}
	c.pageMu.Lock()
	if m := &c.pageMin[kindIndex(e2ee)]; m.ts == 0 || ts < m.ts {
		*m = threadCursor{key, ts}
	}
	c.pageMu.Unlock()
}

// prefetchRecent loads the first page of recent threads that have nothing
// stored, so opening them doesn't wait on Meta (1.5-2s per thread otherwise).
// One thread at a time, with pauses, to stay a polite client.
func (c *Core) prefetchRecent(ctx context.Context) {
	rows, err := c.store.db.Query(`SELECT key FROM threads t WHERE type IN (1,2,15,16)
		AND NOT EXISTS (SELECT 1 FROM messages m WHERE m.thread_key=t.key)
		ORDER BY last_activity DESC LIMIT 25`)
	if err != nil {
		c.log.Err(err).Msg("prefetch")
		return
	}
	var keys []int64
	for rows.Next() {
		var k int64
		rows.Scan(&k)
		keys = append(keys, k)
	}
	rows.Close()
	start := time.Now()
	for _, key := range keys {
		var err error
		if table.ThreadType(c.store.threadType(key)).IsWhatsApp() {
			_, _, err = c.fetchOlder(ctx, key) // archive page (or the pre-E2EE thread without a PIN)
		} else {
			err = c.refreshThread(ctx, key)
		}
		if err != nil {
			c.log.Warn().Err(err).Int64("thread", key).Msg("prefetch")
		}
		select {
		case <-time.After(300 * time.Millisecond):
		case <-ctx.Done():
			return
		}
	}
	c.log.Info().Int("threads", len(keys)).Dur("took", time.Since(start)).Msg("prefetch done")
}

func (c *Core) handleTable(t *table.LSTable) {
	if t == nil {
		return
	}
	dumpAny(t)
	s := c.store
	for _, l := range t.LSCreateOpenToE2EEThreadLink {
		c.check(s.setHybrid(l.OpenThreadID, l.ArmadilloThreadID))
	}
	for _, h := range t.LSVerifyHybridThreadExists {
		c.check(s.setHybrid(h.ThreadKey, h.ThreadJID))
	}
	for _, h := range t.LSUpdateThreadAuthorityAndMappingWithOTIDFromJID {
		c.check(s.setHybrid(h.ThreadKey, h.ThreadJID))
	}
	for _, ct := range t.LSVerifyContactRowExists {
		c.check(s.upsertContact(ct.ContactId, ct.Name, ct.ProfilePictureUrl))
	}
	for _, ct := range t.LSDeleteThenInsertContact {
		c.check(s.upsertContact(ct.Id, ct.Name, ct.ProfilePictureUrl))
	}
	changed := map[int64]bool{}
	// The two thread tables are different types with the same fields. key is
	// Meta's key; the thread is stored under the canonical one.
	upsert := func(key int64, name string, typ table.ThreadType, snippet string, activity, read int64, picture, emoji string) {
		c.notePageRow(typ.IsWhatsApp(), key, activity)
		key = s.canonical(key)
		c.check(s.upsertThread(Thread{Key: key, Name: name, Type: int64(typ), Snippet: snippet, LastActivity: activity, LastRead: read, Picture: picture, Emoji: emoji}))
		changed[key] = true
	}
	for _, th := range t.LSDeleteThenInsertThread {
		upsert(th.ThreadKey, th.ThreadName, th.ThreadType, th.Snippet, th.LastActivityTimestampMs, th.LastReadWatermarkTimestampMs, th.ThreadPictureUrl, th.CustomEmoji)
	}
	for _, th := range t.LSUpdateOrInsertThread {
		upsert(th.ThreadKey, th.ThreadName, th.ThreadType, th.Snippet, th.LastActivityTimestampMs, th.LastReadWatermarkTimestampMs, th.ThreadPictureUrl, th.CustomEmoji)
	}
	// read on another device
	readOnOtherDevice := func(threadKey, ts int64) {
		if key := s.canonical(threadKey); s.setLastRead(key, ts) {
			changed[key] = true
		}
	}
	for _, r := range t.LSMarkThreadRead {
		readOnOtherDevice(r.ThreadKey, r.LastReadWatermarkTimestampMs)
	}
	for _, r := range t.LSMarkThreadReadV2 {
		readOnOtherDevice(r.ThreadKey, r.LastReadWatermarkTimestampMs)
	}
	for _, p := range t.LSAddParticipantIdToGroupThread {
		key := s.canonical(p.ThreadKey)
		c.check(s.addParticipant(key, p.ContactId, p.Nickname, p.ReadWatermarkTimestampMs))
		changed[key] = true
	}
	for _, r := range t.LSUpdateReadReceipt { // someone else read up to here
		if key := s.canonical(r.ThreadKey); s.setReadMark(key, r.ContactId, r.ReadWatermarkTimestampMs) {
			changed[key] = true
		}
	}
	for _, p := range t.LSRemoveParticipantFromThread {
		key := s.canonical(p.ThreadKey)
		c.check(s.removeParticipant(key, p.ParticipantId))
		changed[key] = true
	}
	upserts, inserts := t.WrapMessages()
	for _, u := range upserts {
		if id, ts, ok := c.leavesGap(u); ok {
			c.queueGap(gapFill{u.Range.ThreadKey, id, ts})
		}
		inserts = append(inserts, u.Messages...)
		// a history page that reached the start of the thread
		if u.Range != nil && !u.Range.HasMoreBefore {
			c.check(s.markLSDone(s.canonical(u.Range.ThreadKey)))
		}
	}
	for _, r := range t.LSUpdateExistingMessageRange {
		if r.UnknownBool2 && !r.UnknownBool3 { // see LSUpdateExistingMessageRange: "no more before"
			c.check(s.markLSDone(s.canonical(r.ThreadKey)))
		}
	}
	for _, m := range inserts {
		if m.IsUnsent { // may have been stored before it was unsent
			c.applyWA(0, "", 0, 0, waContent{Unsend: m.MessageId})
			continue
		}
		text, media, replyTo, replyText := lsMessage(m)
		c.addMessage(Message{ID: m.MessageId, Otid: m.OfflineThreadingId, ThreadKey: s.canonical(m.ThreadKey), Sender: m.SenderId, TS: m.TimestampMs,
			Text: text, Media: media, ReplyTo: replyTo, ReplyText: replyText, Mentions: lsMentions(m)})
		for _, r := range m.Reactions {
			c.react(r.MessageId, r.ActorId, r.Reaction)
		}
	}
	// besides unsends this table carries pinned-message copies, which we skip
	for _, m := range t.LSDeleteThenInsertMessage {
		if m.IsUnsent {
			c.applyWA(0, "", 0, 0, waContent{Unsend: m.MessageId})
		}
	}
	for _, e := range t.LSEditMessage {
		if m, ok := s.editMessage(e.MessageID, 0, e.Text, nil); ok {
			c.emit(Event{Type: "message", Message: &m})
		}
	}
	for _, r := range t.LSUpsertReaction {
		c.react(r.MessageId, r.ActorId, r.Reaction)
	}
	for _, r := range t.LSDeleteReaction {
		c.react(r.MessageId, r.ActorId, "")
	}
	for key := range changed {
		c.touch(key)
	}
	c.flushThreads()
}

// leavesGap reports whether a page of Lightspeed messages may have a hole
// below it, and if so the page's oldest message to fetch before. After the
// socket was down for a while (a sleeping laptop), Meta's catch-up brings only
// each thread's latest page. It is checked before the page is stored: a page
// whose oldest message is already stored joins what we have, and one with
// nothing stored below it is ordinary older history.
func (c *Core) leavesGap(u *table.UpsertMessages) (id string, ts int64, ok bool) {
	if u.Range == nil || !u.Range.HasMoreBefore || len(u.Messages) == 0 {
		return "", 0, false
	}
	oldest := u.Messages[0]
	for _, m := range u.Messages {
		if m.TimestampMs < oldest.TimestampMs {
			oldest = m
		}
	}
	key := c.store.canonical(u.Range.ThreadKey)
	if c.store.hasMessage(oldest.MessageId) || !c.store.hasLSBefore(key, oldest.TimestampMs) {
		return "", 0, false
	}
	return oldest.MessageId, oldest.TimestampMs, true
}

// gapFill is a page to fetch: the one before message id at ts in Lightspeed
// thread key.
type gapFill struct {
	key int64
	id  string
	ts  int64
}

// queueGap adds a page to fetch, unless the thread already has one waiting.
// After a long sleep many threads may have holes at once; one worker fetches
// them in turn, as politely as prefetchRecent.
func (c *Core) queueGap(g gapFill) {
	c.gapOnce.Do(func() {
		c.gapQueue = make(chan gapFill, 1000) // room for every thread catchUp may queue at once
		c.gapQueued = map[int64]bool{}
		go c.fillGaps()
	})
	c.gapMu.Lock()
	defer c.gapMu.Unlock()
	if c.gapQueued[g.key] {
		return
	}
	select {
	case c.gapQueue <- g:
		c.gapQueued[g.key] = true
	default: // full: the thread's next page brings it back
	}
}

// fillGaps asks for each queued page. A page arrives over the socket and
// goes through leavesGap again, so a hole is filled page by page until a page
// meets what's stored.
func (c *Core) fillGaps() {
	for g := range c.gapQueue {
		c.gapMu.Lock()
		delete(c.gapQueued, g.key)
		c.gapMu.Unlock()
		c.fetchBefore(g)
		select {
		case <-time.After(300 * time.Millisecond):
		case <-c.ctx.Done():
			return
		}
	}
}

func (c *Core) fetchBefore(g gapFill) {
	cli := c.client()
	if cli == nil {
		return
	}
	if err := cli.WaitUntilCanSendMessages(c.ctx, 15*time.Second); err != nil {
		c.log.Warn().Err(err).Int64("thread", g.key).Msg("fill gap")
		return
	}
	task := &socket.FetchMessagesTask{ThreadKey: g.key, ReferenceTimestampMs: g.ts, ReferenceMessageId: g.id, SyncGroup: 1, Cursor: cli.GetCursor(1)}
	tbl, err := cli.ExecuteTasks(c.ctx, task)
	if err != nil {
		c.log.Warn().Err(err).Int64("thread", g.key).Msg("fill gap")
	}
	c.handleTable(tbl)
}

func (c *Core) addMessage(m Message) {
	changed, err := c.store.addMessage(m)
	if c.check(err) && changed {
		if m.Sender == c.me.Load() { // whoever writes has read the thread
			c.store.setLastRead(m.ThreadKey, m.TS)
		}
		c.emitMessage(m.ID)
		c.touch(m.ThreadKey) // snippet and order changed
	}
}

// touch marks a thread's list entry as changed. Callers that process a batch
// (a Lightspeed table, an archive page) flush once at the end, so a 50-message
// page costs one thread query and one event instead of fifty.
func (c *Core) touch(key int64) {
	c.dirtyMu.Lock()
	if c.dirty == nil {
		c.dirty = map[int64]bool{}
	}
	c.dirty[key] = true
	c.dirtyMu.Unlock()
}

func (c *Core) flushThreads() {
	c.dirtyMu.Lock()
	keys := c.dirty
	c.dirty = nil
	c.dirtyMu.Unlock()
	for key := range keys {
		if th, err := c.store.thread(key); err == nil {
			c.emit(Event{Type: "thread", Thread: &th})
		}
	}
}

// refreshThread asks Lightspeed for a thread's newest messages, which covers
// whatever arrived while we were offline. E2EE threads need nothing: their
// server queues messages for our device until we reconnect.
func (c *Core) refreshThread(ctx context.Context, key int64) error {
	if table.ThreadType(c.store.threadType(key)).IsWhatsApp() {
		return nil
	}
	if err := c.client().WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return err
	}
	tbl, err := c.client().ExecuteTasks(ctx, &socket.CreateThreadTask{ThreadFBID: key, SyncGroup: 1})
	c.handleTable(tbl)
	return err
}

// emitMessage sends the stored state, so the UI always gets reactions and
// sender names along with the message.
func (c *Core) emitMessage(id string) {
	if m, ok := c.store.message(id); ok {
		c.emit(Event{Type: "message", Message: &m})
	}
}

func (c *Core) react(msgID string, actor int64, emoji string) {
	if changed, err := c.store.setReaction(msgID, actor, emoji); c.check(err) && changed {
		c.emitMessage(msgID)
	}
}

func (c *Core) check(err error) bool {
	if err != nil {
		c.log.Err(err).Msg("store")
	}
	return err == nil
}

// connectE2EE connects the E2EE side of session cli.
func (c *Core) connectE2EE(ctx context.Context, cli *messagix.Client) error {
	dev, err := c.container.GetFirstDevice(ctx)
	if err != nil {
		return err
	}
	cli.SetDevice(dev)
	if dev.ID == nil {
		c.log.Info().Msg("registering new E2EE device")
		if err := cli.RegisterE2EE(ctx, c.me.Load()); err != nil {
			return fmt.Errorf("register e2ee: %w", err)
		}
		if err := dev.Save(ctx); err != nil {
			return err
		}
	}
	wa, err := cli.PrepareE2EEClient()
	if err != nil {
		return err
	}
	if c.client() != cli {
		return nil // a new login replaced this session; its own keepE2EE connects
	}
	wa.AddEventHandler(c.handleE2EE)
	c.e2ee.Store(wa) // before Connect: its Connected event already needs it
	if err := wa.Connect(); err != nil {
		c.e2ee.Store(nil)
		return err
	}
	c.e2eeUp.set(true)
	return nil
}

func (c *Core) handleE2EE(evt any) {
	switch evt := evt.(type) {
	case *events.FBMessage:
		key, _ := strconv.ParseInt(evt.Info.Chat.User, 10, 64)
		sender, _ := strconv.ParseInt(evt.Info.Sender.User, 10, 64)
		if evt.Info.PushName != "" && c.store.contactName(sender) == "" {
			c.check(c.store.upsertContact(sender, evt.Info.PushName, ""))
		}
		typ := int64(table.ENCRYPTED_OVER_WA_ONE_TO_ONE)
		if evt.Info.Chat.Server == waTypes.GroupServer {
			typ = int64(table.ENCRYPTED_OVER_WA_GROUP)
		}
		c.check(c.store.upsertThread(Thread{Key: key, Type: typ}))
		c.applyWA(key, evt.Info.ID, sender, evt.Info.Timestamp.UnixMilli(), waConvertSub(evt.Message, evt.FBApplication.GetMetadata(), nil))
		c.flushThreads()
	case *events.Receipt:
		if evt.Type != waTypes.ReceiptTypeRead && evt.Type != waTypes.ReceiptTypeReadSelf {
			break
		}
		// the receipt carries when it was read
		key, _ := strconv.ParseInt(evt.Chat.User, 10, 64)
		reader, _ := strconv.ParseInt(evt.Sender.User, 10, 64)
		if evt.Type == waTypes.ReceiptTypeReadSelf || evt.IsFromMe || reader == c.me.Load() {
			// read on another of our devices: Messenger sends these as plain
			// "read" receipts from our own user, not only as "read-self"
			if c.store.setLastRead(key, evt.Timestamp.UnixMilli()) {
				c.log.Info().Int64("thread", key).Msg("read on another device")
				c.touch(key)
				c.flushThreads()
			}
		} else if reader != 0 && c.store.setReadMark(key, reader, evt.Timestamp.UnixMilli()) {
			c.touch(key) // someone else read our messages
			c.flushThreads()
		}
	case *events.Connected:
		c.log.Info().Msg("E2EE connected")
		go c.checkHistoryBackup(c.ctx)
	case *events.Disconnected:
		c.log.Warn().Msg("E2EE disconnected")
	}
}

// applyWA stores one decoded E2EE payload, live or from the archive.
func (c *Core) applyWA(key int64, id string, sender, ts int64, w waContent) {
	switch {
	case w.Skip:
	case w.Unsend != "":
		// sender 0: Lightspeed, where the server already checked who may unsend
		if _, err := c.store.db.Exec(`UPDATE messages SET text='(unsent)', media='[]', mentions='[]', effects='[]' WHERE id=?1 AND (?2=0 OR sender=?2)`, w.Unsend, sender); c.check(err) {
			c.emitMessage(w.Unsend)
		}
	case w.ReactTo != "":
		c.react(w.ReactTo, sender, w.Reaction)
	case w.EditOf != "":
		text, mentions := resolveWAMentions(w.EditText, w.Mentions, func(id int64) string { return c.store.memberName(key, id) })
		if m, ok := c.store.editMessage(w.EditOf, sender, text, mentions); ok {
			c.emit(Event{Type: "message", Message: &m})
		}
	default:
		text, mentions := resolveWAMentions(w.Text, w.Mentions, func(id int64) string { return c.store.memberName(key, id) })
		c.addMessage(Message{ID: id, Otid: id, ThreadKey: key, Sender: sender, TS: ts, Text: text, Mentions: mentions, Effects: shiftEffects(w.Text, text, w.Effects), Media: w.Media, ReplyTo: w.ReplyTo, E2EE: true})
	}
}

func (c *Core) chatJID(key int64) waTypes.JID {
	jid := waTypes.NewJID(strconv.FormatInt(key, 10), waTypes.MessengerServer)
	if table.ThreadType(c.store.threadType(key)) == table.ENCRYPTED_OVER_WA_GROUP {
		jid.Server = waTypes.GroupServer
	}
	return jid
}

func waWrap(content *waConsumerApplication.ConsumerApplication_Content) *waConsumerApplication.ConsumerApplication {
	return &waConsumerApplication.ConsumerApplication{
		Payload: &waConsumerApplication.ConsumerApplication_Payload{
			Payload: &waConsumerApplication.ConsumerApplication_Payload_Content{Content: content},
		},
	}
}

// send sends a message: text, attachments or both, optionally as a reply and
// with people tagged. otid is the client's id for it (0 = make one); the
// stored message carries it, which is how the UI swaps its optimistic bubble
// for the real one. Attachments go first, each E2EE one as its own message
// and the Lightspeed ones together; the text follows as its own message.
// Whichever message is sent last carries otid.
func (c *Core) send(ctx context.Context, key int64, text, replyTo string, otid int64, mentions []Mention, files []upload) error {
	if !validMentions(text, mentions) {
		return fmt.Errorf("invalid mentions")
	}
	if otid == 0 {
		otid = methods.GenerateEpochID()
	}
	var reply *Message
	if replyTo != "" {
		if m, ok := c.store.message(replyTo); ok {
			reply = &m
		}
	}
	if table.ThreadType(c.store.threadType(key)).IsWhatsApp() {
		return c.sendE2EE(ctx, key, text, reply, otid, mentions, files)
	}
	if err := c.client().WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return err
	}
	var fbids []int64
	if len(files) > 0 && !c.store.hasOtid(key, lsMediaOtid(otid, text)) {
		for _, f := range files {
			resp, err := c.client().GetHTTP().SendMercuryUploadRequest(ctx, key, &httpclient.MercuryUploadMedia{Filename: f.Name, MimeType: f.Mime, MediaData: f.Data})
			if err != nil {
				return fmt.Errorf("uploading %s: %w", f.Name, err)
			}
			id := resp.Payload.RealMetadata.GetFbId()
			if id == 0 {
				return fmt.Errorf("uploading %s: Meta returned no attachment id", f.Name)
			}
			fbids = append(fbids, id)
		}
	}
	// one at a time, so a refused attachment fails the send instead of the
	// text's echo clearing the pending message
	for _, t := range lsSendTasks(key, text, reply, otid, mentions, len(files) > 0, fbids) {
		if c.store.hasOtid(key, t.Otid) {
			continue // delivered by an earlier try of this send
		}
		tbl, err := c.client().ExecuteTasks(ctx, t)
		if err == nil {
			err = lsSendError(tbl, t.Otid)
		}
		if err != nil {
			return err
		}
	}
	return nil // the messages themselves come back through the socket as an LSTable
}

// partID is the id of part i (an attachment) of the send whose client id is
// otid. Derived rather than random, so a retry reuses it and can tell what
// was already delivered. Client and messagix ids always end in 42 (the low
// 12 bits), so 43 and up can't collide with any of them.
func partID(otid int64, i int) int64 {
	return otid&^0xfff | int64(43+i)
}

// lsMediaOtid is the otid of a Lightspeed send's attachments, which go first.
func lsMediaOtid(otid int64, text string) int64 {
	if text == "" {
		return otid
	}
	return partID(otid, 0)
}

// lsSendError reads Meta's answer to one send: it confirms the message by
// replacing the optimistic one, or says why not.
func lsSendError(tbl *table.LSTable, otid int64) error {
	id := strconv.FormatInt(otid, 10)
	if tbl != nil {
		for _, r := range tbl.LSReplaceOptimsiticMessage {
			if r.OfflineThreadingId == id && r.MessageId != "" {
				return nil
			}
		}
		for _, f := range tbl.LSMarkOptimisticMessageFailed {
			return fmt.Errorf("Meta refused the message: %s", f.Message)
		}
		for _, f := range tbl.LSHandleFailedTask {
			return fmt.Errorf("Meta refused the message: %s", f.Message)
		}
	}
	return fmt.Errorf("Meta didn't confirm the message")
}

// lsSendTasks builds the Lightspeed sends: one for the attachments (if
// media), one for the text. The reply goes on the first, otid on the last.
func lsSendTasks(key int64, text string, reply *Message, otid int64, mentions []Mention, media bool, fbids []int64) []*socket.SendMessageTask {
	base := func() *socket.SendMessageTask {
		return &socket.SendMessageTask{
			ThreadId:         key,
			Source:           table.MESSENGER_INBOX_IN_THREAD,
			InitiatingSource: table.FACEBOOK_INBOX,
			SendType:         table.TEXT,
			SyncGroup:        1,
		}
	}
	var tasks []*socket.SendMessageTask
	if media {
		t := base()
		t.Otid = lsMediaOtid(otid, text)
		t.SendType = table.MEDIA
		t.AttachmentFBIds = fbids
		tasks = append(tasks, t)
	}
	if text != "" {
		t := base()
		t.Otid = otid
		t.Text = text
		if len(mentions) > 0 {
			var ms socket.Mentions
			for _, m := range mentions {
				ms = append(ms, socket.Mention{ID: m.ID, Offset: m.Offset, Length: m.Length, Type: socket.MentionTypePerson})
			}
			t.MentionData = ms.ToData()
		}
		tasks = append(tasks, t)
	}
	if reply != nil && !reply.E2EE && len(tasks) > 0 {
		tasks[0].ReplyMetaData = &socket.ReplyMetaData{ReplyMessageId: reply.ID, ReplySourceType: 1, ReplySender: reply.Sender}
	}
	return tasks
}

// sendE2EE sends over the E2EE socket, which doesn't echo our own sends
// back: each message is stored here once the server has taken it.
func (c *Core) sendE2EE(ctx context.Context, key int64, text string, reply *Message, otid int64, mentions []Mention, files []upload) error {
	wa, err := c.waClient()
	if err != nil {
		return err
	}
	chat := c.chatJID(key)
	meta := &waMsgApplication.MessageApplication_Metadata{}
	if reply != nil && reply.E2EE { // a pre-migration Lightspeed message can't be quoted over E2EE
		meta.QuotedMessage = &waMsgApplication.MessageApplication_Metadata_QuotedMessage{
			StanzaID:    proto.String(reply.ID),
			Participant: proto.String(waTypes.NewJID(strconv.FormatInt(reply.Sender, 10), waTypes.MessengerServer).String()),
		}
	}
	// the quote goes on the first message only
	quoted := func(m *Message) {
		if meta.QuotedMessage != nil {
			m.ReplyTo = reply.ID
			meta = &waMsgApplication.MessageApplication_Metadata{}
		}
	}
	for i, f := range files {
		id := strconv.FormatInt(otid, 10)
		if text != "" || i < len(files)-1 {
			id = strconv.FormatInt(partID(otid, i), 10)
		}
		if _, ok := c.store.message(id); ok {
			// delivered by an earlier try of this send, quote and all
			meta = &waMsgApplication.MessageApplication_Metadata{}
			continue
		}
		mt := waMediaType(f)
		data := f.Data
		if f.Mime == "image/png" {
			data = pngNRGBA(data)
		}
		up, err := wa.Upload(ctx, data, mt)
		if err != nil {
			return fmt.Errorf("uploading %s: %w", f.Name, err)
		}
		content, tr, err := waMediaContent(f, data, up)
		if err != nil {
			return err
		}
		resp, err := wa.SendFBMessage(ctx, chat, waWrap(content), meta, whatsmeow.SendRequestExtra{ID: id})
		if err != nil {
			return err
		}
		kind := f.Kind
		if mt == whatsmeow.MediaDocument {
			kind = "file"
		} else if mt == whatsmeow.MediaVideo {
			kind = "video" // a GIF too, as received ones are stored
		}
		media := waMedia(tr, kind, mt, nil)
		media.W, media.H, media.Name = f.W, f.H, f.Name
		// what we sent is what a download would decrypt to: cache it now, so
		// showing our own picture doesn't fetch it back from Meta
		if err := c.cacheMedia(id, 0, data); err != nil {
			c.log.Warn().Err(err).Msg("caching sent media")
		}
		m := Message{ID: id, Otid: id, ThreadKey: key, Sender: c.me.Load(), TS: resp.Timestamp.UnixMilli(), Media: []Media{media}, E2EE: true}
		quoted(&m)
		c.addMessage(m)
		c.flushThreads()
	}
	id := strconv.FormatInt(otid, 10)
	if _, ok := c.store.message(id); ok || text == "" {
		return nil
	}
	wire, jids := waMentionText(text, mentions)
	resp, err := wa.SendFBMessage(ctx, chat, waWrap(&waConsumerApplication.ConsumerApplication_Content{
		Content: &waConsumerApplication.ConsumerApplication_Content_MessageText{
			MessageText: &waCommon.MessageText{Text: &wire, MentionedJID: jids},
		},
	}), meta, whatsmeow.SendRequestExtra{ID: id})
	if err != nil {
		return err
	}
	m := Message{ID: id, Otid: id, ThreadKey: key, Sender: c.me.Load(), TS: resp.Timestamp.UnixMilli(), Text: text, Mentions: mentions, E2EE: true}
	quoted(&m)
	c.addMessage(m)
	c.flushThreads()
	return nil
}

// lsKey is the Lightspeed thread to address for a thread's Lightspeed
// messages: the pre-E2EE predecessor of a migrated thread, else the thread itself.
func (c *Core) lsKey(key int64) int64 {
	if fb := c.store.predecessor(key); fb != 0 {
		return fb
	}
	return key
}

// markRead sends read receipts for everything others sent after the read
// watermark. A thread can mix protocols (an E2EE thread with pre-migration
// Lightspeed messages), so each side gets its own receipt.
func (c *Core) markRead(ctx context.Context, key int64) error {
	unread, err := c.store.unreadFrom(key)
	if err != nil {
		return err
	}
	if len(unread) == 0 {
		// the activity is a reaction, an edit or our own message: there's
		// nothing to send a receipt for, but the chat has still been seen
		c.markSeenLocally(key, 0)
		return nil
	}
	var lsTS int64
	waIDs := map[waTypes.JID][]string{} // by sender in groups; DMs use the empty JID
	chat := c.chatJID(key)
	for _, m := range unread {
		if !m.E2EE {
			lsTS = max(lsTS, m.TS)
			continue
		}
		var sender waTypes.JID
		if chat.Server == waTypes.GroupServer {
			sender = waTypes.NewJID(strconv.FormatInt(m.Sender, 10), waTypes.MessengerServer)
		}
		waIDs[sender] = append(waIDs[sender], m.ID)
	}
	var errs []error
	if lsTS > 0 {
		_, err := c.client().ExecuteTasks(ctx, &socket.ThreadMarkReadTask{ThreadId: c.lsKey(key), LastReadWatermarkTs: lsTS, SyncGroup: 1})
		errs = append(errs, err)
	}
	if len(waIDs) > 0 {
		wa, err := c.waClient()
		errs = append(errs, err)
		for sender, ids := range waIDs {
			if wa != nil {
				errs = append(errs, wa.MarkRead(ctx, ids, time.Now(), chat, sender))
			}
		}
	}
	if err := errors.Join(errs...); err != nil {
		return err
	}
	c.markSeenLocally(key, unread[len(unread)-1].TS)
	return nil
}

// markSeenLocally moves the read watermark up to the thread's last activity
// (or ts, if later) and tells the UI.
func (c *Core) markSeenLocally(key, ts int64) {
	th, _ := c.store.thread(key)
	if c.store.setLastRead(key, max(ts, th.LastActivity)) {
		if th, err := c.store.thread(key); err == nil {
			c.emit(Event{Type: "thread", Thread: &th})
		}
	}
}

// sendReaction sets (or with emoji "" removes) our reaction on a message.
// Which protocol to use depends on the message, not the thread: an E2EE
// thread can hold Lightspeed messages from before the migration.
func (c *Core) sendReaction(ctx context.Context, msgID, emoji string) error {
	m, ok := c.store.message(msgID)
	if !ok {
		return fmt.Errorf("unknown message")
	}
	now := time.Now().UnixMilli()
	if m.E2EE {
		wa, err := c.waClient()
		if err != nil {
			return err
		}
		chat := c.chatJID(m.ThreadKey)
		key := &waCommon.MessageKey{RemoteJID: proto.String(chat.String()), ID: proto.String(m.ID)}
		if m.Sender == c.me.Load() {
			key.FromMe = proto.Bool(true)
		}
		if chat.Server == waTypes.GroupServer {
			key.Participant = proto.String(waTypes.NewJID(strconv.FormatInt(m.Sender, 10), waTypes.MessengerServer).String())
		}
		_, err = wa.SendFBMessage(ctx, chat, waWrap(&waConsumerApplication.ConsumerApplication_Content{
			Content: &waConsumerApplication.ConsumerApplication_Content_ReactionMessage{
				ReactionMessage: &waConsumerApplication.ConsumerApplication_ReactionMessage{Key: key, Text: &emoji, SenderTimestampMS: &now},
			},
		}), nil, whatsmeow.SendRequestExtra{ID: strconv.FormatInt(methods.GenerateEpochID(), 10)})
		if err != nil {
			return err
		}
		c.react(m.ID, c.me.Load(), emoji) // no echo on E2EE
		return nil
	}
	_, err := c.client().ExecuteTasks(ctx, &socket.SendReactionTask{
		ThreadKey:       c.lsKey(m.ThreadKey),
		TimestampMs:     now,
		MessageID:       m.ID,
		ActorID:         c.me.Load(),
		Reaction:        emoji,
		SyncGroup:       1,
		SendAttribution: table.MESSENGER_INBOX_IN_THREAD,
	})
	return err // echoed back as LSUpsertReaction/LSDeleteReaction
}
