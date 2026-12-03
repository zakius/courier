package main

import (
	"cmp"
	"context"
	"errors"
	"fmt"
	"regexp"
	"slices"
	"strconv"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waArmadilloBackupMessage"
	"go.mau.fi/whatsmeow/proto/waMsgApplication"
	waTypes "go.mau.fi/whatsmeow/types"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/securehistory"
	"go.mau.fi/mautrix-meta/pkg/messagix/socket"
	"go.mau.fi/mautrix-meta/pkg/messagix/table"
)

// Encrypted history lives in Meta's "secure storage": an archive readable by
// an extra "history device" that we enroll after recovering keys with the
// user's 6-digit PIN. The enrolled device (keys + epochs) is kept in kv.
const historyDeviceKey = "history_device"

var pinPattern = regexp.MustCompile(`^[0-9]{6}$`)

func (c *Core) historyDevice() *securehistory.Device {
	c.historyMu.Lock()
	defer c.historyMu.Unlock()
	if c.historyDev == nil {
		var d securehistory.Device
		if c.store.getJSON(historyDeviceKey, &d) && d.ID != "" {
			c.historyDev = &d
		}
	}
	return c.historyDev
}

func (c *Core) saveHistoryDevice(d *securehistory.Device) error {
	c.historyMu.Lock()
	defer c.historyMu.Unlock()
	if err := c.store.setJSON(historyDeviceKey, d); err != nil {
		return err
	}
	c.historyDev = d
	return nil
}

// checkHistoryBackup looks up whether the account has a PIN backup to offer.
func (c *Core) checkHistoryBackup(ctx context.Context) {
	if c.historyDevice() != nil {
		return
	}
	backup, err := c.client().GetSecureHistoryClient().GetBackup(ctx)
	if errors.Is(err, securehistory.ErrNoPINBackup) {
		return
	} else if err != nil {
		c.log.Warn().Err(err).Msg("checking encrypted history backup")
		return
	}
	c.historyMu.Lock()
	c.historyBackup = backup
	c.historyMu.Unlock()
	c.emit(Event{Type: "history", Status: "pin-needed"})
}

func (c *Core) historyStatus() string {
	if c.historyDevice() != nil {
		return "enrolled"
	}
	c.historyMu.Lock()
	defer c.historyMu.Unlock()
	if c.historyBackup != nil {
		return "pin-needed"
	}
	return "unavailable"
}

// restorePIN recovers the history keys and enrolls a history device. A wrong
// PIN costs one of a small number of attempts, so callers must only pass
// what the user typed.
func (c *Core) restorePIN(ctx context.Context, pin string) error {
	if !pinPattern.MatchString(pin) {
		return fmt.Errorf("the PIN is 6 digits")
	}
	wa, err := c.waClient()
	if err != nil {
		return err
	}
	if wa.Store.IdentityKey == nil {
		return fmt.Errorf("E2EE isn't connected yet, try again in a moment")
	}
	c.historyMu.Lock()
	backup := c.historyBackup
	c.historyMu.Unlock()
	h := c.client().GetSecureHistoryClient()
	if backup == nil {
		var err error
		if backup, err = h.GetBackup(ctx); err != nil {
			return err
		}
	}
	recovery, err := h.RecoverPIN(ctx, backup, []byte(pin))
	if err != nil {
		var re *securehistory.RecoveryError
		if errors.As(err, &re) && re.AttemptsRemaining != nil {
			return fmt.Errorf("wrong PIN, %d attempts left", *re.AttemptsRemaining)
		}
		return err
	}
	virtual, err := h.GetVirtualDevice(ctx, backup, c.me.Load(), recovery.Code)
	if err != nil {
		return err
	}
	epochs, err := virtual.DeriveEpochs()
	if err != nil {
		return err
	}
	enrollment, err := virtual.PrepareDevice(backup.ID, h.RegistrationID, wa.Store.IdentityKey, epochs)
	if err != nil {
		return err
	}
	// known limit: if we crash between AddDevice and the save, the enrollment is
	// orphaned server-side and the PIN must be entered again
	device, err := h.AddDevice(ctx, enrollment)
	if err != nil {
		return err
	}
	if err := c.saveHistoryDevice(device); err != nil {
		return err
	}
	c.historyMu.Lock()
	c.historyBackup = nil
	c.historyMu.Unlock()
	// earlier "no more history" verdicts were made without the archive
	_, err = c.store.db.Exec(`UPDATE history SET e2ee_done=0, e2ee_before=0`)
	c.check(err)
	c.emit(Event{Type: "history", Status: "enrolled"})
	c.wakeWorker()
	return nil
}

