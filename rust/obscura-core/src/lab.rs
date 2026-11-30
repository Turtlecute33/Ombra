//! Speed lab: the Stealth path without network noise. Run it on the Mac, in `rust/obscura-core`:
//! `cargo test --release --locked --offline --lib lab:: -- --ignored --nocapture --test-threads=1`
//!
//! The client code of a Stealth tunnel (QUIC with padding, the BBR copy, WireGuard) talks to the test relay through a
//! link emulator in the same process: a rate, a one-way delay and a drop-tail buffer for each direction. Each run gets
//! the same link, so a change of the congestion control shows without the noise of a real network. The apps are Reno
//! flows over ICMP echo (the exit answers an upload request with a short reply, as the ACK of a TCP upload, and a
//! download request with 1280 bytes): as the TCP flows of apps, they fill the tunnel until they lose packets. A ping each 20 ms gives the RTT under load. Not measured: the CPU and the radio of a phone, a real relay.

use std::collections::VecDeque;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use etherparse::PacketBuilder;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::UdpSocket;
use tokio::select;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant, interval, sleep_until};
use uuid::Uuid;

use crate::constants::DEFAULT_RELAY_SNI;
use crate::net::{new_quic, new_udp};
use crate::quic_tuning::{MtuPolicy, QuicTuning, ack_frequency_enabled};
use crate::quicwg::{QuicWgConn, QuicWgConnHandshaking, QuicWgConnPacketSender, TUNNEL_MTU};
use crate::test_relay::{CLIENT_TUNNEL_IP, DOWNLOAD_MARKER, EXIT_TUNNEL_IP, TestRelay, UPLOAD_MARKER};
use crate::tokio::AbortOnDrop;

