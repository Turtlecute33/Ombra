//! CPU lab: the CPU time of the Stealth data path for each GB, and the time of a small packet through the tunnel.
//!
//! The link lab (`lab.rs`) shows the behaviour on a slow link. Here there is no link: the client, the relay and the
//! exit talk on the loopback interface, so only the CPU is the limit. The client runs as on Android: one tokio
//! worker thread for the whole data path. On Android it also has the real TUN reader
//! task and writer thread (`android/tunnel.rs`), on a socket pair in place of the TUN. The relay and the apps have
//! their own threads, and the CPU time of the client thread is counted alone.
//!
//! The apps send as TCP does: one ACK for two full-size segments. A case has a window that grows until packets are
//! lost (the most that the CPU can carry) or a fixed rate (the CPU cost of a video stream), and a small echo request
//! each 20 ms for the delay.
//!
//! Mac: `scripts/lab.zsh run lab::bench::bench_padding`. Phone or emulator (Linux UDP with GSO and GRO, the real
//! CPU): `scripts/lab.zsh run -d lab::bench::bench_padding`. Two builds in turn: `scripts/lab.zsh ab`.
//! `LAB_REPEATS` (default 3), `LAB_SECS` (default 8) and `LAB_CASES` (a part of a case name) change the runs.
//! `LAB_PATH=11,300,500,60` puts the link emulator of `lab.rs` between the client and the relay: the round-trip time in
//! ms, the uplink and the downlink in Mbit/s, the buffer in ms. The loopback interface has almost no round-trip time, and
//! the ACK timer of quinn and the coalescer follow it. `LAB_BURST=n` sends n units at the same time at a fixed rate, as
//! a real download comes in bursts.
//! `LAB_RELAY=ip:port` with `LAB_RELAY_KEY` (64 hex digits) uses the relay and the exit of `rust/lab-relay` on another
//! machine, in place of those in this process: the packets then go through a real interface, for example Wi-Fi.
//! `scripts/lab.zsh` sets both with `-r`. The bytes of an upload are then those of the units with a reply, not those
//! that the exit counted, and `LAB_PATH` does not work: make the link on the router.
//! `LAB_IFACE=en0` (macOS) binds the socket of the client to that interface, as the Mac daemon does. Only a socket with
//! an interface gets a peer on the network (`connected-udp`). `scripts/lab.zsh` sets it with `-r`.
//! `LAB_ECN=1` keeps the ECN marks on the packets of the client (`quic_tuning.rs`, Ombra patch P66).
//! `LAB_SNDBUF=n` sets the send buffer of the client socket to n bytes (the kernel doubles the number), and
//! `LAB_REPLY_TIMEOUT_MS=n` is the time after which a unit without a reply is lost (default 250). Both are for a first
//! hop that is the limit, for example an interface with a rate limit of `tc`: the packets then wait in the queue of the
//! interface, as far as the send buffer permits, and the default timeout would hide a queue of more than 250 ms.
//! `LAB_CLIENT_CPU=n` (Linux, Android) keeps the client thread on CPU n and the other threads off it: on a phone with
//! fast and slow cores the CPU time of the same work changes with the core.
//! `LAB_CLIENT_QOS=utility` (macOS) gives the client thread the class that the efficiency cores take first, in place of
//! the class of the performance cores. `background` is the lowest class.
//! macOS: the kernel counts the instructions, the cycles and the energy of the client thread (`ThreadCounts`). The
//! instructions for each byte do not change with the core or its clock frequency, so they repeat far better than the
//! CPU time at a fixed rate. `client_mw` is the mean power of the client thread, as the kernel estimates it,
//! `client_fast_core_pct` is the part of its CPU time on the performance cores, and `client_in_kernel_pct` the part in
//! system calls.
//! The numbers are estimates for one machine: compare builds on the same machine, with the runs in turn. The CPU
//! time at a fixed rate changes with the core and its clock frequency. A `max` case shows the limit of the client
//! only when `client_cpu_pct` is near 100: on a phone the test relay, which runs on the other cores, is the limit of
//! the download, and the number then shows the relay. The cost for each GB is valid in both cases.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use tokio::runtime::{Builder, Runtime};
use uuid::Uuid;

use super::{Link, Metrics, PACKET_SIZE, PING_ID, ShapedPath, echo, env_number, marked_echo, print_metrics, print_summary, repeats, reply_id_seq};
use crate::constants::DEFAULT_RELAY_SNI;
use crate::net::{NetworkInterface, RelayEndpoint, new_quic, new_udp};
use crate::quic_tuning::{MtuPolicy, QuicTuning, ack_frequency_enabled};
use crate::quicwg::{QuicWgConn, QuicWgConnHandshaking, QuicWgConnPacketSender};
use crate::test_relay::exit::SeededKeys;
use crate::test_relay::{BURST_MARKER, CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, SILENT_MARKER, TestRelay, UPLOAD_MARKER};
use boringtun::x25519::StaticSecret;
use std::net::SocketAddr;

const FLOW_ID: u16 = 1;
/// The kernel queue of a TUN interface holds 500 packets and drops the next ones.
const TUN_QUEUE: usize = 500;
const WARM_UP: Duration = Duration::from_secs(2);
/// A unit with no reply for this long is lost, with all units before it. `LAB_REPLY_TIMEOUT_MS` changes it.
const REPLY_TIMEOUT: Duration = Duration::from_millis(250);
/// The largest window in units: 4096 full-size packets, as some MB of TCP windows.
const MAX_WINDOW: f64 = 2048.0;

#[derive(Clone, Copy, PartialEq)]
enum Direction {
    Up,
    Down,
}

/// What the apps do in one case.
#[derive(Clone, Copy)]
struct Load {
    direction: Direction,
    /// As much as the tunnel carries: a window that grows until a loss, as the windows of all TCP flows together.
    max: bool,
    /// A fixed rate in Mbit/s.
    paced_mbit: Option<u64>,
    /// The units that come at the same time at a fixed rate.
    burst: u64,
    ping_gap: Duration,
}