// fetchOlder loads history before (before, beforeID) for a thread. When the
// view stops at an unfilled gap, it fetches the page before that gap; once no
// gap blocks it, E2EE threads page through the encrypted archive and then
// through the Lightspeed thread they were migrated from. Lightspeed pages
// arrive later over the socket.
func (c *Core) fetchOlder(ctx context.Context, key, before int64, beforeID string) (more, async bool, err error) {
	dev := c.historyDevice()
	if before > 0 {
		if g, ok := c.store.activeGapAtOrBefore(key, before, beforeID, c.canFetchGap); ok {
			if g.E2EE {
				return true, false, c.fetchArchiveGap(ctx, key, dev, g)
			}
			return true, true, c.fetchLSGap(ctx, key, g)
		}
	}
	h := c.store.history(key)
	if table.ThreadType(c.store.threadType(key)).IsWhatsApp() {
		if dev != nil && !h.E2EEDone {
			return true, false, c.fetchArchive(ctx, key, dev, h)
		}
		key = c.store.predecessor(key)
		if key == 0 {
			return false, false, nil
		}
	}
	if h.LSDone {
		return false, false, nil
	}
	cli := c.client()
	if cli == nil {
		return true, true, fmt.Errorf("not connected to Messenger")
	}
	canonical := c.store.canonical(key)
	id, ts := c.store.oldestLSMessage(canonical)
	var task socket.Task = &socket.FetchMessagesTask{ThreadKey: key, ReferenceTimestampMs: ts, ReferenceMessageId: id, SyncGroup: 1, Cursor: cli.GetCursor(1)}
	if id == "" {
		task = &socket.CreateThreadTask{ThreadFBID: key, SyncGroup: 1}
	}
	if err := cli.WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return true, true, err
	}
	tbl, err := cli.ExecuteTasks(ctx, task)
	c.handleTable(tbl)
	return true, true, err
}

func (c *Core) fetchLSGap(ctx context.Context, key int64, g gapMark) error {
	cli := c.client()
	if cli == nil {
		return fmt.Errorf("not connected to Messenger")
	}
	c.pageTry(false, key, g.BeforeTS, g.BeforeID, true)
	if err := cli.WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return err
	}
	tbl, err := cli.ExecuteTasks(ctx, &socket.FetchMessagesTask{
		ThreadKey:            c.lsKey(key),
		ReferenceTimestampMs: g.BeforeTS,
		ReferenceMessageId:   g.BeforeID,
		SyncGroup:            1,
		Cursor:               cli.GetCursor(1),
	})
	if err != nil {
		return err
	}
	c.check(c.store.incHistoryPages(key))
	c.handleTable(tbl)
	return nil
}

