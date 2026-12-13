package main

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestPictureRetention(t *testing.T) {
	c := &Core{mediaDir: t.TempDir(), offline: true}
	old := time.Now().Add(-31 * 24 * time.Hour)
	cached := func(name string) string {
		path := filepath.Join(c.mediaDir, name)
		if err := os.WriteFile(path, nil, 0600); err != nil {
			t.Fatal(err)
		}
		if err := os.Chtimes(path, old, old); err != nil {
			t.Fatal(err)
		}
		return path
	}
	recent, stale, attachment := cached("pic-recent"), cached("pic-stale"), cached("attachment")
	if err := c.ensureCached(t.Context(), Media{}, recent); err != nil {
		t.Fatal(err)
	}
	c.prunePictures()
	if _, err := os.Stat(stale); !os.IsNotExist(err) {
		t.Fatalf("stale picture: %v", err)
	}
	for _, path := range []string{recent, attachment} {
		if _, err := os.Stat(path); err != nil {
			t.Fatal(err)
		}
	}
}
