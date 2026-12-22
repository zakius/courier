package main

import (
	"context"
	"time"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

const (
	wakeTick            = time.Second
	wakeJump            = 30 * time.Second // wall elapsed on one tick that signals suspend
	refreshPause        = 1500 * time.Millisecond
	openFillPause       = 3 * time.Second
	bgFillPause         = 10 * time.Second
	minErrorBackoff     = 2 * time.Minute
	maxErrorBackoff     = 16 * time.Minute
	archiveFetchTimeout = 30 * time.Second
	recentWriteWindow   = 7 * 24 * time.Hour
	bgMaxAge            = 365 * 24 * time.Hour
	bgMaxPages          = 250
	maxPageTries        = 2
	echoWait            = 3 * time.Second // a confirmed send's message normally comes back within a second
	disconnectGrace     = 2 * time.Second // a request can fail before its socket's disconnect event lands
	// messagix resyncs a live reset in the background, page after page, each
	// within its response timeout; most finish well inside two of those
	resyncWindow = 2 * messagix.SyncResponseTimeout
	// pageTry ids for anchors that aren't messages
	refreshTry   = "refresh"
	e2eeCrawlTry = "e2ee-crawl"
)

type workKind int

const (
	workNone workKind = iota
	workRefresh
	workGap
	workCrawl
)

type workItem struct {
	kind   workKind
	key    int64
	e2ee   bool
	open   bool
	gap    gapMark
	pageTS int64
}

func (c *Core) wakeWorker() {
	select {
	case c.wake <- struct{}{}:
	default:
	}
}

func (c *Core) openChat(key int64, seq uint64) {
	c.openMu.Lock()
	if seq != 0 && seq < c.openSeq {
		c.openMu.Unlock()
		return
	}
	if seq != 0 {
		c.openSeq = seq
	}
	c.lastOpened.Store(key)
	c.openMu.Unlock()
	if key != 0 && !c.offline {
		c.check(c.store.resetSyncedActivity(key))
		c.wakeWorker()
	}
}

// fetchMissingEcho refreshes a chat whose confirmed sends never came back.
// Meta can stop pushing messages on a socket that still answers requests, and
// until its message arrives, a send isn't stored and can't be reacted to.
func (c *Core) fetchMissingEcho(key int64, sent []*socket.SendMessageTask) {
	for _, t := range sent {
		if c.store.hasOtid(key, t.Otid) {
			continue
		}
		c.log.Warn().Int64("thread", key).Int64("otid", t.Otid).Msg("sent message didn't come back; refreshing the chat")
		c.clearRefreshTries(false, key)
		c.check(c.store.resetSyncedActivity(key))
		c.wakeWorker()
		return
	}
}

func (c *Core) watchWake() {
	t := time.NewTicker(wakeTick)
	defer t.Stop()
	prev := time.Now()
	for {
		select {
		case <-c.ctx.Done():
			return
		case <-t.C:
			now := time.Now()
			slept := now.Round(0).Sub(prev.Round(0)) > wakeJump
			prev = now
			if slept {
				c.onWake()
			}
		}
	}
}

// onWake tears down half-open sockets after suspend instead of waiting for
// DGW's pong timeout (30s) or whatsmeow's keepalive fail window (3m, which
// uses monotonic time and ignores the sleep duration).
func (c *Core) onWake() {
	cli := c.client()
	wa := c.e2ee.Load()
	if cli == nil && wa == nil {
		return
	}
	c.log.Info().Msg("woke from sleep; reconnecting")
	c.connGen.Add(1)
	if cli != nil && cli.IsConnected() {
		c.lsReady.set(false)
		cli.ForceReconnect()
	}
	if wa != nil && wa.IsConnected() {
		c.e2eeUp.set(false)
		c.e2eeSynced.Store(false)
		go wa.ResetConnection()
	}
}

type pageTryKey struct {
	e2ee    bool
	key, ts int64
	id      string
}

// pageTry increments the attempt count for a page anchor (a gap, a crawl
// position, a chat's refresh) when inc is true, and reports whether it has
// reached maxPageTries failed/unanswered tries. A maxed anchor is skipped until
// its protocol reconnects, so one failing chat can't starve the rest.
func (c *Core) pageTry(e2ee bool, key, ts int64, id string, inc bool) bool {
	k := pageTryKey{e2ee, key, ts, id}
	c.pageTriesMu.Lock()
	defer c.pageTriesMu.Unlock()
	if inc {
		if c.pageTries == nil {
			c.pageTries = map[pageTryKey]int{}
		}
		c.pageTries[k]++
	}
	return c.pageTries[k] >= maxPageTries
}

// clearRefreshTries lets a chat that caught up be refreshed again in this
// connection, say when it's opened a second time.
func (c *Core) clearRefreshTries(e2ee bool, key int64) {
	c.pageTriesMu.Lock()
	delete(c.pageTries, pageTryKey{e2ee, key, 0, refreshTry})
	c.pageTriesMu.Unlock()
}

func (c *Core) clearPageTries(e2ee bool) {
	c.pageTriesMu.Lock()
	for k := range c.pageTries {
		if k.e2ee == e2ee {
			delete(c.pageTries, k)
		}
	}
	c.pageTriesMu.Unlock()
	if !e2ee {
		c.refreshing.Clear()
	}
}

// startResyncWindow treats the next tables as non-live: after a live
// SyncStatusResync, messagix fetches the resync's pages in a goroutine, and
// they'd otherwise look like live updates and hide holes.
func (c *Core) startResyncWindow() {
	c.resyncUntil.Store(time.Now().Add(resyncWindow).UnixMilli())
	// chats the resync left behind need the worker even if it's idle
	time.AfterFunc(resyncWindow, c.wakeWorker)
}

func (c *Core) inResyncWindow() bool {
	return time.Now().UnixMilli() < c.resyncUntil.Load()
}

func (c *Core) canFetchGap(key int64, g gapMark) bool {
	if c.offline || c.pageTry(g.E2EE, key, g.BeforeTS, g.BeforeID, false) || c.client() == nil {
		return false
	}
	if g.E2EE {
		return c.e2eeSynced.Load() && c.historyDevice() != nil
	}
	return c.lsReady.isOpen()
}

// pickWork selects the single highest-priority page to fetch next:
//  0. Latest-page catch-up of behind chats (open chat first), including no_backfill chats.
//  1. Open chat: its holes newest-first, then older history back to the thread's start.
//  2. Chats the user wrote in within the last 7 days: holes first, then older history.
//  3. All other chats, ordered by newest missing page.
//
// Background groups 2 and 3 cap each chat at 1 year back or 250 pages;
// chats listed under kv "no_backfill" skip groups 1-3 altogether.
func (c *Core) pickWork(now int64, lsUp, e2eeUp bool) workItem {
	if !lsUp && !e2eeUp {
		return workItem{}
	}
	open := c.lastOpened.Load()
	refreshDead := func(key int64, e2ee bool) bool { return c.pageTry(e2ee, key, 0, refreshTry, false) }
	if key, e2ee, ok := c.store.nextBehind(open, lsUp, e2eeUp, refreshDead); ok {
		return workItem{kind: workRefresh, key: key, e2ee: e2ee, open: key == open}
	}
	return c.pickFill(open, now, lsUp, e2eeUp)
}

func (c *Core) pickFill(open, now int64, lsUp, e2eeUp bool) workItem {
	excluded := c.store.noBackfill()
	cutoff := now - bgMaxAge.Milliseconds()
	recent := c.store.recentWrittenThreads(now - recentWriteWindow.Milliseconds())
	gaps, err := c.store.allGaps()
	if err != nil {
		c.log.Err(err).Msg("list gaps")
		return workItem{}
	}
	threads, err := c.store.crawlThreads()
	if err != nil {
		c.log.Err(err).Msg("list crawl threads")
		return workItem{}
	}
	hasHistDev := c.historyDevice() != nil

	makeGap := func(tg threadGap, isOpen bool) (workItem, bool) {
		if excluded[tg.Key] || (!isOpen && (tg.Gap.BeforeTS < cutoff || tg.Pages >= bgMaxPages)) || c.pageTry(tg.Gap.E2EE, tg.Key, tg.Gap.BeforeTS, tg.Gap.BeforeID, false) {
			return workItem{}, false
		}
		if (tg.Gap.E2EE && !e2eeUp) || (!tg.Gap.E2EE && !lsUp) {
			return workItem{}, false
		}
		return workItem{kind: workGap, key: tg.Key, e2ee: tg.Gap.E2EE, open: isOpen, gap: tg.Gap, pageTS: tg.Gap.BeforeTS}, true
	}
	makeCrawl := func(ct crawlThread, isOpen bool) (workItem, bool) {
		if excluded[ct.Key] || (!isOpen && ct.History.Pages >= bgMaxPages) {
			return workItem{}, false
		}
		typ := table.ThreadType(ct.Type)
		if typ.IsWhatsApp() && !ct.History.E2EEDone && hasHistDev {
			if !e2eeUp || c.pageTry(true, ct.Key, ct.History.E2EEBefore, e2eeCrawlTry, false) {
				return workItem{}, false
			}
			ts := ct.History.E2EEBefore
			if ts == 0 {
				ts = ct.OldestE2EE
			}
			if ts == 0 {
				ts = ct.LastActivity
			}
			if !isOpen && ts < cutoff {
				return workItem{}, false
			}
			return workItem{kind: workCrawl, key: ct.Key, e2ee: true, open: isOpen, pageTS: ts}, true
		}
		if (typ.IsWhatsApp() && ct.Predecessor == 0) || ct.History.LSDone || !lsUp || c.pageTry(false, ct.Key, ct.OldestLSTS, ct.OldestLSID, false) {
			return workItem{}, false
		}
		ts := ct.OldestLSTS
		if ts == 0 {
			ts = ct.History.E2EEBefore
		}
		if ts == 0 {
			ts = ct.LastActivity
		}
		if !isOpen && ts < cutoff {
			return workItem{}, false
		}
		return workItem{kind: workCrawl, key: ct.Key, open: isOpen, pageTS: ts}, true
	}
	pickBest := func(match func(int64) bool, isOpen, gapsFirst bool) workItem {
		var best workItem
		for _, tg := range gaps {
			if match(tg.Key) {
				if it, ok := makeGap(tg, isOpen); ok {
					best = it
					break // allGaps is ordered newest-first
				}
			}
		}
		if gapsFirst && best.kind != workNone {
			return best
		}
		for _, ct := range threads {
			if match(ct.Key) {
				if it, ok := makeCrawl(ct, isOpen); ok && (best.kind == workNone || it.pageTS > best.pageTS) {
					best = it
				}
			}
		}
		return best
	}

	if open != 0 && !excluded[open] {
		if it := pickBest(func(k int64) bool { return k == open }, true, true); it.kind != workNone {
			return it
		}
	}
	if len(recent) > 0 {
		if it := pickBest(func(k int64) bool { return recent[k] }, false, true); it.kind != workNone {
			return it
		}
	}
	return pickBest(func(int64) bool { return true }, false, false)
}

// Linux monotonic timers pause during suspend. Count suspended time toward
// retries without letting ordinary reconnects defeat server backoff.
func (c *Core) retryWait(d time.Duration) bool {
	start := time.Now()
	for d > 0 {
		select {
		case <-time.After(min(d, wakeTick)):
		case <-c.ctx.Done():
			return false
		}
		now := time.Now()
		d -= max(now.Sub(start), now.Round(0).Sub(start.Round(0)))
		start = now
	}
	return true
}

func (c *Core) sleepOrDone(d time.Duration) bool {
	select {
	case <-time.After(d):
		return true
	case <-c.wake:
		return true
	case <-c.ctx.Done():
		return false
	}
}

func (c *Core) fillLoop() {
	var refreshAt, openAt, bgAt time.Time
	var backoff time.Duration
	for {
		lsUp := c.lsReady.isOpen() && c.client() != nil
		e2eeUp := c.e2eeSynced.Load() && c.historyDevice() != nil && c.client() != nil
		item := c.pickWork(time.Now().UnixMilli(), lsUp, e2eeUp)
		if item.kind == workNone {
			select {
			case <-c.wake:
			case <-c.ctx.Done():
				return
			}
			continue
		}
		waitUntil := refreshAt
		if item.kind != workRefresh {
			if item.open && openAt.After(waitUntil) {
				waitUntil = openAt
			} else if !item.open && bgAt.After(waitUntil) {
				waitUntil = bgAt
			}
		}
		if wait := time.Until(waitUntil); wait > 0 {
			// Always re-pick after waiting so async LS replies, chat switches,
			// or no_backfill changes take effect before sending anything.
			if !c.sleepOrDone(wait) {
				return
			}
			continue
		}
		gen := c.connGen.Load()
		ran, err := c.runWork(item)
		now := time.Now()
		if err != nil {
			// A dropped connection (a wake's ForceReconnect, a network drop) fails
			// requests in flight; that's not Meta pushing back, and the reconnect
			// wakes us. Give the disconnect event time to arrive first.
			if !c.sleepOrDone(disconnectGrace) {
				return
			}
			up := c.lsReady.isOpen()
			if item.e2ee {
				up = c.e2eeSynced.Load()
			}
			if !up || c.connGen.Load() != gen {
				c.log.Info().Err(err).Msg("history fill interrupted by disconnect")
				continue
			}
			if backoff == 0 {
				backoff = minErrorBackoff
			} else {
				backoff = min(backoff*2, maxErrorBackoff)
			}
			c.log.Warn().Err(err).Dur("backoff", backoff).Msg("backing off history fill")
			// Uninterruptible: backoff must survive reconnects.
			if !c.retryWait(backoff) {
				return
			}
			continue
		}
		if !ran {
			continue
		}
		backoff = 0
		refreshAt = now.Add(refreshPause)
		if item.kind != workRefresh {
			openAt = now.Add(openFillPause)
			bgAt = now.Add(bgFillPause)
		}
	}
}

func (c *Core) runWork(item workItem) (bool, error) {
	var act int64
	if item.kind == workRefresh {
		var synced int64
		act, synced = c.store.threadActivity(item.key)
		if act <= synced {
			return false, nil
		}
	}
	if item.e2ee {
		dev := c.historyDevice()
		if dev == nil {
			return false, nil
		}
		ctx, cancel := context.WithTimeout(c.ctx, archiveFetchTimeout)
		defer cancel()
		switch item.kind {
		case workRefresh:
			c.pageTry(true, item.key, 0, refreshTry, true)
			return true, c.fetchArchiveLatest(ctx, item.key, dev, act)
		case workGap:
			return true, c.fetchArchiveGap(ctx, item.key, dev, item.gap)
		case workCrawl:
			h := c.store.history(item.key)
			c.pageTry(true, item.key, h.E2EEBefore, e2eeCrawlTry, true)
			return true, c.fetchArchive(ctx, item.key, dev, h)
		}
		return false, nil
	}
	if !c.lsReady.isOpen() {
		return false, nil
	}
	switch item.kind {
	case workRefresh:
		return c.refreshLS(item.key, act)
	case workGap:
		return true, c.fetchLSGap(c.ctx, item.key, item.gap)
	case workCrawl:
		return true, c.crawlLSPage(c.ctx, item.key)
	}
	return false, nil
}

// refreshLS asks for a chat's latest page. handleTable marks the chat synced
// once a page for it arrives, in the reply or later over the socket; a page
// that never comes leaves it behind for the next try.
func (c *Core) refreshLS(key, act int64) (bool, error) {
	cli := c.client()
	if cli == nil {
		return false, nil
	}
	c.pageTry(false, key, 0, refreshTry, true)
	if err := cli.WaitUntilCanSendMessages(c.ctx, 15*time.Second); err != nil {
		return false, err
	}
	c.refreshing.Store(key, act)
	tbl, err := cli.ExecuteTasks(c.ctx, &socket.CreateThreadTask{ThreadFBID: key, SyncGroup: 1})
	if err != nil {
		c.refreshing.Delete(key)
		return true, err
	}
	c.handleTable(tbl)
	return true, nil
}

func (c *Core) crawlLSPage(ctx context.Context, key int64) error {
	cli := c.client()
	if cli == nil {
		return nil
	}
	id, ts := c.store.oldestLSMessage(key)
	c.pageTry(false, key, ts, id, true)
	if err := cli.WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return err
	}
	lsKey := c.lsKey(key)
	var task socket.Task = &socket.CreateThreadTask{ThreadFBID: lsKey, SyncGroup: 1}
	if id != "" {
		task = &socket.FetchMessagesTask{
			ThreadKey:            lsKey,
			ReferenceTimestampMs: ts,
			ReferenceMessageId:   id,
			SyncGroup:            1,
			Cursor:               cli.GetCursor(1),
		}
	}
	tbl, err := cli.ExecuteTasks(ctx, task)
	if err != nil {
		return err
	}
	c.check(c.store.incHistoryPages(key))
	c.handleTable(tbl)
	return nil
}

