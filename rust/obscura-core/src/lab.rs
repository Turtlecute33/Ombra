//! Speed lab: the Stealth path without network noise. Run it on the Mac, in `rust/obscura-core`:
//! `cargo test --release --locked --offline --lib lab:: -- --ignored --nocapture --test-threads=1`
//!
//! The client code of a Stealth tunnel (QUIC with padding, the BBR copy, WireGuard) talks to the test relay through a
//! link emulator in the same process: a rate, a one-way delay and a drop-tail buffer for each direction. Each run gets
//! the same link, so a change of the congestion control shows without the noise of a real network. The apps are Reno
//! flows over ICMP echo (the exit answers an upload request with a short reply, as the ACK of a TCP upload, and a
//! download request with 1280 bytes): as the TCP flows of apps, they fill the tunnel until they lose packets. A ping each 20 ms gives the RTT under load. Not measured: the radio of a phone, a real relay. The CPU is in `lab/bench.rs`.
//!
//! `LAB_REPEATS=n` runs each case n times and prints the median and the range of each number. `LAB_SEED` sets the
//! random losses and the jitter of the link (the same in each run with the same number). Each run also prints `LAB`
//! lines that `scripts/lab.zsh compare` reads, to compare two builds. `LAB_UTUN=1` puts the stand-in for the utun of
//! macOS (`lab/utun.rs`) between the apps and the tunnel of each scenario, with a reader that waits for room, as in the
//! Mac daemon.

mod bench;
mod utun;

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use etherparse::PacketBuilder;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::runtime::{Builder, Handle};
use tokio::select;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, interval, sleep_until};
use uuid::Uuid;

use crate::constants::DEFAULT_RELAY_SNI;
use crate::net::{new_quic, new_udp};
use crate::quic_tuning::{MtuPolicy, QuicTuning, ack_frequency_enabled};
use crate::quicwg::{QuicWgConn, QuicWgConnHandshaking, QuicWgConnPacketSender, TUNNEL_MTU};
use crate::test_relay::{BURST_MARKER, CLIENT_TUNNEL_IP, DOWNLOAD_MARKER, EXIT_TUNNEL_IP, TestRelay, UPLOAD_MARKER};
use crate::tokio::AbortOnDrop;

const PING_ID: u16 = 0xffff;
const STREAM_ID: u16 = 0xfffe;
const PING_GAP: Duration = Duration::from_millis(20);
const PACKET_SIZE: usize = TUNNEL_MTU as usize;