func (c *Core) fetchArchivePage(ctx context.Context, key int64, dev *securehistory.Device, before int64) (msgs []*securehistory.DecryptedMessage, hasMoreBefore bool, nextBefore int64, err error) {
	cli := c.client()
	if cli == nil {
		return nil, false, 0, fmt.Errorf("not connected to Messenger")
	}
	chat := c.chatJID(key)
	hc := cli.GetSecureHistoryClient()
	page, err := hc.FetchMessages(ctx, dev, chat.User, true, before, 50)
	if err != nil {
		return nil, false, 0, err
	}
	if page.Epochs != nil && len(page.Epochs.Edges) > 0 {
		if dev, err = dev.WithEpochs(page.Epochs); err != nil {
			return nil, false, 0, err
		} else if err = c.saveHistoryDevice(dev); err != nil {
			return nil, false, 0, err
		}
	}
	msgs, derr := page.Decrypt(dev, chat.User, c.me.Load(), chat.Server == waTypes.GroupServer)
	if derr != nil {
		// Decrypt fails the whole page for one bad message; skip past the page,
		// or every later scroll would retry it and older history never loads
		c.log.Warn().Err(derr).Int64("thread", key).Msg("skipping undecryptable history page")
		msgs = nil
	}
	hasMoreBefore = page.Range != nil && page.Range.HasMoreBefore != nil && *page.Range.HasMoreBefore
	if page.Range != nil {
		nextBefore = page.Range.Before
	}
	if hasMoreBefore && (nextBefore >= before || nextBefore <= 0) {
		hasMoreBefore = false // cursor didn't move; don't loop forever
	}
	return msgs, hasMoreBefore, nextBefore, nil
}

// applyArchivePage stores an archive page and returns its newest message's
// timestamp, 0 if it had none. Only crawl pages move the crawl cursor: a
// catch-up or gap page starts elsewhere, and its range says nothing about
// where the crawl stands.
func (c *Core) applyArchivePage(key int64, msgs []*securehistory.DecryptedMessage, hasMoreBefore bool, nextBefore int64, crawl bool) int64 {
	var oldestTS, newestTS int64
	var oldestID, newestID string
	var haveMsgs bool
	for _, dm := range msgs {
		if dm == nil || dm.Message == nil {
			continue
		}
		if id, _, sub, meta := decodeArchived(dm.Message.Message); sub != nil && id != "" {
			w := waConvertSub(sub, meta, nil)
			if w.Skip || w.Unsend != "" || w.ReactTo != "" || w.EditOf != "" {
				continue
			}
			ts := dm.Message.TimestampMS
			if !haveMsgs || lessMsg(ts, id, oldestTS, oldestID) {
				oldestTS, oldestID = ts, id
			}
			if !haveMsgs || lessMsg(newestTS, newestID, ts, id) {
				newestTS, newestID = ts, id
			}
			haveMsgs = true
		}
	}
	c.tableMu.Lock()
	if haveMsgs {
		c.reconcilePage(key, true, hasMoreBefore, oldestTS, oldestID, newestTS, newestID, nextBefore)
	}
	for _, dm := range msgs {
		c.applyArchived(key, dm)
	}
	c.tableMu.Unlock()
	c.flushThreads()
	if crawl {
		h := c.store.history(key)
		h.Pages++
		if hasMoreBefore {
			h.E2EEBefore = nextBefore
		} else {
			h.E2EEDone = true
		}
		c.check(c.store.setHistory(key, h))
	}
	return newestTS
}

func (c *Core) fetchArchive(ctx context.Context, key int64, dev *securehistory.Device, h historyState) error {
	before := h.E2EEBefore
	if before == 0 {
		if ts := c.store.oldestE2EETime(key); ts > 0 {
			before = ts + e2eeActivitySlop
		} else {
			before = time.Now().Add(time.Minute).UnixMilli()
		}
	}
	msgs, hasMoreBefore, nextBefore, err := c.fetchArchivePage(ctx, key, dev, before)
	if err != nil {
		return err
	}
	c.applyArchivePage(key, msgs, hasMoreBefore, nextBefore, true)
	return nil
}

func (c *Core) fetchArchiveLatest(ctx context.Context, key int64, dev *securehistory.Device, targetActivity int64) error {
	msgs, hasMoreBefore, nextBefore, err := c.fetchArchivePage(ctx, key, dev, time.Now().Add(time.Minute).UnixMilli())
	if err != nil {
		return err
	}
	newest := c.applyArchivePage(key, msgs, hasMoreBefore, nextBefore, false)
	return c.markArchiveCaughtUp(key, newest, targetActivity)
}