func lessMsg(aTS int64, aID string, bTS int64, bID string) bool {
	return aTS < bTS || (aTS == bTS && aID < bID)
}

// reconcilePage updates gaps for a contiguous page covering [oldest .. newest]
// (sorted ascending) and must be called before inserting the page's messages.
// Known limit: holes left before gap tracking aren't repaired retroactively.
func (c *Core) reconcilePage(key int64, e2ee, hasMoreBefore bool, oldestTS int64, oldestID string, newestTS int64, newestID string, cursor int64) {
	upTS, upID := newestTS, newestID
	hiTS, hiID := oldestTS, oldestID
	if g, ok := c.store.adjacentGapAbove(key, e2ee, newestTS, newestID); ok {
		upTS, upID = g.BeforeTS, g.BeforeID
		hiTS, hiID = newestTS, newestID // gap fill also bridges if it crossed a stored message in [oldest, newest]
	}
	if !hasMoreBefore {
		c.check(c.store.clearGapsUpTo(key, e2ee, upTS, upID))
		return
	}
	c.check(c.store.clearGapsBetween(key, e2ee, oldestTS, oldestID, upTS, upID))
	// By id: a live E2EE message is stored at whole seconds, its archive copy
	// at milliseconds, and the stored ts is never rewritten. An anchor that
	// isn't stored yet is stored at oldestTS, so it can't sort below its gap.
	meetsHistory := c.store.hasMessage(oldestID) ||
		c.store.hasMessageIn(key, oldestTS, oldestID, hiTS, hiID) ||
		!c.store.hasMessagesBefore(key, oldestTS, oldestID)
	if !meetsHistory {
		c.check(c.store.setGap(key, gapMark{BeforeTS: oldestTS, BeforeID: oldestID, E2EE: e2ee, Cursor: cursor}))
		c.wakeWorker()
	}
}
