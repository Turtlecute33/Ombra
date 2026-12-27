package main

import (
	"encoding/binary"
	"net"
	"os/exec"
	"strconv"
	"strings"
	"syscall"
	"time"
	"unsafe"
)

// The CPU time of a process, in user and kernel mode. /bin/ps can read it for a process of root.
func cpuTime(pid int) (time.Duration, bool) {
	out, err := exec.Command("/bin/ps", "-o", "cputime=", "-p", strconv.Itoa(pid)).Output()
	if err != nil {
		return 0, false
	}
	// minutes:seconds.hundredths. The minutes have no upper limit.
	minutes, seconds, found := strings.Cut(strings.TrimSpace(string(out)), ":")
	whole, err1 := strconv.Atoi(minutes)
	rest, err2 := strconv.ParseFloat(seconds, 64)
	if !found || err1 != nil || err2 != nil {
		return 0, false
	}
	return time.Duration((float64(whole)*60 + rest) * float64(time.Second)), true
}

// The bytes that an interface received and sent.
func wireBytes(name string) (rx, tx int64, ok bool) {
	out, err := exec.Command("/usr/sbin/netstat", "-I", name, "-b", "-n").Output()
	lines := strings.Split(string(out), "\n")
	if err != nil || len(lines) < 2 {
		return 0, 0, false
	}
	// The row of the link layer. From the end: Coll, Obytes, Oerrs, Opkts, Ibytes. The address column can be empty.
	fields := strings.Fields(lines[1])
	if len(fields) < 9 {
		return 0, 0, false
	}
	rx, err1 := strconv.ParseInt(fields[len(fields)-5], 10, 64)
	tx, err2 := strconv.ParseInt(fields[len(fields)-2], 10, 64)
	return rx, tx, err1 == nil && err2 == nil
}

// The packets that this end of a connection sent again, or -1.
func tcpRetrans(conn *net.TCPConn) int64 {
	const tcpConnectionInfo = 0x106 // TCP_CONNECTION_INFO of <netinet/tcp.h>
	count := int64(-1)
	if raw, err := conn.SyscallConn(); err == nil {
		raw.Control(func(fd uintptr) {
			var info [112]byte // struct tcp_connection_info
			size := uint32(len(info))
			_, _, errno := syscall.Syscall6(syscall.SYS_GETSOCKOPT, fd, syscall.IPPROTO_TCP, tcpConnectionInfo,
				uintptr(unsafe.Pointer(&info)), uintptr(unsafe.Pointer(&size)), 0)
			if errno == 0 {
				count = int64(binary.LittleEndian.Uint64(info[104:])) // tcpi_txretransmitpackets
			}
		})
	}
	return count
}