/// The numbers of one run of one phase, by name.
type Metrics = Vec<(&'static str, f64)>;

/// The number of runs of each case: `LAB_REPEATS`, or `default`.
fn repeats(default: usize) -> usize {
    env_number("LAB_REPEATS").map_or(default, |runs| runs as usize).max(1)
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// One line that a script can read: the case, the phase, the run and each number.
fn print_metrics(case: &str, phase: &str, run: usize, metrics: &Metrics) {
    // One field must not hold a space.
    let key = |name: &str| name.replace(|c: char| !c.is_ascii_alphanumeric() && c != '.', "_");
    let values: Vec<String> = metrics.iter().map(|(name, value)| format!("{name}={value:.3}")).collect();
    println!("LAB case={} phase={} run={run} {}", key(case), key(phase), values.join(" "));
}

/// The median and the range of each number over the runs of one phase. A run whose tunnel failed has no valid numbers
/// and is left out.
fn print_summary(phase: &str, runs: &[&Metrics]) {
    let runs: Vec<&Metrics> = runs.iter().copied().filter(|run| !run.contains(&("tunnel_ended", 1.0))).collect();
    if runs.is_empty() {
        println!("  {phase}: no run with a working tunnel");
        return;
    }
    println!("  {phase} ({} runs)", runs.len());
    for (index, (name, _)) in runs[0].iter().enumerate() {
        let mut values: Vec<f64> = runs.iter().map(|run| run[index].1).collect();
        values.sort_by(f64::total_cmp);
        let median = (values[(values.len() - 1) / 2] + values[values.len() / 2]) / 2.0;
        println!("    {name:<20} {median:>12.2}  [{:.2} .. {:.2}]", values[0], values[values.len() - 1]);
    }
}

/// One direction of a link.
#[derive(Clone, Copy, Debug)]
struct Dir {
    mbit: u64,
    delay_ms: u64,
    /// The longest queue, as time at the link rate. A datagram that does not fit is dropped.
    buffer_ms: u64,
    /// Random loss, in datagrams per thousand. 1000 is an outage.
    loss_permille: u32,
    /// A random extra delay of up to this, as on a radio link. The order stays.
    jitter_ms: u64,
    /// Larger datagrams are dropped, as on a path with a small MTU that drops instead of sending an ICMP error.
    max_datagram: usize,
    /// The rate falls for a moment again and again, as on a radio link with other stations.
    dip: Option<Dip>,
}

/// Each `every_ms`, the link has `percent` of its rate for `for_ms`. 0 percent is a stop.
#[derive(Clone, Copy, Debug)]
struct Dip {
    every_ms: u64,
    for_ms: u64,
    percent: u64,
}

#[derive(Clone, Copy, Debug)]
struct Link {
    up: Dir,
    down: Dir,
}

impl Link {
    /// A downlink of `mbit` with `rtt_ms`, a buffer of `buffer_ms`, and a fast uplink.
    const fn downlink(mbit: u64, rtt_ms: u64, buffer_ms: u64) -> Self {
        let up = Self::uplink(mbit, rtt_ms, buffer_ms);
        Self { up: Dir { mbit: 2000, buffer_ms: 100, ..up.down }, down: Dir { mbit, buffer_ms, ..up.up } }
    }

    /// An uplink of `mbit` with `rtt_ms`, a buffer of `buffer_ms`, and a fast downlink.
    const fn uplink(mbit: u64, rtt_ms: u64, buffer_ms: u64) -> Self {
        let half = rtt_ms / 2;
        Self {
            up: Dir { mbit, delay_ms: half, buffer_ms, loss_permille: 0, jitter_ms: 0, max_datagram: usize::MAX, dip: None },
            down: Dir {
                mbit: 2000,
                delay_ms: rtt_ms - half,
                buffer_ms: 100,
                loss_permille: 0,
                jitter_ms: 0,
                max_datagram: usize::MAX,
                dip: None,
            },
        }
    }

    /// Random loss in both directions.
    const fn loss(mut self, permille: u32) -> Self {
        self.up.loss_permille = permille;
        self.down.loss_permille = permille;
        self
    }

    /// Random extra delay in both directions.
    const fn jitter(mut self, ms: u64) -> Self {
        self.up.jitter_ms = ms;
        self.down.jitter_ms = ms;
        self
    }

    /// Dips of the rate in both directions, at the same times: the air of a radio link is one for both.
    const fn dips(mut self, every_ms: u64, for_ms: u64, percent: u64) -> Self {
        self.up.dip = Some(Dip { every_ms, for_ms, percent });
        self.down.dip = self.up.dip;
        self
    }

    /// Datagrams larger than `size` are dropped in both directions.
    const fn max_datagram(mut self, size: usize) -> Self {
        self.up.max_datagram = size;
        self.down.max_datagram = size;
        self
    }

    /// No datagram goes through, in either direction.
    const fn outage(self) -> Self {
        self.loss(1000)
    }
}

/// A UDP forwarder between the client and `upstream` that shapes each direction as its `Link` says.
pub(crate) struct ShapedPath {
    pub(crate) addr: SocketAddr,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    /// Bytes that the uplink and the downlink carried.
    up_bytes: Arc<AtomicU64>,
    down_bytes: Arc<AtomicU64>,
    _tasks: [AbortOnDrop; 2],
}

impl ShapedPath {
    fn spawn(upstream: SocketAddr, link: Link, seed: u64) -> Self {
        let (client_side, relay_side) = (loopback_socket(None), loopback_socket(Some(upstream)));
        let addr = client_side.local_addr().unwrap();
        let link = Arc::new(Mutex::new(link));
        let client = Arc::new(Mutex::new(None));
        let (drops, up_bytes, down_bytes) = (Arc::default(), Arc::default(), Arc::default());
        let uplink = shape(
            client_side.clone(),
            relay_side.clone(),
            client.clone(),
            link.clone(),
            Arc::clone(&drops),
            true,
            Arc::clone(&up_bytes),
            StdRng::seed_from_u64(seed),
        );
        let downlink = shape(
            relay_side,
            client_side,
            client,
            link.clone(),
            Arc::clone(&drops),
            false,
            Arc::clone(&down_bytes),
            StdRng::seed_from_u64(seed ^ 0x5eed),
        );
        let tasks = [AbortOnDrop::spawn(uplink), AbortOnDrop::spawn(downlink)];
        Self { addr, link, drops, up_bytes, down_bytes, _tasks: tasks }
    }

    /// A fast path with this round-trip time, for the tests of other modules.
    #[cfg_attr(feature = "phone", allow(dead_code))]
    pub(crate) fn with_rtt(upstream: SocketAddr, rtt_ms: u64) -> Self {
        Self::spawn(upstream, Link::uplink(1000, rtt_ms, 100), 1)
    }

    #[cfg_attr(feature = "phone", allow(dead_code))]
    pub(crate) fn set_rtt(&self, rtt_ms: u64) {
        self.set(Link::uplink(1000, rtt_ms, 100));
    }

    fn set(&self, link: Link) {
        *self.link.lock().unwrap() = link;
    }
}

fn loopback_socket(connect: Option<SocketAddr>) -> Arc<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
    let _ = socket.set_recv_buffer_size(8 << 20);
    let _ = socket.set_send_buffer_size(8 << 20);
    socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into()).unwrap();
    if let Some(upstream) = connect {
        socket.connect(&upstream.into()).unwrap();
    }
    socket.set_nonblocking(true).unwrap();
    Arc::new(UdpSocket::from_std(socket.into()).unwrap())
}

