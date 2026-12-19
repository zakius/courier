package main

import (
	"bytes"
	"compress/zlib"
	"context"
	"database/sql"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"hash/crc32"
	"image"
	"image/color"
	"image/gif"
	"image/png"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/table"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
)

func testPNG(t *testing.T, img image.Image) []byte {
	var b bytes.Buffer
	if err := png.Encode(&b, img); err != nil {
		t.Fatal(err)
	}
	return b.Bytes()
}

func TestNewUpload(t *testing.T) {
	pic := testPNG(t, image.NewNRGBA(image.Rect(0, 0, 30, 20)))
	var g bytes.Buffer
	gif.Encode(&g, image.NewPaletted(image.Rect(0, 0, 8, 6), color.Palette{color.Black, color.White}), nil)
	cases := []struct {
		name string
		data []byte
		want upload
	}{
		// the content wins over a wrong extension for pictures
		{"photo.jpg", pic, upload{Name: "photo.jpg", Mime: "image/png", Kind: "image", W: 30, H: 20}},
		{"anim.gif", g.Bytes(), upload{Name: "anim.gif", Mime: "image/gif", Kind: "image", W: 8, H: 6}},
		// lossless WebP, 2x3 (header only; enough for its size)
		{"p.webp", []byte("RIFF\x1a\x00\x00\x00WEBPVP8L\x0d\x00\x00\x00\x2f\x01\x80\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00"), upload{Name: "p.webp", Mime: "image/webp", Kind: "image", W: 2, H: 3}},
		{"doc.pdf", []byte("%PDF-1.4 hello"), upload{Name: "doc.pdf", Mime: "application/pdf", Kind: "file"}},
		// a zip by content, a Word file by name
		{"a.docx", []byte("PK\x03\x04rest"), upload{Name: "a.docx", Mime: "application/vnd.openxmlformats-officedocument.wordprocessingml.document", Kind: "file"}},
		{"notes.txt", []byte("hi there"), upload{Name: "notes.txt", Mime: "text/plain", Kind: "file"}},
		{"clip.mp4", []byte("\x00\x00\x00\x18ftypmp42\x00\x00\x00\x00mp42isom"), upload{Name: "clip.mp4", Mime: "video/mp4", Kind: "video"}},
		// an SVG is a file: it isn't a picture Messenger shows
		{"x.svg", []byte(`<svg xmlns="http://www.w3.org/2000/svg"/>`), upload{Name: "x.svg", Mime: "image/svg+xml", Kind: "file"}},
		// only the name, and nothing that breaks a header
		{"../../etc/a\"b\r\n.bin", []byte{1, 2, 3}, upload{Name: "a_b__.bin", Mime: "application/octet-stream", Kind: "file"}},
		{"", []byte{1}, upload{Name: "file", Mime: "application/octet-stream", Kind: "file"}},
	}
	for _, c := range cases {
		got, err := newUpload(c.name, c.data)
		if err != nil {
			t.Fatalf("%s: %v", c.name, err)
		}
		got.Data = nil
		if !reflect.DeepEqual(got, c.want) {
			t.Errorf("%s: got %+v, want %+v", c.name, got, c.want)
		}
	}
	if _, err := newUpload("big.bin", make([]byte, maxUpload+1)); err == nil {
		t.Error("over the limit accepted")
	}
	if _, err := newUpload("big.bin", make([]byte, maxUpload)); err != nil {
		t.Errorf("at the limit refused: %v", err)
	}
	if _, err := newUpload("empty", nil); err == nil {
		t.Error("empty file accepted")
	}
}

func TestSendRequest(t *testing.T) {
	var req request
	if err := json.Unmarshal([]byte(`{"op":"send","send":{"thread":"12","text":"hi","otid":"34","replyTo":"mid.1","mentions":[{"id":"5","o":0,"l":2}],"files":["/a/b.png"]}}`), &req); err != nil {
		t.Fatal(err)
	}
	if s := req.Send; s.Thread != 12 || s.Text != "hi" || s.Otid != 34 || s.ReplyTo != "mid.1" || len(s.Mentions) != 1 || len(s.Files) != 1 || s.check() != nil {
		t.Fatalf("%+v", s)
	}
	if (sendRequest{Thread: 12}).check() == nil {
		t.Error("empty send accepted")
	}
	if (sendRequest{Text: "x"}).check() == nil {
		t.Error("send without a thread accepted")
	}
	if (sendRequest{Thread: 1, Files: make([]string, maxAttachments+1)}).check() == nil {
		t.Error("too many attachments accepted")
	}
	if (sendRequest{Thread: 1, Files: make([]string, maxAttachments)}).check() != nil {
		t.Error("the most attachments refused")
	}
}

