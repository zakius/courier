package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"time"

	"go.mau.fi/whatsmeow"
	"go.mau.fi/whatsmeow/proto/waMediaTransport"
	"google.golang.org/protobuf/proto"

	"go.mau.fi/mautrix-meta/pkg/messagix/useragent"
)

const maxMediaSize = 200 << 20
const maxWebPicture = 20 << 20

// mediaFile is the path of attachment i of a message in the on-disk cache,
// downloading (and for E2EE, decrypting) it there on first use. Meta's CDN
// links expire after a while, so the cache is what keeps old media viewable.
func (c *Core) mediaFile(id string, i int) (string, error) {
	m, ok := c.store.message(id)
	if !ok || i < 0 || i >= len(m.Media) {
		return "", fmt.Errorf("no such attachment")
	}
	path := c.mediaPath(id, i)
	if err := c.ensureCached(c.ctx, m.Media[i], path); err != nil {
		c.log.Warn().Err(err).Str("msg", id).Msg("media download")
		return "", err
	}
	return path, nil
}

// pictureHosts are where Meta serves profile and chat pictures from.
var pictureHosts = []string{".fbcdn.net", ".fbsbx.com", ".facebook.com"}

// picture is the path of a profile or chat picture in the cache. It's keyed
// by the URL's path and its size (stp); the rest of the query is a signature
// that Meta renews.
func (c *Core) picture(addr string) (string, error) {
	u, err := url.Parse(addr)
	if err != nil || u.Scheme != "https" || !slices.ContainsFunc(pictureHosts, func(h string) bool { return strings.HasSuffix(u.Hostname(), h) }) {
		return "", fmt.Errorf("not a picture link")
	}
	sum := sha256.Sum256([]byte("picture " + u.Path + "?stp=" + u.Query().Get("stp")))
	path := filepath.Join(c.mediaDir, "pic-"+hex.EncodeToString(sum[:]))
	if err := c.ensureCached(c.ctx, Media{URL: addr}, path); err != nil {
		return "", err
	}
	touchIfStale(path)
	return path, nil
}

// touchIfStale refreshes a cached picture's mtime at most once a day so
// prunePictures's 30-day retention works without an utimensat syscall on every read.
func touchIfStale(path string) {
	if info, err := os.Stat(path); err == nil && time.Since(info.ModTime()) > 24*time.Hour {
		now := time.Now()
		os.Chtimes(path, now, now) // still in use: see prunePictures
	}
}

// prunePictures deletes cached pictures not shown for a month: people change
// their pictures, and the old ones would pile up.
func (c *Core) prunePictures() {
	ents, err := os.ReadDir(c.mediaDir)
	if err != nil {
		return
	}
	for _, e := range ents {
		info, err := e.Info()
		if err == nil && strings.HasPrefix(e.Name(), "pic-") && time.Since(info.ModTime()) > 30*24*time.Hour {
			os.Remove(filepath.Join(c.mediaDir, e.Name()))
		}
	}
}

// mediaPath is where attachment i of a message is cached.
func (c *Core) mediaPath(id string, i int) string {
	sum := sha256.Sum256([]byte(id + "/" + strconv.Itoa(i)))
	return filepath.Join(c.mediaDir, hex.EncodeToString(sum[:]))
}

// cacheMedia puts an attachment we already have into the cache, written
// aside and renamed into place like a download.
func (c *Core) cacheMedia(id string, i int, data []byte) error {
	tmp, err := os.CreateTemp(c.mediaDir, "dl-*")
	if err != nil {
		return err
	}
	_, err = tmp.Write(data)
	if cerr := tmp.Close(); err == nil {
		err = cerr
	}
	if err == nil {
		err = os.Rename(tmp.Name(), c.mediaPath(id, i))
	}
	if err != nil {
		os.Remove(tmp.Name())
	}
	return err
}

// In-flight downloads by cache path: a picture shown in two places, or
// opened while it's still loading, shares one download.
var (
	downloadsMu sync.Mutex
	downloads   = map[string]chan struct{}{}
)

func (c *Core) ensureCached(ctx context.Context, m Media, path string) error {
	for {
		if _, err := os.Stat(path); err == nil {
			return nil
		}
		downloadsMu.Lock()
		if done, ok := downloads[path]; ok {
			downloadsMu.Unlock()
			select {
			case <-done: // finished or failed; loop re-checks the cache
				continue
			case <-ctx.Done():
				return ctx.Err()
			}
		}
		done := make(chan struct{})
		downloads[path] = done
		downloadsMu.Unlock()

		dctx, cancel := context.WithTimeout(ctx, 5*time.Minute)
		err := c.downloadMedia(dctx, m, path)
		cancel()
		downloadsMu.Lock()
		delete(downloads, path)
		close(done)
		downloadsMu.Unlock()
		return err
	}
}

// downloadMedia streams the attachment into a temp file in the cache dir and
// renames it into place, so a half-finished download is never shown.
func (c *Core) downloadMedia(ctx context.Context, m Media, path string) (err error) {
	// CDN links need no session, so they don't wait for one; the rest
	// waits for the connection
	if c.offline {
		return errOffline
	}
	tmp, err := os.CreateTemp(c.mediaDir, "dl-*")
	if err != nil {
		return err
	}
	defer func() {
		tmp.Close()
		if err != nil {
			os.Remove(tmp.Name())
		}
	}()
	switch {
	case m.WA != nil:
		wa, err := c.waClient()
		if err != nil {
			return err
		}
		var tr waMediaTransport.WAMediaTransport
		if err := proto.Unmarshal(m.WA, &tr); err != nil {
			return err
		}
		if err := wa.DownloadFBToFile(ctx, tr.GetIntegral(), whatsmeow.MediaType(m.WAType), tmp); err != nil {
			return err
		}
	case m.ReceiverFetch != "" || m.URL != "":
		url := m.URL
		if m.ReceiverFetch != "" {
			if err := c.needOnline(); err != nil {
				return err
			}
			rf, err := c.client().FetchReceiverFetchMedia(ctx, m.ReceiverFetch)
			if err != nil {
				return fmt.Errorf("sticker lookup: %w", err)
			}
			url = rf.URL
		}
		req, err := http.NewRequestWithContext(ctx, http.MethodGet, url, nil)
		if err != nil {
			return err
		}
		client := http.DefaultClient
		if m.web {
			client = webClient
		} else {
			req.Header.Set("User-Agent", useragent.UserAgent)
		}
		resp, err := client.Do(req)
		if err != nil {
			return err
		}
		defer resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			// known limit: expired CDN links aren't refreshed; refetching the message would give a new one
			return fmt.Errorf("CDN returned %s", resp.Status)
		}
		limit := int64(maxMediaSize)
		// a link's picture loads as soon as it's shown, so it gets a picture's
		// size; only a video, which loads when played, may be large
		if m.web && m.Kind != "video" {
			limit = maxWebPicture
		}
		n, err := io.Copy(tmp, io.LimitReader(resp.Body, limit+1))
		if err != nil {
			return err
		} else if n > limit {
			return fmt.Errorf("attachment is over %d MB", limit>>20)
		}
	default:
		return fmt.Errorf("attachment has no source")
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), path)
}
