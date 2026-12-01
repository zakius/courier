package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"syscall"
	"time"

	"golang.org/x/net/html"
)

// Embed is what a shared link shows inline when Meta's own preview is bare:
// an X post (from the FxTwitter API) or a page's OpenGraph tags. Empty when
// the link had nothing to show.
type Embed struct {
	Title  string       `json:"title,omitempty"`
	Text   string       `json:"text,omitempty"`
	Author string       `json:"author,omitempty"`
	Images []EmbedMedia `json:"images,omitempty"`
	Video  *EmbedMedia  `json:"video,omitempty"`
}

type EmbedMedia struct {
	URL   string `json:"url"`
	Thumb string `json:"thumb,omitempty"`
	W     int    `json:"w,omitempty"`
	H     int    `json:"h,omitempty"`
	Loop  bool   `json:"loop,omitempty"` // an X "GIF", which is a silent MP4
}

// webClient fetches what senders' links point at. A message can name any
// address, so it connects only to public ones: the check runs on the address
// actually dialled, which also covers redirects and DNS names that resolve
// to the LAN. No proxy, so that check sees the real destination.
// The callers' contexts bound the whole request, as a video can take minutes.
var webClient = &http.Client{
	Transport: &http.Transport{
		DialContext:           (&net.Dialer{Timeout: 10 * time.Second, Control: publicOnly}).DialContext,
		TLSHandshakeTimeout:   10 * time.Second,
		ResponseHeaderTimeout: 15 * time.Second,
		MaxIdleConns:          10,
		IdleConnTimeout:       60 * time.Second,
	},
	CheckRedirect: func(req *http.Request, via []*http.Request) error {
		if len(via) >= 5 {
			return errors.New("too many redirects")
		}
		if req.URL.Scheme != "https" && req.URL.Scheme != "http" {
			return errors.New("not a web link")
		}
		return nil
	},
}

// notPublic are ranges IsGlobalUnicast lets through that still aren't the
// public internet: carrier-grade NAT (which Tailscale uses), IPv6 forms that
// carry an IPv4 address (a NAT64 gateway would reach a private one), and
// reserved or benchmarking space.
var notPublic = []netip.Prefix{
	netip.MustParsePrefix("0.0.0.0/8"),
	netip.MustParsePrefix("100.64.0.0/10"),
	netip.MustParsePrefix("192.0.0.0/24"),
	netip.MustParsePrefix("192.88.99.0/24"),
	netip.MustParsePrefix("198.18.0.0/15"),
	netip.MustParsePrefix("240.0.0.0/4"),
	netip.MustParsePrefix("::/96"),
	netip.MustParsePrefix("::ffff:0:0:0/96"),
	netip.MustParsePrefix("100::/64"),
	netip.MustParsePrefix("64:ff9b::/96"),
	netip.MustParsePrefix("64:ff9b:1::/48"),
	netip.MustParsePrefix("2001::/32"),
	netip.MustParsePrefix("2002::/16"),
	netip.MustParsePrefix("fec0::/10"),
}

// publicOnly also allows only the web's ports, so a link can't aim a request
// at some other service on a public host.
func publicOnly(network, address string, _ syscall.RawConn) error {
	ap, err := netip.ParseAddrPort(address)
	if err != nil {
		return err
	}
	if ap.Port() != 80 && ap.Port() != 443 {
		return fmt.Errorf("port %d is not a web port", ap.Port())
	}
	a := ap.Addr().Unmap()
	if !a.IsGlobalUnicast() || a.IsPrivate() {
		return fmt.Errorf("%s is not a public address", a)
	}
	for _, p := range notPublic {
		if p.Contains(a) {
			return fmt.Errorf("%s is not a public address", a)
		}
	}
	return nil
}

// errNoPreview is an answer that settles it: the page is gone, or isn't
// what a preview is made from. Anything else (a refused connection, a busy
// server) may pass, so it isn't kept.
var errNoPreview = errors.New("no preview")

// errNotWanted is an answer of another type than asked for: for a page,
// a file that has no preview; for the FxTwitter API, a challenge page.
var errNotWanted = errors.New("not the type asked for")

// xStatus matches a post on X and the sites that mirror its links.
var xStatus = regexp.MustCompile(`^(?:www\.|mobile\.)?(?:x|twitter|fxtwitter|fixupx|vxtwitter|fixvx)\.com$`)
var xStatusPath = regexp.MustCompile(`^/[^/]+/status/(\d+)(?:/|$)`)

