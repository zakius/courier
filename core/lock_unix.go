//go:build unix

package main

import (
	"os"
	"syscall"
)

// lockDir takes the data dir's lock without waiting; it holds until f closes.
func lockDir(f *os.File) error {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB)
}