/// One direction: a FIFO that sends at the link rate and drops what does not fit its buffer, then the delay. It counts
/// the bytes that it carries in `bytes`. `random` gives the losses and the jitter.
async fn shape(
    from: Arc<UdpSocket>,
    to: Arc<UdpSocket>,
    client: Arc<Mutex<Option<SocketAddr>>>,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    up: bool,
    bytes: Arc<AtomicU64>,
    mut random: StdRng,
) {
    let mut queue = VecDeque::<(Instant, Vec<u8>)>::new();
    let start = Instant::now();
    let (mut next_free, mut last_due) = (start, start);
    let mut buffer = vec![0u8; 65536];
    loop {
        let due = queue.front().map(|(at, _)| *at);
        select! {
            received = from.recv_from(&mut buffer) => {
                let Ok((len, sender)) = received else { continue };
                if up {
                    *client.lock().unwrap() = Some(sender);
                }
                let dir = if up { link.lock().unwrap().up } else { link.lock().unwrap().down };
                let now = Instant::now();
                next_free = next_free.max(now);
                if len > dir.max_datagram
                    || random.gen_range(0..1000) < dir.loss_permille || next_free - now > Duration::from_millis(dir.buffer_ms) {
                    drops.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                // The rate at the moment when the link starts to send this datagram.
                let mut mbit = dir.mbit;
                if let Some(dip) = dir.dip {
                    let since_dip = (next_free - start).as_millis() as u64 % dip.every_ms;
                    if since_dip < dip.for_ms && dip.percent == 0 {
                        next_free += Duration::from_millis(dip.for_ms - since_dip);
                    } else if since_dip < dip.for_ms {
                        mbit = (mbit * dip.percent / 100).max(1);
                    }
                }
                next_free += Duration::from_nanos(len as u64 * 8_000 / mbit);
                bytes.fetch_add(len as u64, Ordering::Relaxed);
                let jitter = Duration::from_micros(random.gen_range(0..=dir.jitter_ms * 1000));
                last_due = last_due.max(next_free + Duration::from_millis(dir.delay_ms) + jitter);
                queue.push_back((last_due, buffer[..len].to_vec()));
            }
            () = sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                let now = Instant::now();
                while queue.front().is_some_and(|(at, _)| *at <= now)
                    && let Some((_, datagram)) = queue.pop_front()
                {
                    let _ = match (up, *client.lock().unwrap()) {
                        (true, _) => to.try_send(&datagram),
                        (false, Some(client)) => to.try_send_to(&datagram, client),
                        (false, None) => Ok(0),
                    };
                }
            }
        }
    }
}

fn echo(id: u16, seq: u16, size: usize) -> Vec<u8> {
    let builder = PacketBuilder::ipv4(CLIENT_TUNNEL_IP.octets(), EXIT_TUNNEL_IP.octets(), 64).icmpv4_echo_request(id, seq);
    let payload = vec![0u8; size - builder.size(0)];
    let mut packet = Vec::with_capacity(size);
    builder.write(&mut packet, &payload).unwrap();
    packet
}

/// A 64-byte echo request that the exit answers with 1280 bytes.
fn download_request(id: u16, seq: u16) -> Vec<u8> {
    marked_echo(id, seq, 64, DOWNLOAD_MARKER)
}

/// An echo request whose payload starts with `marker`, which tells the test exit how to answer.
fn marked_echo(id: u16, seq: u16, size: usize, marker: &[u8]) -> Vec<u8> {
    let builder = PacketBuilder::ipv4(CLIENT_TUNNEL_IP.octets(), EXIT_TUNNEL_IP.octets(), 64).icmpv4_echo_request(id, seq);
    let mut payload = vec![0u8; size - builder.size(0)];
    payload[..marker.len()].copy_from_slice(marker);
    let mut packet = Vec::with_capacity(size);
    builder.write(&mut packet, &payload).unwrap();
    packet
}

/// The id and the sequence number of an echo reply (IPv4 without options, ICMP type 0).
fn reply_id_seq(packet: &[u8]) -> Option<(u16, u16)> {
    (packet.len() >= 28 && packet[0] == 0x45 && packet[20] == 0)
        .then(|| (u16::from_be_bytes([packet[24], packet[25]]), u16::from_be_bytes([packet[26], packet[27]])))
}

/// A Reno flow over ICMP echo: the reply is the ACK. The tunnel keeps the order, so a reply after a request without
/// reply means a loss.
struct Flow {
    id: u16,
    /// Small requests and 1280-byte replies, instead of 1280-byte requests and short replies.
    download: bool,
    next: u64,
    cwnd: f64,
    ssthresh: f64,
    /// Requests without a reply: number and send time.
    open: VecDeque<(u64, Instant)>,
    recovery_end: u64,
    srtt: Option<Duration>,
    acked: u64,
    losses: u64,
    /// The kernel told the flow to wait (`utun.rs`).
    held: bool,
}

impl Flow {
    fn new(id: u16, download: bool) -> Self {
        let open = VecDeque::new();
        Self {
            id,
            download,
            next: 0,
            cwnd: 10.0,
            ssthresh: f64::MAX,
            open,
            recovery_end: 0,
            srtt: None,
            acked: 0,
            losses: 0,
            held: false,
        }
    }

    /// Whether the kernel holds the flow now. The start of this counts as a loss for the window, but no packet is lost
    /// (`inp_fc_throttle_tcp` in XNU).
    fn set_held(&mut self, held: bool) {
        if held && !self.held && self.next >= self.recovery_end {
            self.back_off();
        }
        self.held = held;
    }

    fn back_off(&mut self) {
        self.ssthresh = (self.cwnd / 2.0).max(2.0);
        self.cwnd = self.ssthresh;
        self.recovery_end = self.next;
    }

    fn on_reply(&mut self, seq: u16, now: Instant) {
        let Some(position) = self.open.iter().position(|(n, _)| *n as u16 == seq) else {
            return;
        };
        let (n, sent) = self.open[position];
        self.open.drain(..=position);
        self.acked += 1;
        let rtt = now - sent;
        self.srtt = Some(self.srtt.map_or(rtt, |srtt| (srtt * 7 + rtt) / 8));
        if n < self.recovery_end {
            return;
        }
        if position > 0 {
            self.losses += position as u64;
            self.back_off();
        } else if self.cwnd < self.ssthresh {
            self.cwnd += 1.0;
        } else {
            self.cwnd += 1.0 / self.cwnd;
        }
    }