const PING_ID: u16 = 0xffff;
const PING_GAP: Duration = Duration::from_millis(20);
const PACKET_SIZE: usize = TUNNEL_MTU as usize;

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
            up: Dir { mbit, delay_ms: half, buffer_ms, loss_permille: 0, jitter_ms: 0, max_datagram: usize::MAX },
            down: Dir {
                mbit: 2000,
                delay_ms: rtt_ms - half,
                buffer_ms: 100,
                loss_permille: 0,
                jitter_ms: 0,
                max_datagram: usize::MAX,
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
struct ShapedPath {
    addr: SocketAddr,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    /// Bytes that the uplink and the downlink carried.
    up_bytes: Arc<AtomicU64>,
    down_bytes: Arc<AtomicU64>,
    _tasks: [AbortOnDrop; 2],
}

impl ShapedPath {
    fn spawn(upstream: SocketAddr, link: Link) -> Self {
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
        );
        let downlink = shape(
            relay_side,
            client_side,
            client,
            link.clone(),
            Arc::clone(&drops),
            false,
            Arc::clone(&down_bytes),
        );
        let tasks = [AbortOnDrop::spawn(uplink), AbortOnDrop::spawn(downlink)];
        Self { addr, link, drops, up_bytes, down_bytes, _tasks: tasks }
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
/// the bytes that it carries in `bytes`.
async fn shape(
    from: Arc<UdpSocket>,
    to: Arc<UdpSocket>,
    client: Arc<Mutex<Option<SocketAddr>>>,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    up: bool,
    bytes: Arc<AtomicU64>,
) {
    let mut queue = VecDeque::<(Instant, Vec<u8>)>::new();
    let (mut next_free, mut last_due) = (Instant::now(), Instant::now());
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
                    || rand::random::<u32>() % 1000 < dir.loss_permille || next_free - now > Duration::from_millis(dir.buffer_ms) {
                    drops.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                next_free += Duration::from_nanos(len as u64 * 8_000 / dir.mbit);
                bytes.fetch_add(len as u64, Ordering::Relaxed);
                let jitter = Duration::from_micros(rand::random::<u64>() % (dir.jitter_ms * 1000 + 1));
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
        }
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
            self.ssthresh = (self.cwnd / 2.0).max(2.0);
            self.cwnd = self.ssthresh;
            self.recovery_end = self.next;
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
        while (self.open.len() as f64) < self.cwnd.min(30_000.0) {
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
}

/// How a run sends: padding, the ping gap (none: no pings), downloads instead of uploads.
#[derive(Clone, Copy)]
struct Opts {
    padding: bool,
    ping_gap: Option<Duration>,
    download: bool,
}

const STEALTH: Opts = Opts { padding: true, ping_gap: Some(PING_GAP), download: false };

/// Runs the phases on one tunnel in Stealth mode with padding, and prints one line for each phase.
async fn run(name: &str, phases: &[Phase]) {
    run_with(name, STEALTH, phases).await;
}

async fn run_with(name: &str, opts: Opts, phases: &[Phase]) {
    let frame_padding = opts.padding;
    let relay = TestRelay::spawn();
    let path = ShapedPath::spawn(relay.addr, phases[0].link);
    let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap();
    let tuning = QuicTuning { frame_padding, mtu: MtuPolicy::Floor, ack_frequency: ack_frequency_enabled() };
    let handshaking = QuicWgConnHandshaking::start_quic("lab".into(), &endpoint, path.addr, relay.cert.clone(), DEFAULT_RELAY_SNI, tuning)
        .await
        .unwrap();
    let key = relay.client_secret_key();
    let conn = QuicWgConn::connect(handshaking, key, relay.exit_public_key, CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, Uuid::new_v4());
    let conn = Arc::new(conn.await.unwrap());
    let sender = QuicWgConnPacketSender::new(Some(&conn));
    let (replies, mut received) = mpsc::unbounded_channel::<Vec<Bytes>>();
    let receiver_conn = conn.clone();
    let _receiver = AbortOnDrop::spawn(async move {
        let error = receiver_conn.forward_to(|packets| drop(replies.send(std::mem::take(packets)))).await;
        println!("  tunnel ended: {error:?}");
    });

    println!("\n{name}");
    println!(
        "  phase                       | Mbit/s | link up | down | ping p50 / p95 / max ms | lost pings | app losses | link drops | QUIC lost | datagrams | UDP tx | cwnd KB"
    );
    let mut flows = Vec::new();
    let (mut ping_seq, mut open_pings) = (0u16, VecDeque::<(u16, Instant)>::new());
    for (index, phase) in phases.iter().enumerate() {
        path.set(phase.link);
        if !phase.keep {
            flows = (0..phase.flows)
                .map(|flow| Flow::new(u16::try_from(index * 16 + flow + 1).unwrap(), opts.download))
                .collect();
        }
        let acked_before: u64 = flows.iter().map(|flow| flow.acked).sum();
        let losses_before: u64 = flows.iter().map(|flow| flow.losses).sum();
        let (stats_before, drops_before) = (conn.quic_stats().unwrap(), path.drops.load(Ordering::Relaxed));
        let up_bytes_before = path.up_bytes.load(Ordering::Relaxed);
        let down_bytes_before = path.down_bytes.load(Ordering::Relaxed);
        let (mut pings, mut lost_pings) = (Vec::new(), 0usize);
        let start = Instant::now();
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
                        } else if let Some(flow) = flows.iter_mut().find(|flow| flow.id == id) {
                            flow.on_reply(seq, now);
                        }
                    }
                }
                _ = tick.tick() => {}
            }
            let now = Instant::now();
            for flow in &mut flows {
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
            if !out.is_empty() {
                sender.send(out.iter().map(Vec::as_slice));
                out.clear();
            }
        }
        let stats = conn.quic_stats().unwrap();
        let acked = flows.iter().map(|flow| flow.acked).sum::<u64>() - acked_before;
        let losses = flows.iter().map(|flow| flow.losses).sum::<u64>() - losses_before;
        pings.sort();
        let ms = |quantile: f64| {
            let index = ((pings.len() as f64 - 1.0) * quantile).round() as usize;
            pings.get(index).map_or(f64::NAN, |rtt| rtt.as_secs_f64() * 1000.0)
        };
        println!(
            "  {:<27} | {:>6.1} | {:>7.1} | {:>5.1} | {:>6.0} / {:>5.0} / {:>5.0}     | {:>10} | {:>10} | {:>10} | {:>9} | {:>9} | {:>6} | {:>7}",
            phase.label,
            (acked * PACKET_SIZE as u64 * 8) as f64 / (phase.secs as f64 * 1e6),
            ((path.up_bytes.load(Ordering::Relaxed) - up_bytes_before) * 8) as f64 / (phase.secs as f64 * 1e6),
            ((path.down_bytes.load(Ordering::Relaxed) - down_bytes_before) * 8) as f64 / (phase.secs as f64 * 1e6),
            ms(0.5),
            ms(0.95),
            ms(1.0),
            lost_pings,
            losses,
            path.drops.load(Ordering::Relaxed) - drops_before,
            stats.path.lost_packets - stats_before.path.lost_packets,
            stats.frame_tx.datagram - stats_before.frame_tx.datagram,
            stats.udp_tx.datagrams - stats_before.udp_tx.datagrams,
            stats.path.cwnd / 1000,
        );
    }
}

const fn phase(label: &'static str, secs: u64, link: Link, flows: usize, keep: bool) -> Phase {
    Phase { label, secs, link, flows, keep }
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
#[ignore = "speed lab, about 45 s"]
async fn lab_loss() {
    let link = Link::uplink(50, 40, 100);
    run(
        "50 Mbit/s up, RTT 40 ms, buffer 100 ms, random loss",
        &[
            phase("idle", 2, link, 0, false),
            phase("4 flows, no loss", 10, link, 4, false),
            phase("4 flows, 1 % loss", 15, link.loss(10), 4, true),
            phase("4 flows, 5 % loss", 15, link.loss(50), 4, true),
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
