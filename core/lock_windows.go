package main

import (
	"os"

	"golang.org/x/sys/windows"
)

// lockDir takes the data dir's lock without waiting; it holds until f closes.
func lockDir(f *os.File) error {
	flags := uint32(windows.LOCKFILE_EXCLUSIVE_LOCK | windows.LOCKFILE_FAIL_IMMEDIATELY)
	return windows.LockFileEx(windows.Handle(f.Fd()), flags, 0, 1, 0, new(windows.Overlapped))
}
