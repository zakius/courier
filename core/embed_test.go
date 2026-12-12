package main

import (
	"net/url"
	"strings"
	"testing"
)

func TestXPostID(t *testing.T) {
	for link, want := range map[string]string{
		"https://x.com/someone/status/2127476700426703321?s=20": "2127476700426703321",
		"https://fxtwitter.com/someone/status/123":              "123",
		"https://mobile.twitter.com/someone/status/456/photo/1": "456",
		"https://www.fixupx.com/someone/status/789":             "789",
		"https://x.com/someone":                                 "",
		"https://notx.com/someone/status/123":                   "",
		"https://x.com.evil.example/someone/status/123":         "",
		"https://example.com/someone/status/123":                "",
		"https://x.com/someone/status/123abc":                   "",
	} {
		u, _ := url.Parse(link)
		if got := xPostID(u); got != want {
			t.Errorf("%s: %q, want %q", link, got, want)
		}
	}
}

func TestOpenGraph(t *testing.T) {
	page := `<html><head><title>Plain &amp; title</title>
<meta property="og:title" content="OG title">
<meta name="description" content="plain description">
<meta property="og:description" content="OG &quot;description&quot;">
<meta property="og:image" content="/pic.jpg"><meta property="og:image:width" content="640">
</head><body><meta property="og:title" content="from the body"></body></html>`
	e := openGraph(strings.NewReader(page), "https://example.com/a/b")
	if e.Title != "OG title" || e.Text != `OG "description"` {
		t.Errorf("text: %+v", e)
	}
	if len(e.Images) != 1 || e.Images[0].URL != "https://example.com/pic.jpg" || e.Images[0].W != 640 {
		t.Errorf("image: %+v", e.Images)
	}
	e = openGraph(strings.NewReader(`<title>Only a title</title><meta name="twitter:image" content="javascript:alert(1)">`), "https://example.com/")
	if e.Title != "Only a title" || len(e.Images) != 0 {
		t.Errorf("fallbacks: %+v", e)
	}
}

func TestPublicOnly(t *testing.T) {
	for addr, public := range map[string]bool{
		"93.184.215.14:443":      true,
		"93.184.215.14:6379":     false,
		"[64:ff9b::a00:5]:443":   false,
		"[::a00:5]:443":          false,
		"198.18.0.1:443":         false,
		"[2002:a00:5::1]:443":    false,
		"[2606:4700::1111]:443":  true,
		"127.0.0.1:80":           false,
		"10.0.0.5:80":            false,
		"192.168.1.1:80":         false,
		"100.101.102.103:80":     false,
		"169.254.169.254:80":     false,
		"0.0.0.0:80":             false,
		"[::1]:80":               false,
		"[fd7a:115c:a1e0::1]:80": false,
		"[::ffff:127.0.0.1]:80":  false,
	} {
		if err := publicOnly("tcp", addr, nil); (err == nil) != public {
			t.Errorf("%s: %v", addr, err)
		}
	}
}
