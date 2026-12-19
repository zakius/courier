package main

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"image"
	"image/color"
	"image/draw"
	_ "image/gif"
	_ "image/jpeg"
	"image/png"
	"io"
	"mime"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"time"

	"go.mau.fi/mautrix-meta/pkg/messagix"
	"go.mau.fi/mautrix-meta/pkg/messagix/cookies"
	"go.mau.fi/mautrix-meta/pkg/messagix/types"
	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waCommon"
	"go.mau.fi/whatsmeow/proto/waConsumerApplication"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	_ "golang.org/x/image/webp"
	"google.golang.org/protobuf/proto"
)

const (
	maxUpload      = 25 << 20 // Messenger's own limit for one attachment
	maxAttachments = 10
)

// upload is a file attached to a message being sent.
type upload struct {
	Name string
	Mime string
	Kind string // image | video | audio | file, as in Media.Kind
	Data []byte
	W, H int // images only; 0 when unknown
}

// newUpload checks an attached file and works out what it is. The content
// decides for pictures, video and audio; other files go by their extension.
func newUpload(name string, data []byte) (upload, error) {
	name = strings.Map(func(r rune) rune {
		// the name goes into a multipart header on the way to Meta (Mercury upload)
		if r == '"' || r == '\\' || r < ' ' {
			return '_'
		}
		return r
	}, filepath.Base(name))
	if name == "." || name == "/" || name == "" {
		name = "file"
	}
	if len(data) == 0 {
		return upload{}, fmt.Errorf("%s is empty", name)
	}
	if len(data) > maxUpload {
		return upload{}, fmt.Errorf("%s is over %d MB", name, maxUpload>>20)
	}
	u := upload{Name: name, Data: data, Mime: http.DetectContentType(data), Kind: "file"}
	if top, _, _ := strings.Cut(u.Mime, "/"); top != "image" && top != "video" && top != "audio" {
		if byExt := mime.TypeByExtension(filepath.Ext(name)); byExt != "" {
			u.Mime = byExt
		}
	}
	u.Mime, _, _ = strings.Cut(u.Mime, ";") // "text/plain; charset=utf-8"
	switch {
	case u.Mime == "image/jpeg" || u.Mime == "image/png" || u.Mime == "image/gif" || u.Mime == "image/webp":
		u.Kind = "image"
		if cfg, _, err := image.DecodeConfig(bytes.NewReader(data)); err == nil {
			u.W, u.H = cfg.Width, cfg.Height
		}
	case strings.HasPrefix(u.Mime, "video/"):
		u.Kind = "video"
	case strings.HasPrefix(u.Mime, "audio/"):
		u.Kind = "audio"
	}
	return u, nil
}

// sendRequest is what the "send" call takes. Files are paths of local files
// to attach, which the core reads itself.
type sendRequest struct {
	Thread   int64     `json:"thread,string"`
	Text     string    `json:"text"`
	ReplyTo  string    `json:"replyTo"`
	Otid     int64     `json:"otid,string"`
	Mentions []Mention `json:"mentions"`
	Effects  []Effect  `json:"effects"`
	Files    []string  `json:"files"`
}

func (r sendRequest) check() error {
	switch {
	case r.Thread == 0:
		return fmt.Errorf("no thread")
	case r.Text == "" && len(r.Files) == 0:
		return fmt.Errorf("nothing to send")
	case len(r.Files) > maxAttachments:
		return fmt.Errorf("at most %d attachments", maxAttachments)
	}
	return nil
}

// readUploads reads the files to attach, refusing any over the size limit
// before reading it.
func readUploads(paths []string) ([]upload, error) {
	var out []upload
	for _, path := range paths {
		// a FIFO or device would block the read, or never end
		if st, err := os.Stat(path); err != nil {
			return nil, err
		} else if !st.Mode().IsRegular() {
			return nil, fmt.Errorf("%s isn't a file", filepath.Base(path))
		}
		f, err := os.Open(path)
		if err != nil {
			return nil, err
		}
		u, err := readUpload(f)
		f.Close()
		if err != nil {
			return nil, err
		}
		out = append(out, u)
	}
	return out, nil
}

