package main

import (
	"syscall"
	"time"
	"unsafe"
)

// On Windows time.Now advances in steps of about half a millisecond, far
// too coarse for these measurements, so read the performance counter.
var (
	kernel32         = syscall.NewLazyDLL("kernel32.dll")
	queryCounter     = kernel32.NewProc("QueryPerformanceCounter")
	queryFrequency   = kernel32.NewProc("QueryPerformanceFrequency")
	counterFrequency = func() float64 {
		var f int64
		queryFrequency.Call(uintptr(unsafe.Pointer(&f)))
		return float64(f)
	}()
)

// now is a monotonic reading with sub-microsecond resolution.
func now() time.Duration {
	var c int64
	queryCounter.Call(uintptr(unsafe.Pointer(&c)))
	return time.Duration(float64(c) / counterFrequency * 1e9)
}