func TestReadUploads(t *testing.T) {
	dir := t.TempDir()
	pic := testPNG(t, image.NewNRGBA(image.Rect(0, 0, 3, 2)))
	write := func(name string, data []byte) string {
		path := filepath.Join(dir, name)
		if err := os.WriteFile(path, data, 0o600); err != nil {
			t.Fatal(err)
		}
		return path
	}
	ups, err := readUploads([]string{write("zdjęcie 1.png", pic), write("notes.txt", []byte("hi"))})
	if err != nil || len(ups) != 2 {
		t.Fatalf("%v %v", ups, err)
	}
	if u := ups[0]; u.Name != "zdjęcie 1.png" || u.Kind != "image" || u.W != 3 || !bytes.Equal(u.Data, pic) {
		t.Fatalf("picture %+v", u)
	}
	if u := ups[1]; u.Name != "notes.txt" || u.Mime != "text/plain" {
		t.Fatalf("text %+v", u)
	}
	big := write("big.bin", nil)
	if err := os.Truncate(big, maxUpload+1); err != nil {
		t.Fatal(err)
	}
	if _, err := readUploads([]string{big}); err == nil || !strings.Contains(err.Error(), "over") {
		t.Errorf("oversized file: %v", err)
	}
	if _, err := readUploads([]string{write("empty", nil)}); err == nil {
		t.Error("empty file accepted")
	}
	if _, err := readUploads([]string{dir}); err == nil {
		t.Error("a folder accepted")
	}
	if _, err := readUploads([]string{filepath.Join(dir, "missing")}); err == nil {
		t.Error("a missing file accepted")
	}
}

func TestLSSendTasks(t *testing.T) {
	reply := &Message{ID: "mid.r", Sender: 9}
	otid := int64(1794303395000<<22 | 3<<12 | 42)

	ts := lsSendTasks(5, "hi @A", reply, otid, []Mention{{ID: 3, Offset: 3, Length: 2}}, false, nil)
	if len(ts) != 1 || ts[0].Otid != otid || ts[0].SendType != table.TEXT || ts[0].Text != "hi @A" || ts[0].MentionData == nil || ts[0].ReplyMetaData.ReplyMessageId != "mid.r" {
		t.Fatalf("text only: %+v", ts)
	}

	ts = lsSendTasks(5, "", nil, otid, nil, true, []int64{11, 12})
	if len(ts) != 1 || ts[0].Otid != otid || ts[0].SendType != table.MEDIA || !reflect.DeepEqual(ts[0].AttachmentFBIds, []int64{11, 12}) || ts[0].Text != "" {
		t.Fatalf("files only: %+v", ts)
	}

	// pictures first, then the text; the reply on the first, otid on the last
	ts = lsSendTasks(5, "look", reply, otid, nil, true, []int64{11})
	if len(ts) != 2 {
		t.Fatalf("both: %d tasks", len(ts))
	}
	if m := ts[0]; m.SendType != table.MEDIA || m.Otid != partID(otid, 0) || m.ReplyMetaData == nil || m.ThreadId != 5 || m.Text != "" {
		t.Fatalf("media task %+v", m)
	}
	if m := ts[1]; m.SendType != table.TEXT || m.Otid != otid || m.ReplyMetaData != nil || m.Text != "look" {
		t.Fatalf("text task %+v", m)
	}
	// a retry builds the same ids, so what was delivered can be skipped
	if again := lsSendTasks(5, "look", reply, otid, nil, true, nil); again[0].Otid != ts[0].Otid || again[1].Otid != otid {
		t.Fatal("ids changed on retry")
	}
	// the wire form the library sends
	b, _ := json.Marshal(ts[0])
	if !strings.Contains(string(b), `"attachment_fbids":[11]`) || !strings.Contains(string(b), `"send_type":3`) {
		t.Fatalf("wire %s", b)
	}
}