func xPostID(u *url.URL) string {
	if !xStatus.MatchString(strings.ToLower(u.Hostname())) {
		return ""
	}
	if m := xStatusPath.FindStringSubmatch(u.Path); m != nil {
		return m[1]
	}
	return ""
}

// embed is the inline preview of a link, fetched once and then kept in the
// database, failures included, so a link isn't fetched again on every view.
func (c *Core) embed(link string) (Embed, error) {
	u, err := url.Parse(link)
	if err != nil || (u.Scheme != "https" && u.Scheme != "http") || u.Host == "" {
		return Embed{}, fmt.Errorf("not a web link")
	}
	// Meta's own pages show a login wall to a fetch without the session
	host := strings.ToLower(u.Hostname())
	for _, h := range []string{"facebook.com", "messenger.com", "fb.com", "fb.watch"} {
		if host == h || strings.HasSuffix(host, "."+h) {
			return Embed{}, nil
		}
	}
	key := "embed " + link
	var e Embed
	if c.store.getJSON(key, &e) {
		return e, nil
	}
	if c.offline {
		return Embed{}, errOffline
	}
	ctx, cancel := context.WithTimeout(c.ctx, 30*time.Second)
	defer cancel()
	if id := xPostID(u); id != "" {
		e, err = fetchXPost(ctx, id)
	} else {
		e, err = fetchOpenGraph(ctx, link)
	}
	if err != nil {
		c.log.Debug().Err(err).Str("url", link).Msg("embed")
		if !errors.Is(err, errNoPreview) {
			return Embed{}, err
		}
		e = Embed{}
	}
	return e, c.store.setJSON(key, e)
}

// getWeb is the body of a page, if it's one of the types asked for: a link
// to a file isn't read just to find it has no preview.
func getWeb(ctx context.Context, link string, types []string, limit int64) ([]byte, error) {
	req, err := http.NewRequestWithContext(ctx, http.MethodGet, link, nil)
	if err != nil {
		return nil, err
	}
	// sites answer bots that make link previews with the preview's tags
	req.Header.Set("User-Agent", "Mozilla/5.0 (compatible; Courier link preview)")
	req.Header.Set("Accept", strings.Join(types, ", "))
	resp, err := webClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	if resp.StatusCode == http.StatusNotFound || resp.StatusCode == http.StatusGone {
		return nil, fmt.Errorf("%w: %s answered %s", errNoPreview, req.URL.Host, resp.Status)
	}
	if resp.StatusCode != http.StatusOK {
		return nil, fmt.Errorf("%s answered %s", req.URL.Host, resp.Status)
	}
	// a missing type is read anyway: some servers send pages without one
	ctype := strings.ToLower(resp.Header.Get("Content-Type"))
	if ctype != "" && !slices.ContainsFunc(types, func(t string) bool { return strings.HasPrefix(ctype, t) }) {
		return nil, fmt.Errorf("%w: %s", errNotWanted, ctype)
	}
	return io.ReadAll(io.LimitReader(resp.Body, limit))
}

