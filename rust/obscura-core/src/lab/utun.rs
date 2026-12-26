//! A stand-in for the utun of macOS, for the question where the packets of an upload wait.
//!
//! The kernel has a queue for each flow in front of the socket of the utun (FQ-CoDel, `bsd/net/classq` of XNU), and the
//! socket holds at most `UTUN_OPT_MAX_PENDING_PACKETS`. When the socket is full, the packets wait in
//! the queues: they leave in turn, a flow that was quiet goes first, and a TCP flow whose packets wait longer than 10 ms
//! for 100 ms stops until its queue is short again (flow advisory), with no lost packet. Only at 2048 packets the
//! largest flow loses its oldest one. Not here: the service classes, the compression of ACKs, and the time that the
//! kernel thread needs to move packets into the socket.

use super::*;
use std::sync::atomic::AtomicUsize;
use tokio::sync::Notify;

/// `IFQ_DEF_C_TARGET_DELAY` and `IFQ_DEF_C_UPDATE_INTERVAL` of `pktsched_fq_codel.c`.
const TARGET_DELAY: Duration = Duration::from_millis(10);
const UPDATE_INTERVAL: Duration = Duration::from_millis(100);
/// `FQ_MIN_FC_THRESHOLD_BYTES`: a flow with fewer bytes is never a stalled one.
const STALL_BYTES: usize = 7500;
/// `IFCQ_DEFAULT_PKT_DROP_LIMIT`: all flows together.
const LIMIT: usize = 2048;
/// The largest value of `UTUN_OPT_MAX_PENDING_PACKETS` and the reads of one batch, as in the Mac daemon (`sys/utun.rs`,
/// `bridge.rs`). The daemon makes the value smaller while the tunnel is full (`Pending` in `bridge.rs`): the packets that
/// the tunnel takes in [`PENDING_TIME`]. `LAB_PENDING=n` gives the fixed value n in its place: 64 is the daemon before
/// this rule.
const MAX_PENDING_PACKETS: usize = 64;
const PENDING_TIME: Duration = Duration::from_millis(2);
const PENDING_PERIOD: Duration = Duration::from_millis(100);
const BATCH: usize = 100;

/// One flow in the interface queue.
struct FlowQueue {
    id: u16,
    packets: VecDeque<(Instant, Vec<u8>)>,
    bytes: usize,
    update_at: Instant,
    min_delay: Option<Duration>,
    dequeued_at: Option<Instant>,
    delay_high: bool,
    held: bool,
}

#[derive(Default)]
struct State {
    flows: Vec<FlowQueue>,
    /// The flows with packets: the new ones go first, then the old ones in turn.
    new: VecDeque<usize>,
    old: VecDeque<usize>,
    queued: usize,
    socket: VecDeque<Vec<u8>>,
}

pub(super) struct Utun {
    state: Mutex<State>,
    readable: Notify,
    released: Notify,
    /// How many packets the socket holds.
    pending: AtomicUsize,
    by_rate: bool,
}

impl Default for Utun {
    fn default() -> Self {
        let fixed = env_number("LAB_PENDING").map(|pending| pending as usize);
        Self {
            state: Mutex::default(),
            readable: Notify::new(),
            released: Notify::new(),
            pending: AtomicUsize::new(fixed.unwrap_or(MAX_PENDING_PACKETS)),
            by_rate: fixed.is_none(),
        }
    }
}

impl Utun {
    /// An app sends a packet.
    pub(super) fn write(&self, packet: Vec<u8>) {
        let now = Instant::now();
        let id = u16::from_be_bytes([packet[24], packet[25]]);
        let state = &mut *self.state.lock().unwrap();
        let index = state.flows.iter().position(|flow| flow.id == id).unwrap_or_else(|| {
            let (packets, update_at) = (VecDeque::new(), now + UPDATE_INTERVAL);
            state
                .flows
                .push(FlowQueue { id, packets, bytes: 0, update_at, min_delay: None, dequeued_at: None, delay_high: false, held: false });
            state.flows.len() - 1
        });
        let flow = &mut state.flows[index];
        // `fq_detect_dequeue_stall`: nothing left the queue for a full interval.
        let since = *flow.dequeued_at.get_or_insert(now);
        if flow.bytes >= STALL_BYTES && now > since + UPDATE_INTERVAL {
            flow.delay_high = true;
        }
        if flow.delay_high {
            if id == PING_ID {
                // No flow advisory for ICMP: the oldest packet goes away.
                if let Some((_, old)) = flow.packets.pop_front() {
                    flow.bytes -= old.len();
                    state.queued -= 1;
                }
            } else {
                flow.held = true;
            }
        }
        if state.queued >= LIMIT
            && let Some(largest) = state.flows.iter_mut().max_by_key(|flow| flow.bytes)
            && let Some((_, old)) = largest.packets.pop_front()
        {
            largest.bytes -= old.len();
            state.queued -= 1;
        }
        let flow = &mut state.flows[index];
        flow.bytes += packet.len();
        flow.packets.push_back((now, packet));
        state.queued += 1;
        if !state.new.contains(&index) && !state.old.contains(&index) {
            state.new.push_back(index);
        }
        self.fill_socket(state, now);
    }