    fn check_timeout(&mut self, now: Instant) {
        let rto = self
            .srtt
            .map_or(Duration::from_secs(1), |srtt| (srtt * 3).max(Duration::from_millis(200)));
        if self.open.front().is_some_and(|(_, sent)| now - *sent > rto) {
            self.losses += self.open.len() as u64;
            self.open.clear();
            self.ssthresh = (self.cwnd / 2.0).max(2.0);
            self.cwnd = 1.0;
            self.recovery_end = self.next;
        }
    }

    fn fill(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        while !self.held && (self.open.len() as f64) < self.cwnd.min(30_000.0) {
            out.push(match self.download {
                true => download_request(self.id, self.next as u16),
                false => marked_echo(self.id, self.next as u16, PACKET_SIZE, UPLOAD_MARKER),
            });
            self.open.push_back((self.next, now));
            self.next += 1;
        }
    }
}

struct Phase {
    label: &'static str,
    secs: u64,
    link: Link,
    flows: usize,
    /// Keep the flows of the phase before (the same number), instead of new ones.
    keep: bool,
    /// Download flows that run at the same time as the `flows` of an upload.
    downloads: usize,
}

impl Phase {
    /// The queue of these downloads makes the RTT of the upload longer, and their ACKs share its uplink.
    const fn with_downloads(mut self, downloads: usize) -> Self {
        self.downloads = downloads;
        self
    }
}

/// How a run sends: padding, the ping gap (none: no pings), downloads instead of uploads.
#[derive(Clone, Copy)]
struct Opts {
    padding: bool,
    ping_gap: Option<Duration>,
    download: bool,
    /// A stream from the exit that needs almost no packet from the client, as a video that is only received: one small
    /// request each gap asks for this number of full-size packets.
    stream: Option<(u16, Duration)>,
    /// A stand-in for the utun of macOS between the apps and the tunnel, whose reader has backpressure or not. The client
    /// then runs on one worker thread, as in the Mac daemon.
    utun: Option<bool>,
}

const STEALTH: Opts = Opts { padding: true, ping_gap: Some(PING_GAP), download: false, stream: None, utun: None };

/// Runs the phases on one tunnel in Stealth mode with padding, and prints one line for each phase.
async fn run(name: &str, phases: &[Phase]) {
    run_with(name, STEALTH, phases).await;
}

async fn run_with(name: &str, mut opts: Opts, phases: &[Phase]) {
    // `LAB_UTUN=1`: each scenario as in the Mac daemon, behind the stand-in for the utun and with backpressure.
    if opts.utun.is_none() && env_number("LAB_UTUN") == Some(1) {
        opts.utun = Some(true);
    }
    let mut runs = Vec::new();
    for run in 0..repeats(1) {
        runs.push(run_once(name, opts, phases, run).await);
    }
    if runs.len() > 1 {
        println!("\n{name}: median [min .. max] of {} runs", runs.len());
        for (index, phase) in phases.iter().enumerate() {
            print_summary(phase.label, &runs.iter().map(|run| &run[index]).collect::<Vec<_>>());
        }
    }
}