func fetchXPost(ctx context.Context, id string) (Embed, error) {
	body, err := getWeb(ctx, "https://api.fxtwitter.com/status/"+id, []string{"application/json"}, 1<<20)
	if err != nil {
		return Embed{}, err
	}
	type photo struct {
		URL    string `json:"url"`
		Width  int    `json:"width"`
		Height int    `json:"height"`
	}
	type video struct {
		URL     string        `json:"url"`
		Thumb   string        `json:"thumbnail_url"`
		Width   int           `json:"width"`
		Height  int           `json:"height"`
		Type    string        `json:"type"`
		Formats []videoFormat `json:"formats"`
	}
	var r struct {
		Tweet struct {
			Text   string `json:"text"`
			Author struct {
				Name       string `json:"name"`
				ScreenName string `json:"screen_name"`
			} `json:"author"`
			Media struct {
				Photos []photo `json:"photos"`
				Videos []video `json:"videos"`
			} `json:"media"`
		} `json:"tweet"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return Embed{}, fmt.Errorf("%w: %v", errNoPreview, err)
	}
	t := r.Tweet
	e := Embed{Text: t.Text}
	if t.Author.ScreenName != "" {
		e.Author = t.Author.Name + " @" + t.Author.ScreenName
	}
	for _, p := range t.Media.Photos {
		e.Images = append(e.Images, EmbedMedia{URL: p.URL, W: p.Width, H: p.Height})
	}
	if len(t.Media.Videos) > 0 {
		v := t.Media.Videos[0]
		e.Video = &EmbedMedia{URL: smallerMP4(v.URL, v.Formats), Thumb: v.Thumb, W: v.Width, H: v.Height, Loop: v.Type == "gif"}
	}
	return e, nil
}

// smallerMP4 picks the best MP4 up to about 720p's bitrate: the largest one
// can be hundreds of MB, and the bubble shows it small anyway.
type videoFormat struct {
	URL       string `json:"url"`
	Container string `json:"container"`
	Bitrate   int    `json:"bitrate"`
}

func smallerMP4(best string, formats []videoFormat) string {
	pick, rate := best, 0
	for _, f := range formats {
		if f.Container == "mp4" && f.Bitrate > rate && f.Bitrate <= 2_500_000 {
			pick, rate = f.URL, f.Bitrate
		}
	}
	return pick
}

func fetchOpenGraph(ctx context.Context, link string) (Embed, error) {
	body, err := getWeb(ctx, link, []string{"text/html", "application/xhtml+xml"}, 2<<20)
	if errors.Is(err, errNotWanted) {
		return Embed{}, fmt.Errorf("%w: %v", errNoPreview, err)
	} else if err != nil {
		return Embed{}, err
	}
	return openGraph(string(body), link), nil
}

// openGraph reads a page's preview tags (og:, then twitter:, then the plain
// title and description) from its head.
func openGraph(page, link string) Embed {
	tags := map[string]string{}
	var title string
	z := html.NewTokenizer(strings.NewReader(page))
	for {
		tt := z.Next()
		if tt == html.ErrorToken {
			break
		}
		name, hasAttr := z.TagName()
		tag := string(name)
		if tt == html.EndTagToken && tag == "head" || tt == html.StartTagToken && tag == "body" {
			break
		}
		if tag == "title" && tt == html.StartTagToken && title == "" {
			if z.Next() == html.TextToken {
				title = strings.TrimSpace(string(z.Text()))
			}
			continue
		}
		if tag != "meta" || !hasAttr {
			continue
		}
		var key, content string
		for {
			k, v, more := z.TagAttr()
			switch string(k) {
			case "property", "name":
				key = strings.ToLower(string(v))
			case "content":
				content = strings.TrimSpace(string(v))
			}
			if !more {
				break
			}
		}
		if _, seen := tags[key]; key != "" && content != "" && !seen {
			tags[key] = content
		}
	}
	first := func(keys ...string) string {
		for _, k := range keys {
			if v := tags[k]; v != "" {
				return v
			}
		}
		return ""
	}
	e := Embed{
		Title: first("og:title", "twitter:title"),
		Text:  first("og:description", "twitter:description", "description"),
	}
	if e.Title == "" {
		e.Title = title
	}
	if img := first("og:image", "og:image:url", "og:image:secure_url", "twitter:image", "twitter:image:src"); img != "" {
		// relative image links are relative to the page
		if base, err := url.Parse(link); err == nil {
			if u, err := base.Parse(img); err == nil && (u.Scheme == "https" || u.Scheme == "http") {
				var w, h int
				fmt.Sscan(tags["og:image:width"], &w)
				fmt.Sscan(tags["og:image:height"], &h)
				e.Images = []EmbedMedia{{URL: u.String(), W: w, H: h}}
			}
		}
	}
	return e
}

// webFile is the path of a picture or video an embed shows, downloaded into
// the cache through webClient. It shares the "pic-" prefix with profile
// pictures, so it's pruned the same way once not shown for a month.
func (c *Core) webFile(link string, video bool) (string, error) {
	u, err := url.Parse(link)
	if err != nil || (u.Scheme != "https" && u.Scheme != "http") || u.Host == "" {
		return "", fmt.Errorf("not a web link")
	}
	sum := sha256.Sum256([]byte("web " + link))
	path := filepath.Join(c.mediaDir, "pic-"+hex.EncodeToString(sum[:]))
	kind := "image"
	if video {
		kind = "video"
	}
	if err := c.ensureCached(c.ctx, Media{Kind: kind, URL: link, web: true}, path); err != nil {
		return "", err
	}
	now := time.Now()
	os.Chtimes(path, now, now)
	return path, nil
}
