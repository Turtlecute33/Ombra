//! Speed lab: the Stealth path without network noise. Run it on the Mac, in `rust/obscura-core`:
//! `cargo test --release --locked --offline --lib lab:: -- --ignored --nocapture --test-threads=1`
//!
//! The client code of a Stealth tunnel (QUIC with padding, the BBR copy, WireGuard) talks to the test relay through a
//! link emulator in the same process: a rate, a one-way delay and a drop-tail buffer for each direction. Each run gets
//! the same link, so a change of the congestion control shows without the noise of a real network. The apps are Reno
//! flows over ICMP echo (the exit answers each request with a short reply, as the ACK of a TCP upload): as the TCP
//! flows of apps, they fill the tunnel until they lose packets. A ping each 20 ms gives the RTT under load. Not measured: the CPU and the radio of a phone, a real relay.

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
use crate::test_relay::{CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, TestRelay};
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
}

#[derive(Clone, Copy, Debug)]
struct Link {
    up: Dir,
    down: Dir,
}

impl Link {
    /// An uplink of `mbit` with `rtt_ms`, a buffer of `buffer_ms`, and a fast downlink.
    const fn uplink(mbit: u64, rtt_ms: u64, buffer_ms: u64) -> Self {
        let half = rtt_ms / 2;
        Self {
            up: Dir { mbit, delay_ms: half, buffer_ms },
            down: Dir { mbit: 2000, delay_ms: rtt_ms - half, buffer_ms: 100 },
        }
    }
}

/// A UDP forwarder between the client and `upstream` that shapes each direction as its `Link` says.
struct ShapedPath {
    addr: SocketAddr,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    /// Bytes that the uplink carried.
    up_bytes: Arc<AtomicU64>,
    _tasks: [AbortOnDrop; 2],
}

impl ShapedPath {
    fn spawn(upstream: SocketAddr, link: Link) -> Self {
        let (client_side, relay_side) = (loopback_socket(None), loopback_socket(Some(upstream)));
        let addr = client_side.local_addr().unwrap();
        let link = Arc::new(Mutex::new(link));
        let client = Arc::new(Mutex::new(None));
        let (drops, up_bytes) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
        let uplink = shape(
            client_side.clone(),
            relay_side.clone(),
            client.clone(),
            link.clone(),
            drops.clone(),
            Some(up_bytes.clone()),
        );
        let downlink = shape(relay_side, client_side, client, link.clone(), drops.clone(), None);
        Self { addr, link, drops, up_bytes, _tasks: [AbortOnDrop::spawn(uplink), AbortOnDrop::spawn(downlink)] }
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

/// One direction: a FIFO that sends at the link rate and drops what does not fit its buffer, then the delay. The uplink
/// counts its bytes in `up_bytes`.
async fn shape(
    from: Arc<UdpSocket>,
    to: Arc<UdpSocket>,
    client: Arc<Mutex<Option<SocketAddr>>>,
    link: Arc<Mutex<Link>>,
    drops: Arc<AtomicU64>,
    up_bytes: Option<Arc<AtomicU64>>,
) {
    let up = up_bytes.is_some();
    let mut queue = VecDeque::<(Instant, Vec<u8>)>::new();
    let mut next_free = Instant::now();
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
                if next_free - now > Duration::from_millis(dir.buffer_ms) {
                    drops.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                next_free += Duration::from_nanos(len as u64 * 8_000 / dir.mbit);
                if let Some(up_bytes) = &up_bytes {
                    up_bytes.fetch_add(len as u64, Ordering::Relaxed);
                }
                queue.push_back((next_free + Duration::from_millis(dir.delay_ms), buffer[..len].to_vec()));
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

/// The id and the sequence number of an echo reply (IPv4 without options, ICMP type 0).
fn reply_id_seq(packet: &[u8]) -> Option<(u16, u16)> {
    (packet.len() >= 28 && packet[0] == 0x45 && packet[20] == 0)
        .then(|| (u16::from_be_bytes([packet[24], packet[25]]), u16::from_be_bytes([packet[26], packet[27]])))
}

/// A Reno flow over ICMP echo: the reply is the ACK. The tunnel keeps the order, so a reply after a request without
/// reply means a loss.
struct Flow {
    id: u16,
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
    fn new(id: u16) -> Self {
        let open = VecDeque::new();
        Self { id, next: 0, cwnd: 10.0, ssthresh: f64::MAX, open, recovery_end: 0, srtt: None, acked: 0, losses: 0 }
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
            out.push(echo(self.id, self.next as u16, PACKET_SIZE));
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

/// Runs the phases on one tunnel and prints one line for each phase.
async fn run(name: &str, phases: &[Phase]) {
    let relay = TestRelay::spawn();
    relay.short_echo_replies();
    let path = ShapedPath::spawn(relay.addr, phases[0].link);
    let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap();
    let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: ack_frequency_enabled() };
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
        "  phase                       | Mbit/s | link up | ping p50 / p95 / max ms | lost pings | app losses | link drops | QUIC lost | datagrams | cwnd KB"
    );
    let mut flows = Vec::new();
    let (mut ping_seq, mut open_pings) = (0u16, VecDeque::<(u16, Instant)>::new());
    for (index, phase) in phases.iter().enumerate() {
        path.set(phase.link);
        if !phase.keep {
            flows = (0..phase.flows)
                .map(|flow| Flow::new(u16::try_from(index * 16 + flow + 1).unwrap()))
                .collect();
        }
        let acked_before: u64 = flows.iter().map(|flow| flow.acked).sum();
        let losses_before: u64 = flows.iter().map(|flow| flow.losses).sum();
        let (stats_before, drops_before) = (conn.quic_stats().unwrap(), path.drops.load(Ordering::Relaxed));
        let up_bytes_before = path.up_bytes.load(Ordering::Relaxed);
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
            if now >= next_ping {
                out.push(echo(PING_ID, ping_seq, 64));
                open_pings.push_back((ping_seq, now));
                ping_seq = ping_seq.wrapping_add(1);
                next_ping += PING_GAP;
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
            "  {:<27} | {:>6.1} | {:>7.1} | {:>6.0} / {:>5.0} / {:>5.0}     | {:>10} | {:>10} | {:>10} | {:>9} | {:>9} | {:>7}",
            phase.label,
            (acked * PACKET_SIZE as u64 * 8) as f64 / (phase.secs as f64 * 1e6),
            ((path.up_bytes.load(Ordering::Relaxed) - up_bytes_before) * 8) as f64 / (phase.secs as f64 * 1e6),
            ms(0.5),
            ms(0.95),
            ms(1.0),
            lost_pings,
            losses,
            path.drops.load(Ordering::Relaxed) - drops_before,
            stats.path.lost_packets - stats_before.path.lost_packets,
            stats.frame_tx.datagram - stats_before.frame_tx.datagram,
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