/// One run of the phases. Returns the numbers of each phase.
async fn run_once(name: &str, opts: Opts, phases: &[Phase], run: usize) -> Vec<Metrics> {
    let frame_padding = opts.padding;
    let relay = TestRelay::spawn();
    let seed = env_number("LAB_SEED").unwrap_or(1) + run as u64;
    let path = ShapedPath::spawn(relay.addr, phases[0].link, seed);
    let one_worker = opts
        .utun
        .map(|_| Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap());
    let client = one_worker.as_ref().map_or_else(Handle::current, |runtime| runtime.handle().clone());
    let (addr, cert, key, exit_key) = (path.addr, relay.cert.clone(), relay.client_secret_key(), relay.exit_public_key);
    let connect = async move {
        let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap();
        let tuning = QuicTuning { frame_padding, mtu: MtuPolicy::Floor, ack_frequency: ack_frequency_enabled() };
        let handshaking = QuicWgConnHandshaking::start_quic("lab".into(), &endpoint, addr, cert, DEFAULT_RELAY_SNI, tuning)
            .await
            .unwrap();
        let conn = QuicWgConn::connect(handshaking, key, exit_key, CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, Uuid::new_v4());
        Arc::new(conn.await.unwrap())
    };
    let conn = client.spawn(connect).await.unwrap();
    let sender = QuicWgConnPacketSender::new(Some(&conn));
    let utun = opts.utun.map(|backpressure| {
        let utun = Arc::new(utun::Utun::default());
        client.spawn(utun.clone().forward(sender.clone(), backpressure));
        utun
    });
    let (replies, mut received) = mpsc::unbounded_channel::<Vec<Bytes>>();
    let receiver_conn = conn.clone();
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let receiver_ended = ended.clone();
    let receiver = async move {
        let error = receiver_conn.forward_to(|packets| drop(replies.send(std::mem::take(packets)))).await;
        println!("  tunnel ended: {error:?}");
        receiver_ended.store(true, Ordering::Relaxed);
    };
    let _receiver = AbortOnDrop::from(client.spawn(receiver));

    println!("\n{name}");
    println!(
        "  phase                       | Mbit/s | link up | down | ping p50 / p95 / max ms | lost pings | app losses | link drops | QUIC lost | datagrams | UDP tx | cwnd KB"
    );
    let mut flows = Vec::new();
    let mut results = Vec::new();
    let (mut ping_seq, mut open_pings) = (0u16, VecDeque::<(u16, Instant)>::new());
    // The stream: the last sequence number of each burst that is not complete, and when its request went out.
    let (mut stream_seq, mut open_bursts) = (0u16, VecDeque::<(u16, Instant)>::new());
    for (index, phase) in phases.iter().enumerate() {
        path.set(phase.link);
        if !phase.keep {
            flows = (0..phase.flows + phase.downloads)
                .map(|flow| Flow::new(u16::try_from(index * 16 + flow + 1).unwrap(), opts.download || flow >= phase.flows))
                .collect();
        }
        let acked = |flows: &[Flow], download: bool| flows.iter().filter(|flow| flow.download == download).map(|flow| flow.acked).sum::<u64>();
        let acked_before = [opts.download, !opts.download].map(|download| acked(&flows, download));
        let losses_before: u64 = flows.iter().map(|flow| flow.losses).sum();
        let (stats_before, drops_before) = (conn.quic_stats().unwrap(), path.drops.load(Ordering::Relaxed));
        let up_bytes_before = path.up_bytes.load(Ordering::Relaxed);
        let down_bytes_before = path.down_bytes.load(Ordering::Relaxed);
        let (mut pings, mut lost_pings) = (Vec::new(), 0usize);
        let (mut stream_packets, mut burst_times, mut lost_bursts) = (0u64, Vec::new(), 0usize);
        let start = Instant::now();
        let mut next_burst = start;
        let end = start + Duration::from_secs(phase.secs);
        let (mut next_ping, mut tick, mut out) = (start, interval(Duration::from_millis(1)), Vec::new());
        while Instant::now() < end {
            select! {
                Some(batch) = received.recv() => {
                    let now = Instant::now();
                    for (id, seq) in batch.iter().filter_map(|packet| reply_id_seq(packet)) {
                        if id == PING_ID {
                            if let Some(position) = open_pings.iter().position(|(open, _)| *open == seq) {
                                lost_pings += position;
                                pings.push(now - open_pings[position].1);
                                open_pings.drain(..=position);
                            }
                        } else if id == STREAM_ID {
                            stream_packets += 1;
                            if let Some(position) = open_bursts.iter().position(|(last, _)| *last == seq) {
                                lost_bursts += position;
                                burst_times.push(now - open_bursts[position].1);
                                open_bursts.drain(..=position);
                            }
                        } else if let Some(flow) = flows.iter_mut().find(|flow| flow.id == id) {
                            flow.on_reply(seq, now);
                        }
                    }
                }
                _ = tick.tick() => {}
                Some(()) = async { utun.as_ref()?.released().await; Some(()) } => {}
            }
            let now = Instant::now();
            for flow in &mut flows {
                flow.set_held(utun.as_ref().is_some_and(|utun| utun.holds(flow.id)));
                flow.check_timeout(now);
                flow.fill(now, &mut out);
            }
            if let Some(ping_gap) = opts.ping_gap
                && now >= next_ping
            {
                out.push(echo(PING_ID, ping_seq, 64));
                open_pings.push_back((ping_seq, now));
                ping_seq = ping_seq.wrapping_add(1);
                next_ping += ping_gap;
            }
            if let Some((packets, gap)) = opts.stream
                && now >= next_burst
            {
                out.push(marked_echo(STREAM_ID, stream_seq, 64, &[BURST_MARKER, &packets.to_be_bytes()].concat()));
                stream_seq = stream_seq.wrapping_add(packets);
                open_bursts.push_back((stream_seq.wrapping_sub(1), now));
                next_burst += gap;
            }
            if let Some(utun) = &utun {
                out.drain(..).for_each(|packet| utun.write(packet));
            } else if !out.is_empty() {
                sender.send(out.iter().map(Vec::as_slice));
                out.clear();
            }
        }
        let stats = conn.quic_stats().unwrap();
        let [acked, other_acked] =
            [(opts.download, acked_before[0]), (!opts.download, acked_before[1])].map(|(download, before)| acked(&flows, download) - before);
        let losses = flows.iter().map(|flow| flow.losses).sum::<u64>() - losses_before;
        pings.sort();
        let ms = |quantile: f64| {
            let index = ((pings.len() as f64 - 1.0) * quantile).round() as usize;
            pings.get(index).map_or(f64::NAN, |rtt| rtt.as_secs_f64() * 1000.0)
        };
        let secs = phase.secs as f64;
        let mbit = |bytes: u64| (bytes * 8) as f64 / (secs * 1e6);
        let metrics: Metrics = vec![
            ("mbit", mbit(acked * PACKET_SIZE as u64)),
            ("link_up_mbit", mbit(path.up_bytes.load(Ordering::Relaxed) - up_bytes_before)),
            ("link_down_mbit", mbit(path.down_bytes.load(Ordering::Relaxed) - down_bytes_before)),
            ("ping_p50_ms", ms(0.5)),
            ("ping_p95_ms", ms(0.95)),
            ("ping_max_ms", ms(1.0)),
            ("lost_pings", lost_pings as f64),
            ("app_losses", losses as f64),
            ("link_drops", (path.drops.load(Ordering::Relaxed) - drops_before) as f64),
            ("quic_lost", (stats.path.lost_packets - stats_before.path.lost_packets) as f64),
            ("datagrams", (stats.frame_tx.datagram - stats_before.frame_tx.datagram) as f64),
            ("udp_tx", (stats.udp_tx.datagrams - stats_before.udp_tx.datagrams) as f64),
            ("cwnd_kb", (stats.path.cwnd / 1000) as f64),
            // 1: the tunnel failed in this phase or before it, so the numbers of the phase mean nothing.
            ("tunnel_ended", f64::from(u8::from(ended.load(Ordering::Relaxed)))),
        ];
        let mut metrics = metrics;
        if phase.downloads > 0 {
            metrics.push(("mbit_down", mbit(other_acked * PACKET_SIZE as u64)));
        }
        if opts.stream.is_some() {
            burst_times.sort();
            let burst_ms = |quantile: f64| {
                let index = ((burst_times.len() as f64 - 1.0) * quantile).round() as usize;
                burst_times.get(index).map_or(f64::NAN, |time| time.as_secs_f64() * 1000.0)
            };
            // The time from the request to the last packet of its burst: the path, plus the time that the relay needs
            // to send the burst.
            metrics.extend([
                ("stream_mbit", mbit(stream_packets * PACKET_SIZE as u64)),
                ("burst_p50_ms", burst_ms(0.5)),
                ("burst_p95_ms", burst_ms(0.95)),
                ("lost_bursts", (lost_bursts + open_bursts.len()) as f64),
            ]);
        }
        let value = |index: usize| metrics[index].1;
        println!(
            "  {:<27} | {:>6.1} | {:>7.1} | {:>5.1} | {:>6.0} / {:>5.0} / {:>5.0}     | {:>10} | {:>10} | {:>10} | {:>9} | {:>9} | {:>6} | {:>7}",
            phase.label,
            value(0),
            value(1),
            value(2),
            value(3),
            value(4),
            value(5),
            value(6),
            value(7),
            value(8),
            value(9),
            value(10),
            value(11),
            value(12),
        );
        print_metrics(name, phase.label, run, &metrics);
        results.push(metrics);
    }
    if let Some(runtime) = one_worker {
        // A runtime must not drop inside another one.
        runtime.shutdown_background();
    }
    results
}

