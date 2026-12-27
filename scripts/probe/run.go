package main

import (
	"bytes"
	"crypto/rand"
	"encoding/binary"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"math"
	mrand "math/rand/v2"
	"net"
	"os"
	"sort"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const (
	warmUp   = 3 * time.Second       // the start of a load, which is not in its rate and its delay
	baseline = 3 * time.Second       // the time before a load, for the delay without it
	pingGap  = 20 * time.Millisecond // the mean time between two echo packets
)

type test struct {
	server  string
	key     []byte
	dir     string // "down", "up" or "" for no load
	rate    int64  // bit/s, 0 = no limit
	secs    int
	streams int
	pid     int
	wire    string
}

// The counters of the system at one moment.
type sample struct {
	at            time.Time
	cpu           time.Duration
	rx, tx        int64
	cpuOK, wireOK bool
}

func (t *test) sample() (s sample) {
	s.at = time.Now()
	if t.pid > 0 {
		s.cpu, s.cpuOK = cpuTime(t.pid)
	}
	if t.wire != "" {
		s.rx, s.tx, s.wireOK = wireBytes(t.wire)
	}
	return s
}

type ping struct {
	sent time.Time
	rtt  time.Duration // 0: no answer
}

type pings struct {
	conn net.Conn
	stop chan struct{}
	mu   sync.Mutex
	list []ping // the index is the sequence number
}

func startPings(server string, key []byte) (*pings, error) {
	conn, err := net.Dial("udp", server)
	if err != nil {
		return nil, err
	}
	p := &pings{conn: conn, stop: make(chan struct{})}
	packet := make([]byte, pingSize)
	id := packet[4:16]
	rand.Read(id)
	go func() {
		for seq := uint32(0); ; seq++ {
			binary.BigEndian.PutUint32(packet, seq)
			copy(packet[16:], mac(key, packet[:16]))
			p.mu.Lock()
			p.list = append(p.list, ping{sent: time.Now()})
			p.mu.Unlock()
			conn.Write(packet)
			// Random gaps: packets at a fixed interval can stay in step with a timer of the path, and then they
			// see only one part of its cycle.
			gap := min(time.Duration(mrand.ExpFloat64()*float64(pingGap)), 5*pingGap)
			select {
			case <-p.stop:
				return
			case <-time.After(gap):
			}
		}
	}()
	go func() {
		buf := make([]byte, 64)
		for {
			n, err := conn.Read(buf)
			now := time.Now()
			if errors.Is(err, net.ErrClosed) {
				return
			}
			if err != nil {
				// For example "connection refused" after an ICMP error. Later packets can get an answer.
				time.Sleep(10 * time.Millisecond)
				continue
			}
			if n != pingSize || !bytes.Equal(buf[4:16], id) {
				continue
			}
			seq := int(binary.BigEndian.Uint32(buf))
			p.mu.Lock()
			if seq < len(p.list) && p.list[seq].rtt == 0 {
				p.list[seq].rtt = now.Sub(p.list[seq].sent)
			}
			p.mu.Unlock()
		}
	}()
	return p, nil
}

// Stops the packets. An answer has 2 s to come, then its packet counts as lost.
func (p *pings) finish() {
	close(p.stop)
	time.Sleep(2 * time.Second)
	p.conn.Close()
}

// The sorted round-trip times in ms of the packets that were sent in a time window, and the part without an answer.
func (p *pings) window(from, to time.Time) (rtts []float64, lossPct float64) {
	p.mu.Lock()
	defer p.mu.Unlock()
	sent := 0
	for _, ping := range p.list {
		if ping.sent.Before(from) || !ping.sent.Before(to) {
			continue
		}
		sent++
		if ping.rtt > 0 {
			rtts = append(rtts, float64(ping.rtt)/float64(time.Millisecond))
		}
	}
	sort.Float64s(rtts)
	if sent == 0 {
		return nil, math.NaN()
	}
	return rtts, float64(sent-len(rtts)) * 100 / float64(sent)
}

func quantile(sorted []float64, q float64) float64 {
	if len(sorted) == 0 {
		return math.NaN()
	}
	return sorted[max(0, min(len(sorted)-1, int(math.Ceil(q*float64(len(sorted))))-1))]
}

// The rate in Mbit/s after the warm-up, and that of its slowest second.
func rates(bins []int64, secs int) (mean, worst float64, err error) {
	const second = int(time.Second / binTime)
	from, to := int(warmUp/binTime), min(len(bins), secs*second)
	if to-from < second {
		return 0, 0, errors.New("the load gave less than 1 s of data after the warm-up")
	}
	steady := bins[from:to]
	var sum, window int64
	least := int64(math.MaxInt64)
	for i, bytes := range steady {
		sum += bytes
		window += bytes
		if i >= second {
			window -= steady[i-second]
		}
		if i >= second-1 {
			least = min(least, window)
		}
	}
	mbit := func(bytes int64, bins int) float64 {
		return float64(bytes) * 8 / (float64(bins) * binTime.Seconds()) / 1e6
	}
	return mbit(sum, len(steady)), mbit(least, second), nil
}

// Runs the load. Returns the bytes of each binTime at the receiver, the TCP segments that the sender sent again
// (-1: not known) and the counters at the end of the load.
func (t *test) load(id string, streams int, control net.Conn, answers *json.Decoder) (bins []int64, retrans int64, after sample, err error) {
	conns := make([]*net.TCPConn, 0, streams)
	// A reset, not a normal close: the data that still waits in a socket must not make the test longer.
	closeAll := func() {
		for _, conn := range conns {
			conn.SetLinger(0)
			conn.Close()
		}
		conns = nil
	}
	defer closeAll()
	for range streams {
		conn, err := net.DialTimeout("tcp", t.server, 10*time.Second)
		if err != nil {
			return nil, 0, after, err
		}
		conns = append(conns, conn.(*net.TCPConn))
		if err := hello(conn, t.key, request{Op: "data", ID: id}); err != nil {
			return nil, 0, after, err
		}
	}
	end := time.Now().Add(time.Duration(t.secs) * time.Second)
	if t.dir == "down" {
		var total atomic.Int64
		for _, conn := range conns {
			go func() {
				buf := make([]byte, 256<<10)
				for {
					n, err := conn.Read(buf)
					total.Add(int64(n))
					if err != nil {
						return
					}
				}
			}()
		}
		var last int64
		tick := time.NewTicker(binTime)
		for time.Now().Before(end) {
			<-tick.C
			sum := total.Load()
			bins = append(bins, sum-last)
			last = sum
		}
		tick.Stop()
		after = t.sample()
	} else {
		block := make([]byte, 64<<10)
		rand.Read(block)
		var all sync.WaitGroup
		for _, conn := range conns {
			all.Add(1)
			go func() {
				defer all.Done()
				pace(conn, block, t.rate/int64(streams), end)
			}()
		}
		all.Wait()
		after = t.sample()
		for _, conn := range conns {
			retrans += tcpRetrans(conn)
		}
		retrans = max(-1, retrans)
	}
	closeAll()
	var result reply
	control.SetReadDeadline(time.Now().Add(30 * time.Second))
	if err := answers.Decode(&result); err != nil {
		return nil, 0, after, err
	}
	if result.Err != "" {
		return nil, 0, after, errors.New(result.Err)
	}
	if t.dir == "down" {
		return bins, result.Retrans, after, nil
	}
	return result.Bins, retrans, after, nil
}

func (t *test) run() (values []string, peer string, err error) {
	add := func(name string, value float64) { values = append(values, fmt.Sprintf("%s=%.3f", name, value)) }
	streams := t.streams
	if t.dir == "" {
		streams = 0
	} else if t.rate > 0 {
		streams = 1
	}
	control, err := net.DialTimeout("tcp", t.server, 10*time.Second)
	if err != nil {
		return nil, "", err
	}
	defer control.Close()
	if err := hello(control, t.key, request{Op: "test", Dir: t.dir, Rate: t.rate, Secs: t.secs, Streams: streams}); err != nil {
		return nil, "", err
	}
	answers := json.NewDecoder(control)
	var start reply
	control.SetReadDeadline(time.Now().Add(10 * time.Second))
	if err := answers.Decode(&start); err != nil {
		return nil, "", fmt.Errorf("no answer of the server (a wrong key?): %w", err)
	}
	if start.Err != "" {
		return nil, "", errors.New(start.Err)
	}
	pings, err := startPings(t.server, t.key)
	if err != nil {
		return nil, "", err
	}
	began := time.Now()
	var before, after sample
	var payload int64
	if t.dir == "" {
		before = t.sample()
		time.Sleep(time.Duration(t.secs) * time.Second)
		after = t.sample()
		pings.finish()
	} else {
		time.Sleep(baseline)
		before = t.sample()
		bins, retrans, end, err := t.load(start.ID, streams, control, answers)
		after = end
		pings.finish()
		if err != nil {
			return nil, "", err
		}
		mean, worst, err := rates(bins, t.secs)
		if err != nil {
			return nil, "", err
		}
		for _, bytes := range bins {
			payload += bytes
		}
		add("mbit", mean)
		add("worst_s_mbit", worst)
		if retrans >= 0 {
			add("retrans", float64(retrans))
		}
	}

	from := before.at
	if t.dir != "" {
		from = from.Add(warmUp)
	}
	rtts, loss := pings.window(from, after.at)
	if len(rtts) == 0 {
		return nil, "", errors.New("no UDP echo packet came back")
	}
	add("ping_p50_ms", quantile(rtts, 0.5))
	add("ping_p95_ms", quantile(rtts, 0.95))
	add("ping_p99_ms", quantile(rtts, 0.99))
	add("ping_loss_pct", loss)
	if t.dir != "" {
		idle, _ := pings.window(began, before.at)
		add("added_p50_ms", quantile(rtts, 0.5)-quantile(idle, 0.5))
		add("added_p95_ms", quantile(rtts, 0.95)-quantile(idle, 0.95))
	}

	seconds := after.at.Sub(before.at).Seconds()
	if before.cpuOK && after.cpuOK {
		cpu := (after.cpu - before.cpu).Seconds()
		add("vpn_cpu_pct", cpu*100/seconds)
		if payload > 0 {
			add("vpn_cpu_ms_per_gb", cpu*1000/(float64(payload)/1e9))
		}
	}
	if before.wireOK && after.wireOK {
		add("wire_up_mbit", float64(after.tx-before.tx)*8/seconds/1e6)
		add("wire_down_mbit", float64(after.rx-before.rx)*8/seconds/1e6)
	}
	return values, start.Peer, nil
}

func run(args []string) {
	t := &test{}
	flags := flag.NewFlagSet("run", flag.ExitOnError)
	flags.StringVar(&t.server, "server", "", "IP:PORT of ombra-probe serve")
	name := flags.String("case", "link", "the name of the link in the result line")
	phase := flags.String("phase", "idle", "idle, download_max, upload_max, download_<Mbit/s> or upload_<Mbit/s>")
	number := flags.Int("run", 0, "the number of the run in the result line")
	flags.IntVar(&t.secs, "secs", 20, "the time of the load, or of the phase idle")
	flags.IntVar(&t.streams, "streams", 4, "the TCP streams of a load without a rate (a load with a rate has 1)")
	flags.IntVar(&t.pid, "pid", 0, "the process of the VPN, for its CPU time")
	flags.StringVar(&t.wire, "wire", "", "the physical interface, for its byte counters")
	extra := flags.String("extra", "", "more key=value words for the result line")
	flags.Parse(args)

	kind, amount, _ := strings.Cut(*phase, "_")
	switch kind {
	case "idle":
	case "download":
		t.dir = "down"
	case "upload":
		t.dir = "up"
	default:
		fatal("unknown phase", *phase)
	}
	if t.dir != "" && amount != "max" {
		mbit, err := strconv.ParseFloat(amount, 64)
		if t.rate = int64(mbit * 1e6); err != nil || t.rate <= 0 {
			fatal("unknown phase", *phase)
		}
	}
	if t.secs < 5 || t.secs > maxSecs || t.streams < 1 || t.streams > 16 {
		fatal("-secs must be 5 to 120, -streams 1 to 16")
	}
	t.key, _ = loadKey()

	line := fmt.Sprintf("LAB case=%s phase=%s run=%d", *name, *phase, *number)
	values, peer, err := t.run()
	if err != nil {
		// The same word as in the labs of the core: scripts/lab.zsh compare counts these runs and drops their numbers.
		fmt.Fprintln(os.Stderr, "error:", err)
		fmt.Println(line, "tunnel_ended=1")
		os.Exit(1)
	}
	fmt.Println("# peer", peer)
	fmt.Println(strings.TrimSpace(line + " tunnel_ended=0 " + strings.Join(values, " ") + " " + *extra))
}