func TestPartID(t *testing.T) {
	otid := int64(1794303395000<<22 | 1023<<12 | 42)
	seen := map[int64]bool{otid: true}
	for i := 0; i < maxAttachments; i++ {
		id := partID(otid, i)
		// same millisecond and counter: only the low bits differ, and never 42
		if seen[id] || id>>12 != otid>>12 || id&0xfff == 42 {
			t.Fatalf("part %d: %d", i, id)
		}
		seen[id] = true
	}
}

func TestLSSendError(t *testing.T) {
	ok := &table.LSTable{LSReplaceOptimsiticMessage: []*table.LSReplaceOptimsiticMessage{{OfflineThreadingId: "7", MessageId: "mid.1"}}}
	if err := lsSendError(ok, 7); err != nil {
		t.Fatal(err)
	}
	if err := lsSendError(ok, 8); err == nil {
		t.Fatal("another send's confirmation accepted")
	}
	failed := &table.LSTable{LSMarkOptimisticMessageFailed: []*table.LSMarkOptimisticMessageFailed{{OTID: "7", Message: "too big"}}}
	if err := lsSendError(failed, 7); err == nil || !strings.Contains(err.Error(), "too big") {
		t.Fatalf("failure: %v", err)
	}
	task := &table.LSTable{LSHandleFailedTask: []*table.LSHandleFailedTask{{OTID: "7", Message: "nope"}}}
	if err := lsSendError(task, 7); err == nil || !strings.Contains(err.Error(), "nope") {
		t.Fatalf("failed task: %v", err)
	}
	if lsSendError(&table.LSTable{}, 7) == nil || lsSendError(nil, 7) == nil {
		t.Fatal("no answer taken as sent")
	}
}

func TestHasOtid(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := s.addMessage(Message{ID: "mid.1", Otid: "77", ThreadKey: 5, Sender: 1, TS: 1, Text: "x"}); err != nil {
		t.Fatal(err)
	}
	if !s.hasOtid(5, 77) || s.hasOtid(5, 78) || s.hasOtid(6, 77) {
		t.Fatal("hasOtid")
	}
}

// What we send over E2EE must read back as the same attachment, through the
// same decoding received messages take.
func TestWAMediaContentRoundTrip(t *testing.T) {
	up := whatsmeow.UploadResponse{DirectPath: "/v/t62/abc", ObjectID: "obj1", MediaKey: []byte("k"), FileSHA256: []byte("s"), FileEncSHA256: []byte("e")}
	cases := []struct {
		u    upload
		want Media
	}{
		{upload{Name: "a.png", Mime: "image/png", Kind: "image", W: 800, H: 600}, Media{Kind: "image", Mime: "image/png", W: 800, H: 600, WAType: string(whatsmeow.MediaImage)}},
		{upload{Name: "a.gif", Mime: "image/gif", Kind: "image", W: 8, H: 6}, Media{Kind: "video", Mime: "image/gif", W: 8, H: 6, WAType: string(whatsmeow.MediaVideo)}},
		{upload{Name: "v.mp4", Mime: "video/mp4", Kind: "video"}, Media{Kind: "video", Mime: "video/mp4", WAType: string(whatsmeow.MediaVideo)}},
		{upload{Name: "r.pdf", Mime: "application/pdf", Kind: "file"}, Media{Kind: "file", Mime: "application/pdf", Name: "r.pdf", WAType: string(whatsmeow.MediaDocument)}},
		{upload{Name: "s.ogg", Mime: "audio/ogg", Kind: "audio"}, Media{Kind: "file", Mime: "audio/ogg", Name: "s.ogg", WAType: string(whatsmeow.MediaDocument)}},
		// only MP4 plays as video in Messenger's apps
		{upload{Name: "v.webm", Mime: "video/webm", Kind: "video"}, Media{Kind: "file", Mime: "video/webm", Name: "v.webm", WAType: string(whatsmeow.MediaDocument)}},
	}
	for _, c := range cases {
		content, tr, err := waMediaContent(c.u, []byte("12345"), up)
		if err != nil {
			t.Fatal(err)
		}
		// the apps need a thumbnail size to show pictures and videos
		if tr.GetAncillary().GetFileLength() != 5 || (c.want.Kind != "file") != (tr.GetAncillary().GetThumbnail().GetThumbnailWidth() > 0) {
			t.Errorf("%s: transport %v", c.u.Name, tr)
		}
		got := waConvert(waWrap(content), nil, nil)
		if len(got.Media) != 1 || got.Text != "" {
			t.Fatalf("%s: decoded %+v", c.u.Name, got)
		}
		m := got.Media[0]
		var back waMediaTransport.WAMediaTransport
		if proto.Unmarshal(m.WA, &back) != nil || back.GetIntegral().GetDirectPath() != "/v/t62/abc" {
			t.Errorf("%s: transport didn't survive", c.u.Name)
		}
		m.WA = nil
		if !reflect.DeepEqual(m, c.want) {
			t.Errorf("%s: got %+v, want %+v", c.u.Name, m, c.want)
		}
	}
	// an image of unknown size still gets a thumbnail size, which the apps need
	_, tr, _ := waMediaContent(upload{Name: "a.webp", Mime: "image/webp", Kind: "image"}, []byte{1}, up)
	if th := tr.GetAncillary().GetThumbnail(); th.GetThumbnailWidth() != 400 || th.GetThumbnailHeight() != 400 {
		t.Errorf("thumbnail %v", th)
	}
	_, tr, _ = waMediaContent(upload{Name: "a.png", Mime: "image/png", Kind: "image", W: 1000, H: 500}, []byte{1}, up)
	if th := tr.GetAncillary().GetThumbnail(); th.GetThumbnailWidth() != 400 || th.GetThumbnailHeight() != 200 {
		t.Errorf("thumbnail %v", th)
	}
	// a panorama's thumbnail keeps a height
	_, tr, _ = waMediaContent(upload{Name: "a.png", Mime: "image/png", Kind: "image", W: 10000, H: 5}, []byte{1}, up)
	if th := tr.GetAncillary().GetThumbnail(); th.GetThumbnailWidth() != 400 || th.GetThumbnailHeight() != 1 {
		t.Errorf("thumbnail %v", th)
	}
}