const fn phase(label: &'static str, secs: u64, link: Link, flows: usize, keep: bool) -> Phase {
    Phase { label, secs, link, flows, keep, downloads: 0 }
}

/// A slow uplink, as on mobile data: the case of the ping during an upload (review 2026-11-30, F3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 50 s"]
async fn lab_slow_uplink() {
    let link = Link::uplink(10, 40, 500);
    run(
        "10 Mbit/s up, RTT 40 ms, buffer 500 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("1 flow, first 5 s", 5, link, 1, false),
            phase("1 flow, next 15 s", 15, link, 1, true),
            phase("idle", 3, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ],
    )
    .await;
}

/// Fast Wi-Fi and a near relay: the throughput must not fall.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 25 s"]
async fn lab_fast() {
    let link = Link::uplink(300, 20, 50);
    run(
        "300 Mbit/s up, RTT 20 ms, buffer 50 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ],
    )
    .await;
}

/// The link of the Mac on its home Wi-Fi: about 400 Mbit/s up, a near relay (idle ping 11 ms) and a deep buffer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 35 s"]
async fn lab_mac() {
    let link = Link::uplink(400, 11, 80);
    run(
        "400 Mbit/s up, RTT 11 ms, buffer 80 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 10 s", 10, link, 4, true),
            phase("idle", 1, link, 0, false),
            phase("1 flow, 10 s", 10, link, 1, false),
        ],
    )
    .await;
}

/// An upload, then a large download at the same time. The download fills the buffer of the downlink, so the RTT of the
/// upload grows without a queue on the uplink: a limit of the window by delay must not make the upload slower then.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 30 s"]
async fn lab_upload_with_download() {
    let mut link = Link::uplink(100, 11, 80);
    link.down = Dir { mbit: 200, buffer_ms: 60, ..link.down };
    run(
        "100 Mbit/s up, 200 Mbit/s down, RTT 11 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 uploads", 8, link, 4, false),
            phase("4 uploads and 4 downloads", 18, link, 4, false).with_downloads(4),
        ],
    )
    .await;
}

/// A far relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 30 s"]
async fn lab_far() {
    let link = Link::uplink(100, 120, 120);
    run(
        "100 Mbit/s up, RTT 120 ms, buffer 120 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 10 s", 10, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ],
    )
    .await;
}

/// A move from fast Wi-Fi to slow mobile data on the same connection (P45 review, finding 3).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 40 s"]
async fn lab_handover() {
    let (wifi, mobile) = (Link::uplink(300, 10, 50), Link::uplink(20, 60, 300));
    run(
        "300 Mbit/s, RTT 10 ms, then 20 Mbit/s, RTT 60 ms, buffer 300 ms",
        &[
            phase("idle on Wi-Fi", 2, wifi, 0, false),
            phase("4 flows on Wi-Fi", 8, wifi, 4, false),
            phase("4 flows, mobile first 10 s", 10, mobile, 4, true),
            phase("4 flows, mobile next 20 s", 20, mobile, 4, true),
        ],
    )
    .await;
}

/// Random loss of 1 % and 5 %, as on a bad radio link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 55 s"]
async fn lab_loss() {
    let link = Link::uplink(50, 40, 100);
    run(
        "50 Mbit/s up, RTT 40 ms, buffer 100 ms, random loss",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, no loss", 10, link, 4, false),
            phase("4 flows, 1 % loss", 15, link.loss(10), 4, true),
            phase("4 flows, 5 % loss", 15, link.loss(50), 4, true),
            // New flows: without the long windows that the flows bring from the phase without loss.
            phase("4 new flows, 1 % loss", 10, link.loss(10), 4, false),
        ],
    )
    .await;
}

/// Up to 30 ms of extra delay on each packet, as on LTE.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 35 s"]
async fn lab_jitter() {
    let link = Link::uplink(30, 50, 200);
    run(
        "30 Mbit/s up, RTT 50 ms, buffer 200 ms, jitter",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, no jitter", 10, link, 4, false),
            phase("idle, 30 ms jitter", 3, link.jitter(30), 0, false),
            phase("4 flows, 30 ms jitter", 20, link.jitter(30), 4, false),
        ],
    )
    .await;
}

