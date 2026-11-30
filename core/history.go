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
	return nil
}

// fetchOlder loads history before what's stored for a thread. E2EE threads
// page through the encrypted archive first, then through the Lightspeed thread
// they were migrated from. Lightspeed pages arrive later over the socket.
// It reports whether more may follow, and whether this page is async, i.e.
// still on its way over the socket when this returns.
func (c *Core) fetchOlder(ctx context.Context, key int64) (more, async bool, err error) {
	h := c.store.history(key)
	if table.ThreadType(c.store.threadType(key)).IsWhatsApp() {
		if dev := c.historyDevice(); dev != nil && !h.E2EEDone {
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
	canonical := c.store.canonical(key)
	id, ts := c.store.oldestLSMessage(canonical)
	var task socket.Task = &socket.FetchMessagesTask{ThreadKey: key, ReferenceTimestampMs: ts, ReferenceMessageId: id, SyncGroup: 1, Cursor: c.client().GetCursor(1)}
	if id == "" {
		task = &socket.CreateThreadTask{ThreadFBID: key, SyncGroup: 1}
	}
	if err := c.client().WaitUntilCanSendMessages(ctx, 15*time.Second); err != nil {
		return true, true, err
	}
	tbl, err := c.client().ExecuteTasks(ctx, task)
	c.handleTable(tbl)
	return true, true, err
}

func (c *Core) fetchArchive(ctx context.Context, key int64, dev *securehistory.Device, h historyState) error {
	before := h.E2EEBefore
	if before == 0 {
		before = time.Now().Add(time.Minute).UnixMilli()
	}
	chat := c.chatJID(key)
	hc := c.client().GetSecureHistoryClient()
	page, err := hc.FetchMessages(ctx, dev, chat.User, true, before, 50)
	if err != nil {
		return err
	}
	if page.Epochs != nil && len(page.Epochs.Edges) > 0 {
		if dev, err = dev.WithEpochs(page.Epochs); err != nil {
			return err
		} else if err = c.saveHistoryDevice(dev); err != nil {
			return err
		}
	}
	msgs, err := page.Decrypt(dev, chat.User, c.me.Load(), chat.Server == waTypes.GroupServer)
	if err != nil {
		// Decrypt fails the whole page for one bad message; skip past the page,
		// or every later scroll would retry it and older history never loads
		c.log.Warn().Err(err).Int64("thread", key).Msg("skipping undecryptable history page")
		msgs = nil
	}
	for _, dm := range msgs {
		c.applyArchived(key, dm)
	}
	c.flushThreads()
	h.E2EEDone = page.Range == nil || page.Range.HasMoreBefore == nil || !*page.Range.HasMoreBefore
	if !h.E2EEDone {
		if page.Range.Before >= before {
			h.E2EEDone = true // cursor didn't move; don't loop forever
		}
		h.E2EEBefore = page.Range.Before
	}
	return c.store.setHistory(key, h)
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
			c.applyWA(key, id, sender, p.TimestampMS, waConvertSub(sub, meta, paths))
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