    /// `utun_start`: moves packets into the socket until as many wait there as the limit permits.
    fn fill_socket(&self, state: &mut State, now: Instant) {
        while state.socket.len() < self.pending.load(Ordering::Relaxed)
            && let Some(index) = state.new.pop_front().or_else(|| state.old.pop_front())
        {
            let flow = &mut state.flows[index];
            let Some((at, packet)) = flow.packets.pop_front() else { continue };
            state.queued -= 1;
            flow.bytes -= packet.len();
            // `fq_codel_dq_legacy`.
            let delay = now - at;
            let min_delay = *flow.min_delay.insert(flow.min_delay.map_or(delay, |min| min.min(delay)));
            if now >= flow.update_at {
                flow.delay_high = min_delay > TARGET_DELAY;
                flow.update_at = now + UPDATE_INTERVAL;
                flow.min_delay = None;
            }
            flow.delay_high &= !flow.packets.is_empty();
            flow.dequeued_at = (!flow.packets.is_empty()).then_some(now);
            if flow.held && !flow.delay_high {
                flow.held = false;
                self.released.notify_one();
            }
            if !flow.packets.is_empty() {
                state.old.push_back(index);
            }
            state.socket.push_back(packet);
        }
        if !state.socket.is_empty() {
            self.readable.notify_one();
        }
    }

    fn read(&self) -> Option<Vec<u8>> {
        let state = &mut *self.state.lock().unwrap();
        let packet = state.socket.pop_front();
        self.fill_socket(state, Instant::now());
        packet
    }

    /// Whether the flow must wait before it sends new data.
    pub(super) fn holds(&self, id: u16) -> bool {
        self.state.lock().unwrap().flows.iter().any(|flow| flow.id == id && flow.held)
    }

    /// Waits until a held flow can send again.
    pub(super) async fn released(&self) {
        self.released.notified().await;
    }

    /// The reader of the daemon (`Reader::forward` in `bridge.rs`). Without `backpressure` it reads as fast as it can, as
    /// the reader of Android.
    pub(super) async fn forward(self: Arc<Self>, sender: QuicWgConnPacketSender, backpressure: bool) {
        let mut batch = Vec::with_capacity(BATCH);
        // The period of `Pending`: its start, the packets that the tunnel got in it, and if the tunnel was full in it.
        let (mut since, mut packets, mut full) = (Instant::now(), 0, false);
        loop {
            let mut waited = false;
            let mut room = loop {
                match sender.room() {
                    _ if !backpressure => break usize::MAX,
                    0 => {
                        waited = true;
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                    room => break room,
                }
            };
            let mut empty = false;
            while batch.len() < BATCH && room > 0 {
                let Some(packet) = self.read() else {
                    empty = true;
                    break;
                };
                room = room.saturating_sub(packet.len());
                batch.push(packet);
            }
            let time = since.elapsed();
            if time > PENDING_PERIOD * 2 {
                (since, packets, full) = (Instant::now(), 0, false);
            }
            packets += batch.len();
            full |= waited || room == 0;
            if self.by_rate && (PENDING_PERIOD..=PENDING_PERIOD * 2).contains(&time) {
                let in_time = (packets as u128 * PENDING_TIME.as_micros()).div_ceil(time.as_micros()) as usize;
                let pending = in_time.clamp(1, MAX_PENDING_PACKETS);
                self.pending.store(if full { pending } else { MAX_PENDING_PACKETS }, Ordering::Relaxed);
                (since, packets, full) = (Instant::now(), 0, false);
            }
            if !batch.is_empty() {
                sender.send(batch.iter().map(Vec::as_slice));
                batch.clear();
            }
            if empty {
                self.readable.notified().await;
            } else {
                tokio::task::yield_now().await;
            }
        }
    }
}