/// Outages of 2, 5 and 12 s during an upload, as in a tunnel or a lift.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 60 s"]
async fn lab_outage() {
    let link = Link::uplink(20, 40, 200);
    run(
        "20 Mbit/s up, RTT 40 ms, buffer 200 ms, outages",
        &[
            phase("4 flows", 8, link, 4, false),
            phase("outage 2 s", 2, link.outage(), 4, true),
            phase("4 flows after 2 s outage", 10, link, 4, true),
            phase("outage 5 s", 5, link.outage(), 4, true),
            phase("4 flows after 5 s outage", 10, link, 4, true),
            phase("outage 12 s", 12, link.outage(), 4, true),
            phase("4 flows after 12 s outage", 10, link, 4, true),
        ],
    )
    .await;
}

/// A link whose rate falls for a moment again and again, as Wi-Fi with other stations, behind the utun of the Mac. The limit
/// of the window by delay must not take such a dip for a path that changed (`bbr/delay_cap.rs`): the ping during the upload
/// must stay near the one without dips. `LAB_CASES` is a part of the names of the cases that run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 2 min"]
async fn lab_dips() {
    for (name, link) in [
        ("50 Mbit/s up, RTT 10 ms, buffer 300 ms, dips of the rate", Link::uplink(50, 10, 300)),
        ("300 Mbit/s up, RTT 11 ms, buffer 80 ms, dips of the rate", Link::uplink(300, 11, 80)),
    ] {
        if !name.contains(&std::env::var("LAB_CASES").unwrap_or_default()) {
            continue;
        }
        run_with(
            name,
            Opts { utun: Some(true), ..STEALTH },
            &[
                phase("idle", 2, link, 0, false),
                phase("4 flows, no dip", 10, link, 4, false),
                phase("4 flows, a stop of 40 ms each 1 s", 15, link.dips(1000, 40, 0), 4, true),
                phase("4 flows, 60 ms at 40 % each 0.5 s", 15, link.dips(500, 60, 40), 4, true),
                phase("4 flows, no dip again", 10, link, 4, true),
            ],
        )
        .await;
    }
}

/// A shallow buffer of 10 ms, as on some fibre and cable links.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 25 s"]
async fn lab_shallow_buffer() {
    let link = Link::uplink(50, 30, 10);
    run(
        "50 Mbit/s up, RTT 30 ms, buffer 10 ms",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ],
    )
    .await;
}

/// A very slow link with a long RTT, as on 2G or a satellite link.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 35 s"]
async fn lab_very_slow() {
    let link = Link::uplink(1, 300, 1000);
    run_with(
        "1 Mbit/s up, RTT 300 ms, buffer 1 s, a ping each 250 ms",
        Opts { ping_gap: Some(Duration::from_millis(250)), ..STEALTH },
        &[
            phase("idle", 3, link, 0, false),
            phase("1 flow, first 10 s", 10, link, 1, false),
            phase("1 flow, next 20 s", 20, link, 1, true),
        ],
    )
    .await;
}

/// Very slow uplinks behind the utun of the Mac, as a hotel network or a phone as the modem: the limit of the window by
/// delay must keep the ping short there too (Ombra patch P63), also after a move to a slower and longer path and with
/// jitter.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 75 s"]
async fn lab_slow_mac() {
    let (slow, slower) = (Link::uplink(3, 60, 500), Link::uplink(1, 150, 1000));
    run_with(
        "3 Mbit/s up, RTT 60 ms, then 1 Mbit/s, RTT 150 ms, then 3 Mbit/s with jitter, a ping each 100 ms",
        Opts { ping_gap: Some(Duration::from_millis(100)), utun: Some(true), ..STEALTH },
        &[
            phase("idle", 2, slow, 0, false),
            phase("4 flows, first 5 s", 5, slow, 4, false),
            phase("4 flows, next 15 s", 15, slow, 4, true),
            phase("1 Mbit/s, first 10 s", 10, slower, 4, true),
            phase("1 Mbit/s, next 15 s", 15, slower, 4, true),
            phase("3 Mbit/s, first 10 s", 10, slow, 4, true),
            phase("3 Mbit/s, 30 ms jitter", 15, slow.jitter(30), 4, true),
        ],
    )
    .await;
}

/// An upload over 2.5 min: WireGuard makes new keys after 2 min, during the upload.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 155 s"]
async fn lab_rekey() {
    let link = Link::uplink(20, 30, 100);
    let mut phases = vec![phase("idle", 2, link, 0, false), phase("4 flows, 0 to 10 s", 10, link, 4, false)];
    let labels = [
        "10 to 30 s",
        "30 to 50 s",
        "50 to 70 s",
        "70 to 90 s",
        "90 to 110 s",
        "110 to 130 s",
        "130 to 150 s",
    ];
    phases.extend(labels.iter().map(|label| phase(label, 20, link, 4, true)));
    run("20 Mbit/s up, RTT 30 ms, buffer 100 ms, 2.5 min", &phases).await;
}

/// The traffic of an idle tunnel, for the battery: the UDP datagrams in 60 s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 135 s"]
async fn lab_idle() {
    let link = Link::uplink(50, 30, 100);
    run_with(
        "idle tunnel, no pings",
        Opts { ping_gap: None, ..STEALTH },
        &[
            phase("1 flow", 5, link, 1, false),
            phase("idle 0 to 10 s", 10, link, 0, false),
            phase("idle 10 to 20 s", 10, link, 0, false),
            phase("idle 20 to 40 s", 20, link, 0, false),
            phase("idle 40 to 70 s", 30, link, 0, false),
            phase("idle 70 to 130 s", 60, link, 0, false),
        ],
    )
    .await;
}

