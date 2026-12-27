package main

import (
	"bytes"
	"fmt"
	"net"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unsafe"
)

// The CPU time of a process, in user and kernel mode. The shell of adb can read it for each process.
func cpuTime(pid int) (time.Duration, bool) {
	data, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return 0, false
	}
	// The name of the process can have spaces: the numbers start after the last ")". utime and stime are 14 and 15.
	fields := strings.Fields(string(data[bytes.LastIndexByte(data, ')')+1:]))
	if len(fields) < 13 {
		return 0, false
	}
	user, err1 := strconv.ParseInt(fields[11], 10, 64)
	kernel, err2 := strconv.ParseInt(fields[12], 10, 64)
	// The unit is 1/100 s on Linux and Android (USER_HZ).
	return time.Duration(user+kernel) * (time.Second / 100), err1 == nil && err2 == nil
}

// The bytes that an interface received and sent.
func wireBytes(name string) (rx, tx int64, ok bool) {
	data, err := os.ReadFile("/proc/net/dev")
	if err != nil {
		return 0, 0, false
	}
	for _, line := range strings.Split(string(data), "\n") {
		device, counters, found := strings.Cut(line, ":")
		fields := strings.Fields(counters)
		if !found || strings.TrimSpace(device) != name || len(fields) < 9 {
			continue
		}
		rx, err1 := strconv.ParseInt(fields[0], 10, 64)
		tx, err2 := strconv.ParseInt(fields[8], 10, 64)
		return rx, tx, err1 == nil && err2 == nil
	}
	return 0, 0, false
}

// The segments that this end of a connection sent again, or -1.
func tcpRetrans(conn *net.TCPConn) int64 {
	count := int64(-1)
	if raw, err := conn.SyscallConn(); err == nil {
		raw.Control(func(fd uintptr) {
			var info syscall.TCPInfo
			size := uint32(unsafe.Sizeof(info))
			_, _, errno := syscall.Syscall6(syscall.SYS_GETSOCKOPT, fd, syscall.IPPROTO_TCP, syscall.TCP_INFO,
				uintptr(unsafe.Pointer(&info)), uintptr(unsafe.Pointer(&size)), 0)
			if errno == 0 {
				count = int64(info.Total_retrans)
			}
		})
	}
	return count
}