#[derive(Default)]
struct Counts {
    rx_bytes: u64,
    /// Units whose reply came.
    replies: u64,
    /// Requests that the queue of the TUN stand-in did not take.
    tx_drops: u64,
    lost_units: u64,
    lost_pings: u64,
    pings: Vec<Duration>,
}

/// The apps of one case. A unit is two full-size packets and their one ACK: an upload unit is a request without a reply
/// and a request with a short reply, a download unit is a small request with two full-size replies.
struct App {
    load: Load,
    requests: Vec<Vec<u8>>,
    ping: Vec<u8>,
    next_seq: u16,
    sent_units: u64,
    /// The sequence number of the last reply of each unit that waits for it (always odd), and the number of the unit.
    open: VecDeque<(u16, u64)>,
    /// The window in units, as TCP Reno: it grows by one for each reply until the first loss, then by one for each
    /// window of replies, and a loss halves it. A fixed window larger than the TUN queue loses packets without end.
    window: f64,
    slow_start: bool,
    /// Losses of units before this one are of a loss that already halved the window.
    recovery_end: u64,
    last_reply: Instant,
    next_unit: Instant,
    next_ping: Instant,
    ping_seq: u16,
    open_pings: VecDeque<(u16, Instant)>,
    reply_timeout: Duration,
    count: Counts,
}

impl App {
    fn new(load: Load) -> Self {
        let requests = match load.direction {
            Direction::Up => vec![
                marked_echo(FLOW_ID, 0, PACKET_SIZE, SILENT_MARKER),
                marked_echo(FLOW_ID, 0, PACKET_SIZE, UPLOAD_MARKER),
            ],
            Direction::Down => vec![marked_echo(FLOW_ID, 0, 64, &[BURST_MARKER, &[0, 2]].concat())],
        };
        let now = Instant::now();
        Self {
            load,
            requests,
            ping: echo(PING_ID, 0, 64),
            next_seq: 0,
            sent_units: 0,
            open: VecDeque::new(),
            window: 16.0,
            slow_start: true,
            recovery_end: 0,
            last_reply: now,
            next_unit: now,
            next_ping: now,
            ping_seq: 0,
            open_pings: VecDeque::new(),
            reply_timeout: env_number("LAB_REPLY_TIMEOUT_MS").map_or(REPLY_TIMEOUT, Duration::from_millis),
            count: Counts::default(),
        }
    }

    fn run_until(&mut self, tun: &mut AppTun, end: Instant) {
        loop {
            let now = Instant::now();
            if now >= end {
                return;
            }
            self.send_units(tun, now);
            if now >= self.next_ping {
                set_seq(&mut self.ping, self.ping_seq);
                tun.send(&self.ping);
                self.open_pings.push_back((self.ping_seq, now));
                self.ping_seq = self.ping_seq.wrapping_add(1);
                self.next_ping += self.load.ping_gap;
                if self.open_pings.len() > 64 {
                    self.open_pings.pop_front();
                    self.count.lost_pings += 1;
                }
            }
            let mut wake = end.min(self.next_ping).min(now + Duration::from_millis(2));
            if self.load.paced_mbit.is_some() {
                wake = wake.min(self.next_unit);
            }
            tun.receive(wake.saturating_duration_since(now), |packet| self.on_packet(packet));
            if !self.open.is_empty() && self.last_reply.elapsed() > self.reply_timeout {
                self.on_loss(self.open.len() as u64, self.sent_units);
                self.open.clear();
            }
        }
    }

    fn send_units(&mut self, tun: &mut AppTun, now: Instant) {
        let Some(mbit) = self.load.paced_mbit else {
            while self.load.max && (self.open.len() as f64) < self.window {
                self.send_unit(tun);
            }
            return;
        };
        let gap = Duration::from_nanos(self.load.burst * 2 * PACKET_SIZE as u64 * 8_000 / mbit);
        let mut burst = 0;
        while now >= self.next_unit && burst < 32 {
            for _ in 0..self.load.burst {
                self.send_unit(tun);
            }
            self.next_unit += gap;
            burst += 1;
        }
        // After a long stop, go on at the rate: do not send what the stop left out.
        if burst == 32 {
            self.next_unit = now + gap;
        }
    }

    fn send_unit(&mut self, tun: &mut AppTun) {
        for (offset, request) in self.requests.iter_mut().enumerate() {
            set_seq(request, self.next_seq.wrapping_add(offset as u16));
            if !tun.send(request) {
                self.count.tx_drops += 1;
            }
        }
        if self.open.is_empty() {
            self.last_reply = Instant::now();
        }
        self.open.push_back((self.next_seq.wrapping_add(1), self.sent_units));
        self.next_seq = self.next_seq.wrapping_add(2);
        self.sent_units += 1;
        // Only at a fixed rate into a tunnel that does not answer.
        if self.open.len() > 16384 {
            self.open.pop_front();
            self.count.lost_units += 1;
        }
    }

    /// `lost` units are lost, the last one before unit `before`.
    fn on_loss(&mut self, lost: u64, before: u64) {
        self.count.lost_units += lost;
        if before > self.recovery_end {
            self.window = (self.window / 2.0).max(4.0);
            self.slow_start = false;
            self.recovery_end = self.sent_units;
        }
    }

    fn on_packet(&mut self, packet: &[u8]) {
        let Some((id, seq)) = reply_id_seq(packet) else { return };
        if id == PING_ID {
            if let Some(position) = self.open_pings.iter().position(|(open, _)| *open == seq) {
                self.count.lost_pings += position as u64;
                self.count.pings.push(self.open_pings[position].1.elapsed());
                self.open_pings.drain(..=position);
            }
            return;
        }
        self.count.rx_bytes += packet.len() as u64;
        // The tunnel keeps the order, so a reply after units without a reply means that those are lost.
        if seq & 1 == 1
            && let Some(position) = self.open.iter().position(|(open, _)| *open == seq)
        {
            if position > 0 {
                self.on_loss(position as u64, self.open[position].1);
            }
            self.open.drain(..=position);
            self.count.replies += 1;
            self.last_reply = Instant::now();
            let growth = if self.slow_start { 1.0 } else { 1.0 / self.window };
            self.window = (self.window + growth).min(MAX_WINDOW);
        }
    }
}

