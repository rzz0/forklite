//go:build !windows

package main

import "time"

var clockStart = time.Now()

// now is a monotonic reading.
func now() time.Duration { return time.Since(clockStart) }