// markArchiveCaughtUp marks a chat synced only as far as the archive's latest
// page reached. A message missing from both the offline queue and that page
// leaves the chat behind, and its refresh tries cap the retries until the
// next reconnect.
func (c *Core) markArchiveCaughtUp(key, newestTS, targetActivity int64) error {
	if newestTS == 0 {
		return nil
	}
	upTo := min(newestTS+e2eeActivitySlop, targetActivity)
	if upTo == targetActivity {
		c.clearRefreshTries(true, key)
	}
	return c.store.markSyncedActivity(key, upTo)
}

func (c *Core) fetchArchiveGap(ctx context.Context, key int64, dev *securehistory.Device, g gapMark) error {
	c.pageTry(true, key, g.BeforeTS, g.BeforeID, true)
	before := g.Cursor
	if before == 0 {
		before = g.BeforeTS
	}
	msgs, hasMoreBefore, nextBefore, err := c.fetchArchivePage(ctx, key, dev, before)
	if err != nil {
		return err
	}
	return c.applyArchiveGap(key, g, msgs, hasMoreBefore, nextBefore)
}

func (c *Core) applyArchiveGap(key int64, g gapMark, msgs []*securehistory.DecryptedMessage, hasMoreBefore bool, nextBefore int64) error {
	// The gap a crawl page leaves at its bottom (hybrid chats: the Lightspeed
	// history below) starts where the crawl stands; filling it is the crawl's
	// next page, so it advances the crawl instead of being fetched twice.
	crawl := g.Cursor != 0 && g.Cursor == c.store.history(key).E2EEBefore
	if c.applyArchivePage(key, msgs, hasMoreBefore, nextBefore, crawl) == 0 {
		if !hasMoreBefore || !c.store.hasMessagesBefore(key, nextBefore, "") {
			c.check(c.store.clearGapsUpTo(key, true, g.BeforeTS, g.BeforeID))
		} else {
			g.Cursor = nextBefore
			c.check(c.store.setGap(key, g))
		}
	}
	if crawl {
		return nil // applyArchivePage counted the page
	}
	return c.store.incHistoryPages(key)
}

func (c *Core) applyArchived(key int64, dm *securehistory.DecryptedMessage) {
	if dm == nil || dm.Message == nil {
		return
	}
	paths := map[string]string{}
	for _, a := range dm.Attachments {
		if a.ObjectID != "" && a.URL != "" {
			paths[a.ObjectID] = a.URL
		}
	}
	apply := func(p *securehistory.DecryptedProtobuf) {
		dumpProtos("archive", p.Message)
		if id, sender, sub, meta := decodeArchived(p.Message); sub != nil {
			c.applyWA(key, id, sender, p.TimestampMS, waConvertSub(sub, meta, paths), false)
		}
	}
	apply(dm.Message)
	// reactions and edits to this message; a map, so order them by time or an
	// older edit can land last
	var sups []*securehistory.DecryptedProtobuf
	for _, s := range dm.Supplementals {
		if s != nil {
			sups = append(sups, s)
		}
	}
	slices.SortFunc(sups, func(a, b *securehistory.DecryptedProtobuf) int { return cmp.Compare(a.TimestampMS, b.TimestampMS) })
	for _, s := range sups {
		apply(s)
	}
}

func decodeArchived(m *waArmadilloBackupMessage.BackupMessage) (id string, sender int64, sub any, meta *waMsgApplication.MessageApplication_Metadata) {
	payload, ok := m.GetPayload().(*waArmadilloBackupMessage.BackupMessage_EncryptedTransportMessage)
	if !ok {
		return // admin messages and transport events
	}
	var app waMsgApplication.MessageApplication
	if proto.Unmarshal(payload.EncryptedTransportMessage, &app) != nil {
		return
	}
	decoded, err := whatsmeow.DecodeFBApplication(&app)
	if err != nil {
		return
	}
	sender, _ = strconv.ParseInt(m.GetMetadata().GetSenderID(), 10, 64)
	return m.GetMetadata().GetMessageID(), sender, decoded.Message, app.GetMetadata()
}