func TestPNGNRGBA(t *testing.T) {
	nrgba := testPNG(t, image.NewNRGBA(image.Rect(0, 0, 4, 4)))
	if out := pngNRGBA(nrgba); !bytes.Equal(out, nrgba) {
		t.Error("an NRGBA PNG was re-encoded")
	}
	gray := testPNG(t, image.NewGray(image.Rect(0, 0, 4, 3)))
	cfg, err := png.DecodeConfig(bytes.NewReader(pngNRGBA(gray)))
	// opaque, so Go writes it as RGB
	if err != nil || cfg.ColorModel != color.RGBAModel || cfg.Width != 4 || cfg.Height != 3 {
		t.Errorf("grey PNG: %v %v", cfg, err)
	}
	// over 50 megapixels: sent as it is, never decoded (a smaller grey one
	// would come back as RGB)
	if huge := grayPNG(7072, 7072); !bytes.Equal(pngNRGBA(huge), huge) {
		t.Error("a huge PNG was decoded")
	}
	if small := grayPNG(300, 200); bytes.Equal(pngNRGBA(small), small) {
		t.Error("a small grey PNG wasn't re-encoded")
	}
	if out := pngNRGBA([]byte("not a png")); string(out) != "not a png" {
		t.Error("garbage changed")
	}
}

// grayPNG is an all-black 8-bit grey PNG, built without holding its pixels.
func grayPNG(w, h int) []byte {
	var out bytes.Buffer
	chunk := func(typ string, data []byte) {
		binary.Write(&out, binary.BigEndian, uint32(len(data)))
		out.WriteString(typ)
		out.Write(data)
		binary.Write(&out, binary.BigEndian, crc32.ChecksumIEEE(append([]byte(typ), data...)))
	}
	out.WriteString("\x89PNG\r\n\x1a\n")
	hdr := binary.BigEndian.AppendUint32(binary.BigEndian.AppendUint32(nil, uint32(w)), uint32(h))
	chunk("IHDR", append(hdr, 8, 0, 0, 0, 0))
	var z bytes.Buffer
	zw := zlib.NewWriter(&z)
	row := make([]byte, w+1) // filter byte, then the pixels
	for range h {
		zw.Write(row)
	}
	zw.Close()
	chunk("IDAT", z.Bytes())
	chunk("IEND", nil)
	return out.Bytes()
}

