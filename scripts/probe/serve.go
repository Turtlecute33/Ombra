package main

import (
	"bufio"
	"crypto/hmac"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"flag"
	"io"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"time"
)

type stream struct {
	conn   *net.TCPConn
	reader *bufio.Reader
}

type session struct {
	id      string
	streams chan stream
}

// One test at a time: a second test would change the numbers of the first.
type server struct {
	key []byte
	mu  sync.Mutex
	now *session
}

func serve(args []string) {
	flags := flag.NewFlagSet("serve", flag.ExitOnError)
	listen := flags.String("listen", ":47800", "the address and the port, for TCP and UDP")
	hours := flags.Float64("hours", 3, "the server ends after this time")
	temp := flags.Bool("temp", false, "delete the file of this program at the start (Linux lets it run on)")
	flags.Parse(args)
	if *temp {
		if exe, err := os.Executable(); err == nil {
			os.Remove(exe)
		}
	}
	key, in := loadKey()
	if in != nil {
		// The key came from the SSH session: the server ends together with it.
		go func() { io.Copy(io.Discard, in); os.Exit(0) }()
	}
	time.AfterFunc(time.Duration(*hours*float64(time.Hour)), func() { os.Exit(0) })
	tcp, err := net.Listen("tcp", *listen)
	if err != nil {
		fatal(err)
	}
	udp, err := net.ListenPacket("udp", *listen)
	if err != nil {
		fatal(err)
	}
	go echo(udp, key)
	s := &server{key: key}
	for {
		conn, err := tcp.Accept()
		if err != nil {
			fatal(err)
		}
		go s.handle(conn.(*net.TCPConn))
	}
}

func echo(udp net.PacketConn, key []byte) {
	buf := make([]byte, 64)
	for {
		n, from, err := udp.ReadFrom(buf)
		if err != nil {
			fatal(err)
		}
		if n == pingSize && hmac.Equal(buf[16:pingSize], mac(key, buf[:16])[:16]) {
			udp.WriteTo(buf[:n], from)
		}
	}
}

func (s *server) handle(conn *net.TCPConn) {
	req, reader, err := greet(conn, s.key)
	if err != nil {
		conn.Close()
		return
	}
	switch req.Op {
	case "test":
		s.test(conn, req)
	case "data":
		s.mu.Lock()
		now := s.now
		s.mu.Unlock()
		if now != nil && now.id == req.ID {
			select {
			case now.streams <- stream{conn, reader}:
				return
			default:
			}
		}
	}
	conn.Close()
}

func (s *server) test(control *net.TCPConn, req request) {
	answer := json.NewEncoder(control)
	if req.Dir == "" {
		req.Streams = 0
	}
	if req.Secs < 1 || req.Secs > maxSecs || req.Streams < 0 || req.Streams > 16 || req.Rate < 0 {
		answer.Encode(reply{Err: "the request is out of range"})
		return
	}
	id := make([]byte, 8)
	rand.Read(id)
	now := &session{id: hex.EncodeToString(id), streams: make(chan stream, req.Streams)}
	s.mu.Lock()
	busy := s.now != nil
	if !busy {
		s.now = now
	}
	s.mu.Unlock()
	if busy {
		answer.Encode(reply{Err: "another test runs"})
		return
	}
	defer func() { s.mu.Lock(); s.now = nil; s.mu.Unlock() }()

	control.SetDeadline(time.Now().Add(time.Duration(req.Secs+60) * time.Second))
	host, _, _ := net.SplitHostPort(control.RemoteAddr().String())
	answer.Encode(reply{ID: now.id, Peer: hex.EncodeToString(mac(s.key, []byte("peer"), []byte(host))[:4])})

	var streams []stream
	defer func() {
		for _, st := range streams {
			st.conn.Close()
		}
	}()
	late := time.After(30 * time.Second)
	for len(streams) < req.Streams {
		select {
		case st := <-now.streams:
			streams = append(streams, st)
		case <-late:
			answer.Encode(reply{Err: "not all streams came"})
			return
		}
	}
	var result reply
	if req.Dir == "down" {
		result.Retrans = send(streams, req)
	} else if req.Dir == "up" {
		result.Bins = receive(streams, req)
	}
	answer.Encode(result)
}

// Download: the client stops the test, so a stream ends with an error of the write or at the deadline.
func send(streams []stream, req request) int64 {
	block := make([]byte, 64<<10)
	rand.Read(block)
	end := time.Now().Add(time.Duration(req.Secs) * time.Second)
	var retrans atomic.Int64
	var all sync.WaitGroup
	for _, st := range streams {
		all.Add(1)
		go func() {
			defer all.Done()
			pace(st.conn, block, req.Rate/int64(len(streams)), end)
			retrans.Add(max(0, tcpRetrans(st.conn)))
		}()
	}
	all.Wait()
	return retrans.Load()
}

// Upload: the bytes that came in each binTime, from the first byte until the client closes the streams.
func receive(streams []stream, req request) []int64 {
	var total atomic.Int64
	var all sync.WaitGroup
	var once sync.Once
	first, done := make(chan struct{}), make(chan struct{})
	deadline := time.Now().Add(time.Duration(req.Secs+15) * time.Second)
	for _, st := range streams {
		all.Add(1)
		go func() {
			defer all.Done()
			st.conn.SetReadDeadline(deadline)
			buf := make([]byte, 256<<10)
			for {
				n, err := st.reader.Read(buf)
				if n > 0 {
					once.Do(func() { close(first) })
					total.Add(int64(n))
				}
				if err != nil {
					return
				}
			}
		}()
	}
	go func() { all.Wait(); close(done) }()
	select {
	case <-first:
	case <-done:
		return nil
	}
	var bins []int64
	var last int64
	tick := time.NewTicker(binTime)
	defer tick.Stop()
	for {
		select {
		case <-tick.C:
			sum := total.Load()
			bins = append(bins, sum-last)
			last = sum
		case <-done:
			return bins
		}
	}
}