/// Writes the sequence number of an echo request. The ICMP checksum stays as it was: the test exit does not check it.
fn set_seq(packet: &mut [u8], seq: u16) {
    packet[26..28].copy_from_slice(&seq.to_be_bytes());
}

/// The app side of the TUN stand-in: a queue to the reader task that drops when it is full, as the TUN does, and the
/// packets that the client gives to the TUN.
#[cfg(not(target_os = "android"))]
struct AppTun {
    to_client: tokio::sync::mpsc::Sender<Vec<u8>>,
    from_client: std::sync::mpsc::Receiver<Vec<bytes::Bytes>>,
}

#[cfg(not(target_os = "android"))]
impl AppTun {
    /// A reader task as the one of `android/tunnel.rs` (batches of 100 packets, a yield after a full batch), and the
    /// packets for the TUN go to the app thread at once.
    fn attach(client: &Runtime, conn: &Arc<QuicWgConn>, ended: Arc<AtomicBool>) -> Self {
        let (to_client, mut packets) = tokio::sync::mpsc::channel::<Vec<u8>>(TUN_QUEUE);
        let sender = QuicWgConnPacketSender::new(Some(conn));
        client.spawn(async move {
            let mut batch = Vec::with_capacity(100);
            while packets.recv_many(&mut batch, 100).await > 0 {
                sender.send(batch.iter().map(Vec::as_slice));
                let full_batch = batch.len() == 100;
                batch.clear();
                if full_batch {
                    tokio::task::yield_now().await;
                }
            }
        });
        let (to_app, from_client) = std::sync::mpsc::channel();
        let conn = conn.clone();
        client.spawn(async move {
            let error = conn.forward_to(|packets| drop(to_app.send(std::mem::take(packets)))).await;
            println!("  tunnel ended: {error:?}");
            ended.store(true, Ordering::Relaxed);
        });
        Self { to_client, from_client }
    }

    fn send(&mut self, packet: &[u8]) -> bool {
        self.to_client.try_send(packet.to_vec()).is_ok()
    }

    /// Waits up to `wait` for packets from the client and gives each one to `on_packet`.
    fn receive(&mut self, wait: Duration, mut on_packet: impl FnMut(&[u8])) {
        let Ok(first) = self.from_client.recv_timeout(wait) else { return };
        for batch in std::iter::once(first).chain(self.from_client.try_iter().take(64)) {
            batch.iter().for_each(|packet| on_packet(packet));
        }
    }
}

/// The app end of a socket pair in place of the TUN. The client end has the reader task and the writer thread of the
/// app (`android/tunnel.rs`). A full socket buffer drops, as a full TUN queue does.
#[cfg(target_os = "android")]
struct AppTun {
    socket: socket2::Socket,
    buffer: Vec<u8>,
}

#[cfg(target_os = "android")]
impl AppTun {
    fn attach(client: &Runtime, conn: &Arc<QuicWgConn>, ended: Arc<AtomicBool>) -> Self {
        use socket2::{Domain, Socket, Type};
        let (client_end, app_end) = Socket::pair(Domain::UNIX, Type::SEQPACKET, None).unwrap();
        client_end.set_nonblocking(true).unwrap();
        // The kernel counts about 2.3 KiB for a packet of 1280 bytes and doubles the value that it gets.
        let _ = app_end.set_send_buffer_size(TUN_QUEUE * 2300 / 2);
        let _ = client_end.set_send_buffer_size(4 << 20);
        let sender = QuicWgConnPacketSender::new(Some(conn));
        let tun = {
            let _context = client.enter();
            crate::android::tunnel::Tun::spawn(client_end.into(), crate::quicwg::TUNNEL_MTU, sender)
                .unwrap_or_else(|_| panic!("no fd watcher for the socket pair"))
        };
        let conn = conn.clone();
        client.spawn(async move {
            let error = conn.forward_to(|packets| tun.write_batch(packets)).await;
            println!("  tunnel ended: {error:?}");
            ended.store(true, Ordering::Relaxed);
        });
        Self { socket: app_end, buffer: vec![0u8; 2048] }
    }

    fn send(&mut self, packet: &[u8]) -> bool {
        self.socket.send_with_flags(packet, libc::MSG_DONTWAIT).is_ok()
    }

    fn receive(&mut self, wait: Duration, mut on_packet: impl FnMut(&[u8])) {
        use std::os::fd::AsRawFd;
        let fd = self.socket.as_raw_fd();
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        let timeout = libc::timespec { tv_sec: wait.as_secs() as _, tv_nsec: wait.subsec_nanos() as _ };
        // SAFETY: one valid pollfd and a valid timeout, no signal mask.
        if unsafe { libc::ppoll(&mut poll, 1, &timeout, std::ptr::null()) } <= 0 {
            return;
        }
        for _ in 0..256 {
            // SAFETY: the kernel writes at most the length of the buffer.
            let len = unsafe { libc::recv(fd, self.buffer.as_mut_ptr().cast(), self.buffer.len(), libc::MSG_DONTWAIT) };
            if len <= 0 {
                return;
            }
            on_packet(&self.buffer[..len as usize]);
        }
    }
}

/// A runtime whose threads have `name`. `client`: the thread of the client; the others are the relay.
fn runtime(name: &str, workers: usize, client: bool) -> Runtime {
    Builder::new_multi_thread()
        .worker_threads(workers)
        .thread_name(name)
        .on_thread_start(move || place_thread(client))
        .enable_all()
        .build()
        .unwrap()
}