func TestCacheMedia(t *testing.T) {
	c := &Core{mediaDir: t.TempDir()}
	if err := c.cacheMedia("123", 0, []byte("pic")); err != nil {
		t.Fatal(err)
	}
	if b, err := os.ReadFile(c.mediaPath("123", 0)); err != nil || string(b) != "pic" {
		t.Fatalf("%q %v", b, err)
	}
	if ents, _ := os.ReadDir(c.mediaDir); len(ents) != 1 {
		t.Fatalf("leftover temp files: %v", ents)
	}
}

// A send to a chat we don't know is refused before anything is read or
// uploaded (this Core has no Meta client: getting further would crash).
func TestSendRefusesUnknownThread(t *testing.T) {
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	s, err := openStore(db, 1)
	if err != nil {
		t.Fatal(err)
	}
	c := &Core{store: s, ctx: context.Background()}
	c.online.set(true)
	for _, thread := range []string{"0", "99"} {
		_, err := c.call([]byte(`{"op":"send","send":{"thread":"` + thread + `","text":"x","files":["/nonexistent"]}}`))
		if err == nil || !strings.Contains(err.Error(), "thread") {
			t.Errorf("thread %s: %v", thread, err)
		}
	}
}

// Offline, nothing that would reach Meta gets through, and reads still work.
func TestOfflineRefusesWrites(t *testing.T) {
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
	if _, err := s.addMessage(Message{ID: "m", ThreadKey: 5, Sender: 2, TS: 1, Media: []Media{{Kind: "image", URL: "https://example.com/a.jpg"}}}); err != nil {
		t.Fatal(err)
	}
	c := &Core{store: s, offline: true, mediaDir: t.TempDir(), ctx: context.Background(), emit: func(Event) {}}
	c.me.Store(1)
	for _, req := range []string{
		`{"op":"send","send":{"thread":"5","text":"x"}}`,
		`{"op":"read","thread":"5"}`,
		`{"op":"react","msg":"m","emoji":"👍"}`,
		`{"op":"pin","pin":"123456"}`,
		`{"op":"older","thread":"5"}`,
		`{"op":"login","cookies":{"c_user":"1","xs":"x","datr":"d"}}`,
		`{"op":"media","msg":"m","i":0}`,
		`{"op":"picture","url":"https://scontent-a.xx.fbcdn.net/v/p.jpg"}`,
	} {
		if _, err := c.call([]byte(req)); err == nil {
			t.Errorf("%s went through", req)
		}
	}
	if ts, err := c.call([]byte(`{"op":"threads"}`)); err != nil || len(ts.([]Thread)) != 1 {
		t.Errorf("threads: %v %v", ts, err)
	}
	if r, err := c.call([]byte(`{"op":"connect"}`)); err != nil || r.(connectResult).Me != "1" {
		t.Errorf("connect: %+v %v", r, err)
	}
	// a cached attachment still shows
	if err := c.cacheMedia("m", 0, []byte("pic")); err != nil {
		t.Fatal(err)
	}
	if r, err := c.call([]byte(`{"op":"media","msg":"m","i":0}`)); err != nil || r.(map[string]string)["path"] != c.mediaPath("m", 0) {
		t.Errorf("cached media: %v %v", r, err)
	}
}

func TestMercuryReload(t *testing.T) {
	stale := fmt.Errorf("mercury: %w", &types.ErrorResponse{ErrorCode: 1357004})
	for _, tc := range []struct {
		first, reload, second  error
		wantCalls, wantReloads int
		wantErr                error
	}{
		{nil, nil, nil, 1, 0, nil},
		{stale, nil, nil, 2, 1, nil},
		{stale, nil, stale, 2, 1, stale},
		{stale, context.Canceled, nil, 1, 1, context.Canceled},
		{types.ErrPleaseLogIn, nil, nil, 1, 0, types.ErrPleaseLogIn},
	} {
		calls, reloads := 0, 0
		id, err := mercuryUpload(func() (*types.MercuryUploadResponse, error) {
			calls++
			resp := &types.MercuryUploadResponse{}
			resp.Payload.RealMetadata = &types.FileMetadata{ImageID: 42}
			if calls == 1 {
				return resp, tc.first
			}
			return resp, tc.second
		}, func() error { reloads++; return tc.reload })
		if calls != tc.wantCalls || reloads != tc.wantReloads || !errors.Is(err, tc.wantErr) || (err == nil && id != 42) {
			t.Fatalf("%+v: calls=%d reloads=%d id=%d err=%v", tc, calls, reloads, id, err)
		}
	}
}
