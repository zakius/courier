//go:build unix

package main

import (
	"path/filepath"
	"syscall"
	"testing"
)

func TestReadUploadsFIFO(t *testing.T) {
	// refused before it's opened, which would block
	fifo := filepath.Join(t.TempDir(), "fifo")
	if err := syscall.Mkfifo(fifo, 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := readUploads([]string{fifo}); err == nil {
		t.Error("a FIFO accepted")
	}
}