func readUpload(f *os.File) (upload, error) {
	name := filepath.Base(f.Name())
	st, err := f.Stat()
	if err != nil {
		return upload{}, err
	}
	if !st.Mode().IsRegular() {
		return upload{}, fmt.Errorf("%s isn't a file", name)
	}
	if st.Size() > maxUpload {
		return upload{}, fmt.Errorf("%s is over %d MB", name, maxUpload>>20)
	}
	// Leave room for ReadFrom to check EOF without growing the buffer.
	buf := bytes.NewBuffer(make([]byte, 0, st.Size()+bytes.MinRead))
	if _, err := buf.ReadFrom(io.LimitReader(f, maxUpload+1)); err != nil {
		return upload{}, err
	}
	return newUpload(name, buf.Bytes())
}

// waMediaType is the E2EE upload type, which picks the encryption keys.
// GIFs go as video, as Messenger itself sends them. Only MP4 plays as video
// in Messenger's apps; other videos, and audio (a voice clip would need its
// length), go as plain files.
func waMediaType(u upload) whatsmeow.MediaType {
	switch {
	case u.Mime == "image/gif" || u.Mime == "video/mp4":
		return whatsmeow.MediaVideo
	case u.Kind == "image":
		return whatsmeow.MediaImage
	}
	return whatsmeow.MediaDocument
}

// waMediaContent builds the E2EE message for an uploaded attachment, the way
// mautrix-meta's bridge does. data is what was uploaded.
func waMediaContent(u upload, data []byte, up whatsmeow.UploadResponse) (*waConsumerApplication.ConsumerApplication_Content, *waMediaTransport.WAMediaTransport, error) {
	tw, th := 0, 0
	if waMediaType(u) != whatsmeow.MediaDocument {
		tw, th = 400, 400 // size unknown (a video)
		if u.W > 0 && u.H > 0 {
			tw, th = clampTo400(u.W, u.H)
			tw, th = max(1, tw), max(1, th) // a very wide or tall picture
		}
	}
	w, h := u.W, u.H
	tr := &waMediaTransport.WAMediaTransport{
		Integral: &waMediaTransport.WAMediaTransport_Integral{
			FileSHA256:        up.FileSHA256,
			MediaKey:          up.MediaKey,
			FileEncSHA256:     up.FileEncSHA256,
			DirectPath:        proto.String(up.DirectPath),
			MediaKeyTimestamp: proto.Int64(time.Now().Unix()),
		},
		Ancillary: &waMediaTransport.WAMediaTransport_Ancillary{
			FileLength: proto.Uint64(uint64(len(data))),
			Mimetype:   proto.String(u.Mime),
			// Messenger's apps won't show the media without this, and iOS
			// needs the size in it to be non-zero
			Thumbnail: &waMediaTransport.WAMediaTransport_Ancillary_Thumbnail{
				ThumbnailWidth:  proto.Uint32(uint32(tw)),
				ThumbnailHeight: proto.Uint32(uint32(th)),
			},
			ObjectID: proto.String(up.ObjectID),
		},
	}
	var c waConsumerApplication.ConsumerApplication_Content
	var err error
	switch waMediaType(u) {
	case whatsmeow.MediaImage:
		msg := &waConsumerApplication.ConsumerApplication_ImageMessage{Caption: &waCommon.MessageText{}}
		err = msg.Set(&waMediaTransport.ImageTransport{
			Integral:  &waMediaTransport.ImageTransport_Integral{Transport: tr},
			Ancillary: &waMediaTransport.ImageTransport_Ancillary{Width: proto.Uint32(uint32(w)), Height: proto.Uint32(uint32(h))},
		})
		c.Content = &waConsumerApplication.ConsumerApplication_Content_ImageMessage{ImageMessage: msg}
	case whatsmeow.MediaVideo:
		msg := &waConsumerApplication.ConsumerApplication_VideoMessage{Caption: &waCommon.MessageText{}}
		anc := &waMediaTransport.VideoTransport_Ancillary{Width: proto.Uint32(uint32(w)), Height: proto.Uint32(uint32(h))}
		if u.Mime == "image/gif" {
			anc.GifPlayback = proto.Bool(true)
		}
		err = msg.Set(&waMediaTransport.VideoTransport{
			Integral:  &waMediaTransport.VideoTransport_Integral{Transport: tr},
			Ancillary: anc,
		})
		c.Content = &waConsumerApplication.ConsumerApplication_Content_VideoMessage{VideoMessage: msg}
	default:
		msg := &waConsumerApplication.ConsumerApplication_DocumentMessage{FileName: proto.String(u.Name)}
		err = msg.Set(&waMediaTransport.DocumentTransport{
			Integral:  &waMediaTransport.DocumentTransport_Integral{Transport: tr},
			Ancillary: &waMediaTransport.DocumentTransport_Ancillary{},
		})
		c.Content = &waConsumerApplication.ConsumerApplication_Content_DocumentMessage{DocumentMessage: msg}
	}
	return &c, tr, err
}