/// Keeps the calling thread where its CPU time repeats best. macOS: the class that the performance cores take first.
/// From a terminal it changes nothing: XNU holds the children of an app at the class DEFAULT, priority 31
/// (`task_policy.c`, `tep_qos_ceiling`). `LAB_CLIENT_PRIORITY=n` (macOS) shows the client beside a CPU load: the client
/// thread gets priority n, for example 31 (no class) or 37 (`USER_INITIATED`, the most that a daemon can have), and the
/// relay and the apps get 47, so that the load does not delay them.
/// Linux and Android with `LAB_CLIENT_CPU`: the client thread on that CPU and all other threads off it.
fn place_thread(client: bool) {
    #[cfg(target_os = "macos")]
    {
        let class = match std::env::var("LAB_CLIENT_QOS").ok().filter(|_| client).as_deref() {
            Some("utility") => libc::qos_class_t::QOS_CLASS_UTILITY,
            Some("background") => libc::qos_class_t::QOS_CLASS_BACKGROUND,
            Some(other) => panic!("LAB_CLIENT_QOS={other}: utility or background"),
            None => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        };
        // SAFETY: the call changes only the class of the calling thread.
        unsafe {
            libc::pthread_set_qos_class_self_np(class, 0);
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(priority) = env_number("LAB_CLIENT_PRIORITY") {
        let mut policy = libc::thread_precedence_policy { importance: if client { priority as i32 - 31 } else { 16 } };
        // SAFETY: the kernel reads one policy of this size, for the calling thread.
        let result = unsafe {
            libc::thread_policy_set(
                libc::pthread_mach_thread_np(libc::pthread_self()),
                libc::THREAD_PRECEDENCE_POLICY as u32,
                (&raw mut policy).cast(),
                libc::THREAD_PRECEDENCE_POLICY_COUNT,
            )
        };
        assert_eq!(result, 0);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    if let Some(client_cpu) = env_number("LAB_CLIENT_CPU") {
        // SAFETY: a zeroed `cpu_set_t` is an empty set, the CPU numbers are below its size, and pid 0 is the calling
        // thread.
        unsafe {
            let mut cpus: libc::cpu_set_t = std::mem::zeroed();
            // More CPUs than a phone or a PC has, and less than the set holds (1024).
            for cpu in 0..256usize {
                if (cpu == client_cpu as usize) == client {
                    libc::CPU_SET(cpu, &mut cpus);
                }
            }
            libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), &cpus);
        }
    }
}

fn cpu_time(clock: libc::clockid_t) -> Duration {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: the call writes one timespec.
    unsafe { libc::clock_gettime(clock, &mut time) };
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// What the kernel counted for the calling thread (macOS). The counts do not change with the clock frequency of the core,
/// so a case at a fixed rate repeats with them, which its CPU time does not.
#[derive(Clone, Copy, Default)]
struct ThreadCounts {
    instructions: u64,
    cycles: u64,
    /// The estimate of the kernel, in nJ.
    energy: u64,
    /// The CPU time on the performance cores, in the ticks of the kernel.
    fast_ticks: u64,
    /// The CPU time on all cores, and its part in the kernel: the system calls.
    ticks: u64,
    kernel_ticks: u64,
}

impl ThreadCounts {
    /// `None` on a system that is not macOS, and when the kernel does not know the request.
    ///
    /// The request is `PROC_PIDTHREADCOUNTS` of XNU (`bsd/sys/proc_info_private.h`): one record for each core type, the
    /// performance cores first (`hw.perflevel0`). It is not in the SDK, so it is only here, in the lab, and not in the
    /// client.
    #[cfg(target_os = "macos")]
    fn now() -> Option<Self> {
        const PROC_PIDTHREADCOUNTS: libc::c_int = 34;
        const CORE_TYPES: usize = 4;
        /// `proc_threadcounts_data`.
        #[repr(C)]
        #[derive(Clone, Copy, Default)]
        struct Data {
            instructions: u64,
            cycles: u64,
            user_ticks: u64,
            system_ticks: u64,
            energy: u64,
        }
        /// `proc_threadcounts`, with room for more core types than a Mac has.
        #[repr(C)]
        #[derive(Default)]
        struct Counts {
            len: u16,
            reserved: [u16; 3],
            data: [Data; CORE_TYPES],
        }
        let mut counts = Counts::default();
        let mut thread = 0u64;
        // SAFETY: the first call writes one `u64`. The second one writes at most the size that it gets, which is the
        // size of `counts`.
        let written = unsafe {
            libc::pthread_threadid_np(libc::pthread_self(), &mut thread);
            libc::proc_pidinfo(
                libc::getpid(),
                PROC_PIDTHREADCOUNTS,
                thread,
                (&raw mut counts).cast(),
                size_of::<Counts>() as libc::c_int,
            )
        };
        if written < 8 || counts.len == 0 {
            return None;
        }
        let used = &counts.data[..usize::from(counts.len).min(CORE_TYPES)];
        let ticks = |data: &Data| data.user_ticks + data.system_ticks;
        Some(Self {
            instructions: used.iter().map(|data| data.instructions).sum(),
            cycles: used.iter().map(|data| data.cycles).sum(),
            energy: used.iter().map(|data| data.energy).sum(),
            fast_ticks: ticks(&used[0]),
            ticks: used.iter().map(ticks).sum(),
            kernel_ticks: used.iter().map(|data| data.system_ticks).sum(),
        })
    }

    #[cfg(not(target_os = "macos"))]
    fn now() -> Option<Self> {
        None
    }
}

/// What `/proc` tells about the threads with one name (Linux and Android).
#[derive(Clone, Copy, Default)]
struct ThreadTimes {
    cpu: Duration,
    /// The part of the CPU time in the kernel: system calls, in ticks of 10 ms.
    kernel: Duration,
    /// How many times the threads went to sleep.
    sleeps: u64,
}

/// The CPU time of the threads of this process by name, from `/proc` (Linux and Android; empty on other systems).
fn thread_times() -> BTreeMap<String, ThreadTimes> {
    let mut times = BTreeMap::<String, ThreadTimes>::new();
    for task in std::fs::read_dir("/proc/self/task").into_iter().flatten().flatten() {
        let read = |file: &str| std::fs::read_to_string(task.path().join(file));
        let (Ok(name), Ok(schedstat), Ok(status), Ok(stat)) = (read("comm"), read("schedstat"), read("status"), read("stat")) else {
            continue;
        };
        let first_number = |text: &str| text.split_whitespace().next().and_then(|number| number.parse().ok()).unwrap_or(0);
        let sleeps = status
            .lines()
            .find_map(|line| line.strip_prefix("voluntary_ctxt_switches:"))
            .map_or(0, first_number);
        // The fields after the name in brackets: the 13th is the time in the kernel, in ticks of 10 ms.
        let kernel_ticks = stat
            .rsplit(')')
            .next()
            .and_then(|fields| fields.split_whitespace().nth(12))
            .map_or(0, first_number);
        let entry = times.entry(name.trim().to_owned()).or_default();
        entry.cpu += Duration::from_nanos(first_number(&schedstat));
        entry.kernel += Duration::from_millis(kernel_ticks * 10);
        entry.sleeps += sleeps;
    }
    times
}

struct Snapshot {
    at: Instant,
    client_cpu: Duration,
    client_counts: Option<ThreadCounts>,
    /// How many times the client thread looked for events of the kernel: each sleep, and some looks without a sleep.
    client_parks: u64,
    process_cpu: Duration,
    threads: BTreeMap<String, ThreadTimes>,
    quic: quinn::ConnectionStats,
    exit_rx_bytes: u64,
}

/// A number of the connection stats by its name, read from their debug text: `scripts/lab.zsh ab` builds this file
/// also with the quinn-proto of an older commit, which does not have each field. Not a number there: the comparison
/// leaves it out.
fn stat(stats: &quinn::ConnectionStats, name: &str) -> f64 {
    let text = format!("{stats:?}");
    let value = text.split(&format!("{name}: ")).nth(1).and_then(|rest| rest.split([',', ' ', '}']).next());
    value.and_then(|number| number.parse().ok()).unwrap_or(f64::NAN)
}

/// The link of `LAB_PATH`.
fn lab_path() -> Option<Link> {
    let text = std::env::var("LAB_PATH").ok()?;
    let numbers: Vec<u64> = text.split(',').map(|number| number.parse().expect("LAB_PATH")).collect();
    let [rtt_ms, up_mbit, down_mbit, buffer_ms] = numbers[..] else {
        panic!("LAB_PATH needs 4 numbers")
    };
    let mut link = Link::uplink(up_mbit, rtt_ms, buffer_ms);
    (link.down.mbit, link.down.buffer_ms) = (down_mbit, buffer_ms);
    Some(link)
}

/// The interface of `LAB_IFACE`.
fn lab_interface() -> Option<NetworkInterface> {
    let name = std::env::var("LAB_IFACE").ok()?;
    let c_name = std::ffi::CString::new(name.as_str()).expect("LAB_IFACE");
    // SAFETY: the name is a C string that lives longer than the call.
    let index = unsafe { libc::if_nametoindex(c_name.as_ptr()) };
    Some(NetworkInterface {
        name,
        index: index.try_into().expect("LAB_IFACE is not an interface"),
        network_handle: 0,
        mtu_hint: None,
    })
}

/// The far end of `LAB_RELAY` and `LAB_RELAY_KEY`.
fn remote_relay() -> Option<(SocketAddr, SeededKeys)> {
    let addr = std::env::var("LAB_RELAY").ok()?.parse().expect("LAB_RELAY is ip:port");
    let keys = SeededKeys::from_hex(&std::env::var("LAB_RELAY_KEY").unwrap_or_default()).expect("LAB_RELAY_KEY is 64 hex digits");
    assert!(lab_path().is_none(), "LAB_PATH does not work with LAB_RELAY");
    Some((addr, keys))
}

/// A tunnel in Stealth mode on the loopback interface: the client on one worker thread, the relay on three. With
/// `LAB_RELAY` the relay is on another machine.
struct Setup {
    conn: Arc<QuicWgConn>,
    /// The tunnel failed: its later numbers mean nothing.
    ended: Arc<AtomicBool>,
    tun: AppTun,
    relay: Option<TestRelay>,
    _path: Option<ShapedPath>,
    client: Runtime,
    _endpoint: RelayEndpoint,
    _relay_runtime: Runtime,
}

impl Setup {
    fn new(padding: bool) -> Self {
        let relay_runtime = runtime("lab-relay", 3, false);
        let remote = remote_relay();
        let relay = remote.is_none().then(|| relay_runtime.block_on(async { TestRelay::spawn() }));
        let client = runtime("lab-client", 1, true);
        let path = relay
            .as_ref()
            .and_then(|relay| lab_path().map(|link| relay_runtime.block_on(async { ShapedPath::spawn(relay.addr, link, 1) })));
        let (addr, cert, key, exit_key) = match (&remote, &relay) {
            (Some((addr, keys)), _) => (*addr, keys.cert.clone(), StaticSecret::from(keys.client_secret), keys.exit_public()),
            (None, Some(relay)) => (
                path.as_ref().map_or(relay.addr, |path| path.addr),
                relay.cert.clone(),
                relay.client_secret_key(),
                relay.exit_public_key,
            ),
            (None, None) => unreachable!(),
        };
        let connect = async move {
            let socket = new_udp(lab_interface().as_ref()).unwrap();
            if let Some(bytes) = env_number("LAB_SNDBUF") {
                let socket = socket2::SockRef::from(&socket);
                socket.set_send_buffer_size(usize::try_from(bytes).unwrap()).unwrap();
                println!("  send buffer of the client socket: {:?}", socket.send_buffer_size());
            }
            let endpoint = new_quic(socket, None, false).unwrap();
            let tuning = QuicTuning { frame_padding: padding, mtu: MtuPolicy::Floor, ack_frequency: ack_frequency_enabled() };
            let handshaking = QuicWgConnHandshaking::start_quic("bench".into(), &endpoint, addr, cert, DEFAULT_RELAY_SNI, tuning)
                .await
                .expect("no relay at this address with these keys (with LAB_RELAY: does the far end run, with the same key and the same version?)");
            let conn = QuicWgConn::connect(handshaking, key, exit_key, CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, Uuid::new_v4());
            (Arc::new(conn.await.unwrap()), endpoint)
        };
        // On the worker thread, as each task of the client.
        let (conn, endpoint) = client.block_on(client.spawn(connect)).unwrap();
        let ended = Arc::new(AtomicBool::new(false));
        let tun = AppTun::attach(&client, &conn, ended.clone());
        Self { conn, ended, tun, relay, _path: path, client, _endpoint: endpoint, _relay_runtime: relay_runtime }
    }

    fn snapshot(&self) -> Snapshot {
        // The worker thread reads its own clock.
        let read = async { (cpu_time(libc::CLOCK_THREAD_CPUTIME_ID), ThreadCounts::now()) };
        let (client_cpu, client_counts) = self.client.block_on(self.client.spawn(read)).unwrap();
        Snapshot {
            at: Instant::now(),
            client_cpu,
            client_counts,
            client_parks: self.client.metrics().worker_park_count(0),
            process_cpu: cpu_time(libc::CLOCK_PROCESS_CPUTIME_ID),
            threads: thread_times(),
            quic: self.conn.quic_stats().unwrap(),
            exit_rx_bytes: self.relay.as_ref().map_or(0, |relay| relay.exit_rx_bytes.load(Ordering::Relaxed)),
        }
    }

    /// Runs `load` for `secs` after the warm-up and returns the numbers of that time.
    fn measure(&mut self, load: Load, secs: u64) -> Metrics {
        let mut app = App::new(load);
        app.run_until(&mut self.tun, Instant::now() + WARM_UP);
        app.count = Counts::default();
        let before = self.snapshot();
        app.run_until(&mut self.tun, Instant::now() + Duration::from_secs(secs));
        let after = self.snapshot();
        let mut count = std::mem::take(&mut app.count);
        // The liveness check needs about 5 s to end a tunnel that stopped. So the case is good only when the tunnel
        // still answers a ping after it.
        app.open_pings.clear();
        let limit = Instant::now() + Duration::from_secs(8);
        while app.count.pings.is_empty() && !self.ended.load(Ordering::Relaxed) && Instant::now() < limit {
            app.run_until(&mut self.tun, Instant::now() + Duration::from_millis(50));
        }
        let ended = self.ended.load(Ordering::Relaxed) || app.count.pings.is_empty();

        let elapsed = (after.at - before.at).as_secs_f64();
        let data_bytes = match load.direction {
            Direction::Up if self.relay.is_some() => after.exit_rx_bytes - before.exit_rx_bytes,
            // The exit is on another machine: the full-size packets of the units that it answered.
            Direction::Up => count.replies * 2 * PACKET_SIZE as u64,
            Direction::Down => count.rx_bytes,
        };
        let gb = data_bytes as f64 / 1e9;
        if data_bytes == 0 && (load.max || load.paced_mbit.is_some()) {
            println!("  no data in this case. QUIC: {:?}", after.quic);
        }
        let client_cpu = (after.client_cpu - before.client_cpu).as_secs_f64();
        let thread = |name: &str| after.threads.get(name).zip(before.threads.get(name));
        let thread_cpu = |name: &str| thread(name).map(|(after, before)| (after.cpu - before.cpu).as_secs_f64());
        let (tx, rx) = (after.quic.udp_tx, after.quic.udp_rx);
        let (tx_before, rx_before) = (before.quic.udp_tx, before.quic.udp_rx);
        let mbit = |bytes: u64| bytes as f64 * 8.0 / (elapsed * 1e6);
        let per = |count: u64, of: u64| if of == 0 { 0.0 } else { count as f64 / of as f64 };
        count.pings.sort();
        let ping_us = |quantile: f64| {
            let index = ((count.pings.len() as f64 - 1.0) * quantile).round() as usize;
            count.pings.get(index).map_or(f64::NAN, |rtt| rtt.as_secs_f64() * 1e6)
        };
        let mut metrics: Metrics = vec![
            ("tunnel_ended", f64::from(u8::from(ended))),
            ("mbit", mbit(data_bytes)),
            ("client_cpu_pct", client_cpu / elapsed * 100.0),
            ("client_ms_per_gb", if gb > 0.0 { client_cpu * 1000.0 / gb } else { 0.0 }),
            (
                "process_cpu_pct",
                (after.process_cpu - before.process_cpu).as_secs_f64() / elapsed * 100.0,
            ),
            ("wire_up_mbit", mbit(tx.bytes - tx_before.bytes)),
            ("wire_down_mbit", mbit(rx.bytes - rx_before.bytes)),
            ("udp_tx_per_s", (tx.datagrams - tx_before.datagrams) as f64 / elapsed),
            ("udp_tx_per_syscall", per(tx.datagrams - tx_before.datagrams, tx.ios - tx_before.ios)),
            ("acks_tx_per_s", (after.quic.frame_tx.acks - before.quic.frame_tx.acks) as f64 / elapsed),
            ("quic_lost", (after.quic.path.lost_packets - before.quic.path.lost_packets) as f64),
            // The messages that the two datagram queues of quinn dropped (quinn-proto patch Q7).
            ("queue_drops_tx", stat(&after.quic, "dropped_tx_datagrams") - stat(&before.quic, "dropped_tx_datagrams")),
            ("queue_drops_rx", stat(&after.quic, "dropped_rx_datagrams") - stat(&before.quic, "dropped_rx_datagrams")),
            ("cwnd_kb", (after.quic.path.cwnd / 1000) as f64),
            ("quic_rtt_us", after.quic.path.rtt.as_secs_f64() * 1e6),
            ("lost_units", count.lost_units as f64),
            ("tun_queue_drops", count.tx_drops as f64),
            ("ping_p50_us", ping_us(0.5)),
            ("ping_p95_us", ping_us(0.95)),
            ("ping_p99_us", ping_us(0.99)),
            ("ping_max_us", ping_us(1.0)),
            ("lost_pings", count.lost_pings as f64),
        ];
        metrics.push(("client_parks_per_s", (after.client_parks - before.client_parks) as f64 / elapsed));
        if let Some((after, before)) = after.client_counts.zip(before.client_counts) {
            let bytes = data_bytes as f64;
            let per_byte = |count: u64| if data_bytes > 0 { count as f64 / bytes } else { 0.0 };
            let ticks = after.ticks - before.ticks;
            metrics.push(("client_instr_per_byte", per_byte(after.instructions - before.instructions)));
            metrics.push(("client_cycles_per_byte", per_byte(after.cycles - before.cycles)));
            metrics.push(("client_nj_per_byte", per_byte(after.energy - before.energy)));
            metrics.push(("client_minstr_per_s", (after.instructions - before.instructions) as f64 / (elapsed * 1e6)));
            metrics.push(("client_mw", (after.energy - before.energy) as f64 / (elapsed * 1e6)));
            let part = |of_ticks: u64| if ticks > 0 { of_ticks as f64 * 100.0 / ticks as f64 } else { 0.0 };
            metrics.push(("client_fast_core_pct", part(after.fast_ticks - before.fast_ticks)));
            // Not `client_kernel_pct` of Linux, which is a part of the time of the run.
            metrics.push(("client_in_kernel_pct", part(after.kernel_ticks - before.kernel_ticks)));
        }
        if let Some(writer_cpu) = thread_cpu("ombra-tun-tx") {
            metrics.push(("tun_writer_cpu_pct", writer_cpu / elapsed * 100.0));
            metrics.push(("tun_writer_ms_per_gb", if gb > 0.0 { writer_cpu * 1000.0 / gb } else { 0.0 }));
        }
        if let Some(relay_cpu) = thread_cpu("lab-relay") {
            metrics.push(("relay_cpu_pct", relay_cpu / elapsed * 100.0));
        }
        if let Some((after, before)) = thread("lab-client") {
            metrics.push(("client_sleeps_per_s", (after.sleeps - before.sleeps) as f64 / elapsed));
            metrics.push(("client_kernel_pct", (after.kernel - before.kernel).as_secs_f64() / elapsed * 100.0));
        }
        metrics
    }
}

/// The uses of the radio of a phone: the starts of traffic on the client socket after [`RADIO_GAP`] or more without a
/// packet. On mobile data each one keeps the radio on for some seconds after its last packet.
#[derive(Default)]
struct Radio {
    packets: u64,
    last_packet: Option<Instant>,
    uses: u64,
}

const RADIO_GAP: Duration = Duration::from_secs(3);

impl Radio {
    fn see(&mut self, stats: &quinn::ConnectionStats) {
        let packets = stats.udp_tx.datagrams + stats.udp_rx.datagrams;
        if packets == self.packets {
            return;
        }
        let now = Instant::now();
        if self.last_packet.is_none_or(|last| now - last >= RADIO_GAP) {
            self.uses += 1;
        }
        (self.packets, self.last_packet) = (packets, Some(now));
    }
}

impl Setup {
    /// Takes the packets from the client for `time` and drops them. `radio` sees the counters of the socket each 100 ms.
    fn quiet(&mut self, time: Duration, radio: &mut Radio) {
        let end = Instant::now() + time;
        loop {
            radio.see(&self.conn.quic_stats().unwrap());
            let wait = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(100));
            if wait.is_zero() {
                return;
            }
            self.tun.receive(wait, |_| {});
        }
    }

    /// Sparse traffic, as a phone with the screen off has it: `exchanges` times a small request with a reply and, 40 ms
    /// after the reply, a packet without a reply, as the last ACK of a TCP exchange. Then no packet for `gap`. The
    /// numbers are the packets and the bytes of the client socket for each exchange (the packets of the exchange
    /// itself, the ACK packets of QUIC, the liveness probes with their answers and the keepalives of WireGuard), and the
    /// uses of the radio ([`Radio`]). `gap` must be longer than the 10 s after which WireGuard sends a keepalive, or
    /// the next exchange hides it. After the last exchange the tunnel is quiet for `quiet`: the numbers of that time are
    /// those of a tunnel without traffic (the probe of each 55 s, the timers).
    ///
    /// A limit: the exit of the lab answers, and never sends a packet by its own timers. A real WireGuard exit sends a
    /// keepalive 10 s after a data packet that it did not answer.
    fn measure_sparse(&mut self, exchanges: u64, gap: Duration, quiet: Duration) -> Metrics {
        let mut request = echo(FLOW_ID, 0, 64);
        let mut last = marked_echo(FLOW_ID, 0, 64, SILENT_MARKER);
        // The probes and the keepalive of the connect are over after this time.
        self.quiet(gap, &mut Radio::default());
        let before = self.snapshot();
        let mut radio = Radio { packets: before.quic.udp_tx.datagrams + before.quic.udp_rx.datagrams, ..Radio::default() };
        let mut replies = 0u64;
        for exchange in 0..exchanges {
            let seq = (exchange * 2 + 1) as u16;
            set_seq(&mut request, seq);
            self.tun.send(&request);
            let limit = Instant::now() + Duration::from_secs(1);
            let mut answered = false;
            while !answered && Instant::now() < limit {
                let wait = limit.saturating_duration_since(Instant::now());
                self.tun.receive(wait, |packet| answered |= reply_id_seq(packet) == Some((FLOW_ID, seq)));
            }
            if answered {
                replies += 1;
                self.quiet(Duration::from_millis(40), &mut radio);
                set_seq(&mut last, seq.wrapping_add(1));
                self.tun.send(&last);
            }
            self.quiet(gap, &mut radio);
        }
        let after = self.snapshot();
        let mut quiet_radio = Radio { packets: radio.packets, last_packet: radio.last_packet, uses: 0 };
        self.quiet(quiet, &mut quiet_radio);
        let end = self.snapshot();

        let per_exchange = |count: u64| count as f64 / exchanges as f64;
        let (tx, rx) = (after.quic.udp_tx, after.quic.udp_rx);
        let (tx_before, rx_before) = (before.quic.udp_tx, before.quic.udp_rx);
        let quiet_mins = (end.at - after.at).as_secs_f64() / 60.0;
        let per_quiet_min = |count: u64| if quiet_mins > 0.0 { count as f64 / quiet_mins } else { 0.0 };
        let mut metrics: Metrics = vec![
            ("tunnel_ended", f64::from(u8::from(self.ended.load(Ordering::Relaxed) || replies < exchanges))),
            ("replies", replies as f64),
            ("radio_uses_per_exchange", per_exchange(radio.uses)),
            ("udp_tx_per_exchange", per_exchange(tx.datagrams - tx_before.datagrams)),
            ("udp_rx_per_exchange", per_exchange(rx.datagrams - rx_before.datagrams)),
            ("up_bytes_per_exchange", per_exchange(tx.bytes - tx_before.bytes)),
            ("down_bytes_per_exchange", per_exchange(rx.bytes - rx_before.bytes)),
            (
                "client_cpu_us_per_exchange",
                per_exchange(u64::try_from((after.client_cpu - before.client_cpu).as_micros()).unwrap()),
            ),
            ("quiet_radio_uses_per_min", per_quiet_min(quiet_radio.uses)),
            ("quiet_udp_tx_per_min", per_quiet_min(end.quic.udp_tx.datagrams - tx.datagrams)),
            ("quiet_udp_rx_per_min", per_quiet_min(end.quic.udp_rx.datagrams - rx.datagrams)),
            ("quiet_client_parks_per_s", per_quiet_min(end.client_parks - after.client_parks) / 60.0),
        ];
        if let Some((after_counts, before_counts)) = after.client_counts.zip(before.client_counts) {
            metrics.push(("client_kinstr_per_exchange", per_exchange(after_counts.instructions - before_counts.instructions) / 1e3));
        }
        if let Some((end_counts, after_counts)) = end.client_counts.zip(after.client_counts) {
            metrics.push(("quiet_client_minstr_per_min", per_quiet_min(end_counts.instructions - after_counts.instructions) / 1e6));
        }
        metrics
    }
}

/// `LAB_EXCHANGES` (default 6) exchanges, `LAB_GAP_MS` (default 15000) apart, then `LAB_QUIET_SECS` (default 0) without
/// traffic. A new tunnel for each run.
fn sparse(name: &str, padding: bool) {
    let exchanges = env_number("LAB_EXCHANGES").unwrap_or(6);
    let gap = Duration::from_millis(env_number("LAB_GAP_MS").unwrap_or(15_000));
    let quiet = Duration::from_secs(env_number("LAB_QUIET_SECS").unwrap_or(0));
    place_thread(false);
    if let Ok(filter) = std::env::var("LAB_LOG") {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    }
    let mut runs = Vec::new();
    for run in 0..repeats(3) {
        let mut setup = Setup::new(padding);
        let metrics = setup.measure_sparse(exchanges, gap, quiet);
        print_metrics(name, "sparse", run, &metrics);
        runs.push(metrics);
    }
    println!("\n{name}: median [min .. max] of the runs of {exchanges} exchanges, {gap:?} apart");
    print_summary("sparse", &runs.iter().collect::<Vec<_>>());
}

fn cases() -> Vec<(&'static str, Load)> {
    let burst = env_number("LAB_BURST").unwrap_or(1);
    let load = |direction, max, paced_mbit| Load { direction, max, paced_mbit, burst, ping_gap: Duration::from_millis(20) };
    let all = vec![
        ("idle", Load { ping_gap: Duration::from_millis(10), ..load(Direction::Up, false, None) }),
        ("upload max", load(Direction::Up, true, None)),
        ("download max", load(Direction::Down, true, None)),
        ("upload 10 Mbit/s", load(Direction::Up, false, Some(10))),
        ("download 25 Mbit/s", load(Direction::Down, false, Some(25))),
        ("download 100 Mbit/s", load(Direction::Down, false, Some(100))),
    ];
    let filter = std::env::var("LAB_CASES").unwrap_or_default();
    all.into_iter().filter(|(name, _)| name.contains(&filter)).collect()
}

fn bench(name: &str, padding: bool) {
    let secs = env_number("LAB_SECS").unwrap_or(8);
    let cases = cases();
    // The thread of the apps.
    place_thread(false);
    // `LAB_LOG` prints the log of the core, for example `LAB_LOG=obscuravpn_client::liveness=info`.
    if let Ok(filter) = std::env::var("LAB_LOG") {
        let _ = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).try_init();
    }
    let mut runs = Vec::new();
    for run in 0..repeats(3) {
        // A new tunnel for each run, so that the runs share no congestion state and no queued packets.
        let mut setup = Setup::new(padding);
        let mut of_run = Vec::new();
        for (case, load) in &cases {
            let metrics = setup.measure(*load, secs);
            print_metrics(name, case, run, &metrics);
            let failed = metrics.contains(&("tunnel_ended", 1.0));
            of_run.push(metrics);
            // The later cases of a tunnel that failed have no numbers: the summary counts only the cases that ran.
            if failed {
                break;
            }
        }
        runs.push(of_run);
    }
    println!("\n{name}: median [min .. max] of the runs of {secs} s");
    for (index, (case, _)) in cases.iter().enumerate() {
        print_summary(case, &runs.iter().filter_map(|run| run.get(index)).collect::<Vec<_>>());
    }
}

/// The daily mode: Stealth with padding.
#[test]
#[ignore = "CPU lab, about 3 min"]
fn bench_padding() {
    bench("bench padding", true);
}

#[test]
#[ignore = "CPU lab, about 3 min"]
fn bench_no_padding() {
    bench("bench no padding", false);
}

/// The packets of small exchanges with pauses between them, in the daily mode.
#[test]
#[ignore = "CPU lab, about 5 min"]
fn sparse_padding() {
    sparse("sparse padding", true);
}