/// The slow uplink without padding: guard 2 still sends large probes there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 45 s"]
async fn lab_slow_uplink_without_padding() {
    let link = Link::uplink(10, 40, 500);
    run_with(
        "no padding: 10 Mbit/s up, RTT 40 ms, buffer 500 ms",
        Opts { padding: false, ..STEALTH },
        &[
            phase("idle", 2, link, 0, false),
            phase("1 flow, first 5 s", 5, link, 1, false),
            phase("1 flow, next 15 s", 15, link, 1, true),
            phase("idle", 3, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ],
    )
    .await;
}

/// Downloads with and without padding: the uplink carries the ACKs, and with padding each ACK packet is full size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 45 s"]
async fn lab_download() {
    let link = Link::downlink(100, 30, 100);
    for padding in [true, false] {
        let name = if padding {
            "download with padding: 100 Mbit/s down, RTT 30 ms"
        } else {
            "download without padding"
        };
        let phases = [
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ];
        run_with(name, Opts { padding, download: true, ..STEALTH }, &phases).await;
    }
}

/// A download on a link with a slow uplink, as on mobile data: with padding, the inner TCP ACKs fill the uplink.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 45 s"]
async fn lab_download_slow_uplink() {
    let mut link = Link::downlink(100, 40, 100);
    link.up = Dir { mbit: 10, buffer_ms: 200, ..link.up };
    for padding in [true, false] {
        let name = if padding {
            "download with padding: 100 Mbit/s down, 10 Mbit/s up"
        } else {
            "download without padding"
        };
        let phases = [
            phase("idle", 2, link, 0, false),
            phase("4 flows, first 5 s", 5, link, 4, false),
            phase("4 flows, next 15 s", 15, link, 4, true),
        ];
        run_with(name, Opts { padding, download: true, ..STEALTH }, &phases).await;
    }
}

/// A stream from the exit that needs almost no packet from the client: 2 and then 10 Mbit/s in bursts each 100 ms,
/// with no ping. The client then sends its QUIC ACKs alone, so the stream shows what the relay does with the ACK
/// policy of the client (quinn-proto patch Q2). The last case is a call: one packet each 20 ms in each direction, so
/// each ACK can go with the next packet of the client, and `udp_tx` must not be more than one packet for each
/// request. `LAB_RELAY_BBR=1` gives the relay quinn's BBR.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 50 s"]
async fn lab_one_way_stream() {
    let link = Link::downlink(50, 20, 100);
    for (packets, gap_ms, name) in [
        (20, 100, "one-way stream, 2 Mbit/s: 50 Mbit/s down, RTT 20 ms"),
        (100, 100, "one-way stream, 10 Mbit/s"),
        (1, 20, "call: one packet each 20 ms"),
    ] {
        let opts = Opts { ping_gap: None, stream: Some((packets, Duration::from_millis(gap_ms))), ..STEALTH };
        run_with(
            name,
            opts,
            &[phase("first 5 s", 5, link, 0, false), phase("next 10 s", 10, link, 0, false)],
        )
        .await;
    }
}

/// A path that starts to drop full-size datagrams: without padding, guard 2 must end the tunnel (`LargePacketsLost`);
/// with padding all packets are full size, so the liveness check must end it (`TunnelDead`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 90 s"]
async fn lab_mtu_black_hole() {
    let link = Link::uplink(20, 40, 100);
    for padding in [false, true] {
        let name = if padding {
            "MTU black hole with padding"
        } else {
            "MTU black hole without padding"
        };
        let phases = [
            phase("4 flows", 5, link, 4, false),
            phase("1300-byte limit", 40, link.max_datagram(1300), 4, true),
        ];
        run_with(name, Opts { padding, ..STEALTH }, &phases).await;
    }
}

/// Where the packets of an upload wait on macOS: in the send queue of quinn, or in the kernel in front of the utun (Ombra
/// patch P60). `LAB_SECS` is the length of the last phase, `LAB_CASES` a part of the names of the cases that run, and
/// `LAB_PENDING` a fixed number of packets in the socket of the utun (`lab/utun.rs`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "speed lab, about 2 min"]
async fn lab_utun() {
    let secs = env_number("LAB_SECS").unwrap_or(5);
    for (name, link) in [
        ("300 Mbit/s up, RTT 11 ms, buffer 50 ms", Link::uplink(300, 11, 50)),
        ("400 Mbit/s up, RTT 11 ms, buffer 10 ms", Link::uplink(400, 11, 10)),
        ("50 Mbit/s up, RTT 20 ms, buffer 100 ms", Link::uplink(50, 20, 100)),
        ("10 Mbit/s up, RTT 40 ms, buffer 500 ms", Link::uplink(10, 40, 500)),
    ] {
        for flows in [1, 4] {
            for backpressure in [false, true] {
                let name = format!("{name}, {flows} flows, backpressure {backpressure}");
                if !name.contains(&std::env::var("LAB_CASES").unwrap_or_default()) {
                    continue;
                }
                let phases = [
                    phase("idle", 1, link, 0, false),
                    phase("first 2 s", 2, link, flows, false),
                    phase("then", secs, link, flows, true),
                ];
                run_with(&name, Opts { utun: Some(backpressure), ..STEALTH }, &phases).await;
            }
        }
    }
}