func clampTo400(w, h int) (int, int) {
	if w > 400 {
		h = h * 400 / w
		w = 400
	}
	if h > 400 {
		w = w * 400 / h
		h = 400
	}
	return w, h
}

// pngNRGBA re-encodes a PNG that isn't plain 8-bit RGB or RGBA (palette,
// grey, 16-bit): Messenger rejects some of those in E2EE chats, as
// mautrix-meta found. Huge ones go as they are rather than being decoded
// into gigabytes.
func pngNRGBA(data []byte) []byte {
	cfg, err := png.DecodeConfig(bytes.NewReader(data))
	if err != nil || cfg.ColorModel == color.NRGBAModel || cfg.ColorModel == color.RGBAModel || cfg.Width*cfg.Height > 50_000_000 {
		return data
	}
	img, err := png.Decode(bytes.NewReader(data))
	if err != nil {
		return data
	}
	b := img.Bounds()
	out := image.NewNRGBA(image.Rect(0, 0, b.Dx(), b.Dy()))
	draw.Draw(out, out.Bounds(), img, b.Min, draw.Src)
	var buf bytes.Buffer
	if png.Encode(&buf, out) != nil {
		return data
	}
	return buf.Bytes()
}

// Loading the inbox replaces messagix's sync manager. Keep the live socket
// and its cursors intact by refreshing only the page used for uploads.
func (c *Core) reloadUploadPage(ctx context.Context) error {
	old := c.uploadPage.Load()
	c.cookieMu.Lock()
	jar := c.cookieJar
	c.cookieMu.Unlock()
	if jar == nil {
		return fmt.Errorf("Messenger session changed")
	}
	ck := &cookies.Cookies{Platform: types.Facebook}
	ck.UpdateValues(jar.GetAll())
	page := messagix.NewClient(ck, c.log, &messagix.Config{})
	c.log.Info().Msg("Meta requested a page reload for an upload")
	me, _, err := page.LoadMessagesPage(ctx)
	if err != nil {
		return fmt.Errorf("reloading Messenger: %w", err)
	}
	if me.GetFBID() != c.me.Load() {
		return fmt.Errorf("reloaded Messenger account doesn't match")
	}
	c.uploadPage.CompareAndSwap(old, page) // a concurrent login or reload wins
	return nil
}

func mercuryUpload(send func() (*types.MercuryUploadResponse, error), reload func() error) (int64, error) {
	resp, err := send()
	if errors.Is(err, types.ErrPleaseReloadPage) {
		if err := reload(); err != nil {
			return 0, err
		}
		resp, err = send()
	}
	if err != nil {
		return 0, err
	}
	if resp == nil || resp.Payload.RealMetadata == nil || resp.Payload.RealMetadata.GetFbId() == 0 {
		return 0, fmt.Errorf("Meta returned no attachment id")
	}
	return resp.Payload.RealMetadata.GetFbId(), nil
}
