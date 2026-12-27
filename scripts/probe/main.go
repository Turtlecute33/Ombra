// ombra-probe: the two ends of a measurement on a real link (scripts/bench.zsh). Only the Go standard library.
//
//	ombra-probe serve -listen :47800                on a server that you control
//	ombra-probe run -server IP:PORT -phase P ...    on the Mac, or on the phone from adb shell
//
// The key is 32 random bytes in hex: PROBE_KEY, or the first line of the standard input. It is never an argument,
// because other users of a machine can read the arguments of a process.
//
// A test has TCP streams that carry the load and UDP echo packets that give the delay. Each TCP connection starts
// with a nonce of the server and an HMAC of the client over the nonce and the request. The server answers a UDP
// packet only if its HMAC is correct, and with the same bytes, so it cannot make a larger answer for a third party.
// The load is random bytes: there is nothing to keep secret, so there is no encryption.
package main

import (
	"bufio"
	"bytes"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strings"
	"time"
)

const (
	binTime  = 100 * time.Millisecond // the step of the rate samples
	pingSize = 32                     // sequence number (4), run ID (12), HMAC (16)
	maxSecs  = 120
)

// The first line of a TCP connection, after the HMAC.
type request struct {
	Op      string `json:"op"`           // "test" on the control connection, "data" on a stream
	ID      string `json:"id,omitempty"` // of the test, on a stream
	Dir     string `json:"dir,omitempty"`
	Rate    int64  `json:"rate,omitempty"` // bit/s for all streams together, 0 = no limit
	Secs    int    `json:"secs,omitempty"`
	Streams int    `json:"streams,omitempty"`
}

// A line of the server on the control connection: the first has ID and Peer, the last has the results.
type reply struct {
	Err     string  `json:"err,omitempty"`
	ID      string  `json:"id,omitempty"`
	Peer    string  `json:"peer,omitempty"`    // a keyed hash of the address of the client: it shows a new exit, not the address
	Bins    []int64 `json:"bins,omitempty"`    // upload: the bytes that came in each binTime
	Retrans int64   `json:"retrans,omitempty"` // download: the TCP segments that the server sent again
}

func mac(key []byte, parts ...[]byte) []byte {
	h := hmac.New(sha256.New, key)
	for _, part := range parts {
		h.Write(part)
	}
	return h.Sum(nil)
}

// The client side of the start of a connection.
func hello(conn net.Conn, key []byte, req request) error {
	conn.SetDeadline(time.Now().Add(10 * time.Second))
	defer conn.SetDeadline(time.Time{})
	nonce := make([]byte, 16)
	if _, err := io.ReadFull(conn, nonce); err != nil {
		return err
	}
	body, _ := json.Marshal(req)
	_, err := fmt.Fprintf(conn, "%x %s\n", mac(key, nonce, body), body)
	return err
}

// The server side of the start of a connection. Later reads must use the returned reader.
func greet(conn net.Conn, key []byte) (request, *bufio.Reader, error) {
	var req request
	nonce := make([]byte, 16)
	rand.Read(nonce)
	conn.SetDeadline(time.Now().Add(10 * time.Second))
	defer conn.SetDeadline(time.Time{})
	if _, err := conn.Write(nonce); err != nil {
		return req, nil, err
	}
	reader := bufio.NewReaderSize(conn, 1024)
	line, err := reader.ReadSlice('\n')
	if err != nil {
		return req, nil, err
	}
	sum, body, found := bytes.Cut(line[:len(line)-1], []byte(" "))
	want, err := hex.DecodeString(string(sum))
	if !found || err != nil || !hmac.Equal(want, mac(key, nonce, body)) {
		return req, nil, errors.New("wrong key")
	}
	return req, reader, json.Unmarshal(body, &req)
}

// Writes random bytes until end: at rate bit/s, or as fast as the connection takes them when rate is 0.
func pace(conn net.Conn, block []byte, rate int64, end time.Time) {
	conn.SetWriteDeadline(end)
	if rate == 0 {
		for {
			if _, err := conn.Write(block); err != nil {
				return
			}
		}
	}
	start, sent := time.Now(), int64(0)
	for now := start; now.Before(end); now = time.Now() {
		due := int64(now.Sub(start).Seconds()*float64(rate)/8) - sent
		// After a stop, the data of more than 100 ms does not go out as one burst: the rest is not sent.
		if limit := rate / 80; due > limit {
			sent += due - limit
			due = limit
		}
		for due > 0 {
			n := min(due, int64(len(block)))
			if _, err := conn.Write(block[:n]); err != nil {
				return
			}
			sent += n
			due -= n
		}
		time.Sleep(5 * time.Millisecond)
	}
}

func loadKey() (key []byte, in *bufio.Reader) {
	text := os.Getenv("PROBE_KEY")
	if text == "" {
		in = bufio.NewReader(os.Stdin)
		text, _ = in.ReadString('\n')
	}
	key, err := hex.DecodeString(strings.TrimSpace(text))
	if err != nil || len(key) != 32 {
		fatal("the key must be 32 bytes in hex: PROBE_KEY, or the first line of the standard input")
	}
	return key, in
}

func fatal(text ...any) {
	fmt.Fprintln(os.Stderr, append([]any{"error:"}, text...)...)
	os.Exit(2)
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "serve" {
		serve(os.Args[2:])
	} else if len(os.Args) > 1 && os.Args[1] == "run" {
		run(os.Args[2:])
	} else {
		fatal("usage: ombra-probe serve|run [flags]   (see scripts/bench.zsh)")
	}
}
