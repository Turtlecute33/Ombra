//! Small WireGuard messages share a QUIC packet (Ombra patch P4, E1; without padding P7; a lone message P11).
//!
//! With `pad_to_mtu`, quinn pads every packet to the MTU, so each small message, like an inner TCP ACK during a
//! download, costs a full-size packet on the uplink. quinn packs all datagrams that are queued when it builds a packet
//! into that packet, so small messages wait here for at most 2 ms, or until the next one would not fit into the same
//! packet, and then go to quinn together. Every packet keeps its full size.
//!
//! Without padding, each inner TCP ACK of a download was its own QUIC packet: on a phone about 1600 packets per second
//! for 60 Mbit/s, with about 1.5 % of them lost and each loss a congestion event. With the batches, the uplink had half
//! the packets and almost no losses, and one download stream ran at 100 to 150 Mbit/s instead of 60 (Ombra device test,
//! 2026-10-22).
//!
//! Only the messages that follow another one within 2 ms wait. A message after a quiet moment, like a TCP SYN, a DNS
//! query or a voice frame, goes at once. With padding, the wait of such a message only added delay: it went alone in a
//! padded packet after the 2 ms anyway. Without the wait, the idle RTT with padding fell from about 23.5 to 20 ms, and a
//! download needed the same uplink (Ombra device test, 2026-10-23).
//!
//! All messages of one `send` call after a quiet moment go at once (Ombra patch P26): quinn has them all before it
//! builds a packet, so they share packets without a wait. The first packet after a second of silence comes with a
//! liveness probe in the same call, and before this it waited the 2 ms behind that probe.
//!
//! On macOS the wait follows the path (Ombra patch P58): it is a twelfth of the round-trip time to the relay, from 0.5
//! to 2 ms, and it counts from the last packet that went out, not from the first message that waits. With the 2 ms, a
//! small packet waited up to 3.7 ms during a download, because the timer has steps of 1 ms and macOS ends it a quarter
//! late: this was most of the delay that the client adds to a tunnel with a ping of 11 ms. A fixed short wait is not
//! safe: with 0.5 ms, the padded packets of a 25 Mbit/s download filled an uplink of 10 Mbit/s, and the ping was 214 ms
//! in place of 17. With this rule, a queue on the uplink makes the round-trip time longer, and the wait with it, up to
//! the 2 ms of before. As before, only the size of a message and the path set the wait, not what the message holds.
//! Android keeps the 2 ms: the uplink of a phone is often slow.
//!
//! On Android, "a quiet moment" is 2 ms without a small message (Ombra patch P69). Before, a full-size message also
//! ended the quiet moment, so during an upload each ping, DNS query, SYN and voice frame waited for the next full-size
//! message or for the timer, and then went alone in its own packet, as it does without the wait. macOS has its own rule
//! (P58), which was measured with the old meaning.

use crate::MAC_CLIENT;
use crate::tokio::AbortOnDrop;
use bytes::Bytes;
use smallvec::SmallVec;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;
use tokio::time::{Duration, Instant, sleep_until};

/// Messages of this size or larger go out at once: two of them do not fit into one packet.
const SMALL_MESSAGE_SIZE: usize = 600;

/// About one packet at the 1350-byte MTU, which has 1312 bytes of datagram room with an 8-byte connection ID, with
/// some room for longer connection IDs.
const BATCH_SIZE: usize = 1250;

const MAX_DELAY: Duration = Duration::from_millis(2);

/// The shortest wait on macOS (P58): it limits the number of padded packets on a very short path.
const MIN_DELAY: Duration = Duration::from_micros(500);

/// The part of the round-trip time that is the wait on macOS (P58). A larger number gives a shorter wait: with 16, a
/// download at 25 Mbit/s filled an uplink of 5 Mbit/s (ping 25 ms, with 12 it is 20 ms, with the 2 ms 19).
const RTT_PART: u32 = 12;

/// The DATAGRAM frame type and its 2-byte length, which each message adds to the packet.
const DATAGRAM_FRAME_OVERHEAD: usize = 3;

type Messages = SmallVec<[Bytes; 64]>;

/// Sends WireGuard messages on a QUIC connection, the small ones coalesced.
pub struct DatagramCoalescer {
    shared: Arc<Shared>,
    _flush_task: AbortOnDrop,
}

struct Shared {
    conn: quinn::Connection,
    batch: Mutex<Batch>,
    batch_started: Notify,
}

impl DatagramCoalescer {
    pub fn spawn(conn: quinn::Connection) -> Self {
        let batch = Mutex::new(Batch { follows_path: MAC_CLIENT, ..Batch::default() });
        let shared = Arc::new(Shared { conn, batch, batch_started: Notify::new() });
        let flush_task = AbortOnDrop::spawn(flush_when_due(shared.clone()));
        Self { shared, _flush_task: flush_task }
    }

    /// Sends the messages in order, or holds them until more join them. `room` is quinn's `max_datagram_size` when the
    /// caller has it: one lock of quinn's connection less for each batch.
    pub fn send(&self, messages: impl IntoIterator<Item = Bytes>, room: Option<u16>) {
        let room = room.map(usize::from).unwrap_or_else(|| self.shared.conn.max_datagram_size().unwrap_or(0));
        let now = Instant::now();
        let mut ready = Messages::new();
        let mut batch = self.shared.batch.lock().unwrap();
        if batch.follows_path {
            batch.rtt = self.shared.conn.rtt();
        }
        let due_before = batch.due;
        batch.accept(messages, room, now, &mut ready);
        // Sent while the batch is locked, so that the flush task cannot send older messages after these.
        send_datagrams(&self.shared.conn, ready);
        // The flush task waits for `batch_started` only when it saw no batch. With a batch before this send, it wakes
        // at the time of that batch and reads `due` again.
        if due_before.is_none() && batch.due.is_some() {
            self.shared.batch_started.notify_one();
        }
    }
}

async fn flush_when_due(shared: Arc<Shared>) {
    loop {
        let due = shared.batch.lock().unwrap().due;
        match due {
            Some(due) => {
                sleep_until(due).await;
                let mut ready = Messages::new();
                let mut batch = shared.batch.lock().unwrap();
                batch.take_due(Instant::now(), &mut ready);
                send_datagrams(&shared.conn, ready);
            }
            // `notify_one` keeps the wakeup when the batch started before this waits.
            None => shared.batch_started.notified().await,
        }
    }
}

fn send_datagrams(conn: &quinn::Connection, messages: impl IntoIterator<Item = Bytes>) {
    for message in messages {
        if let Err(error) = conn.send_datagram(message) {
            rate_limited_log!(
                Duration::from_secs(1),
                tracing::error!(message_id = "8EkAaj9z", ?error, "error while sending quic datagram packet")
            );
        }
    }
}

/// The small messages that wait for more to share their packet.
#[derive(Default)]
struct Batch {
    messages: Messages,
    size: usize,
    due: Option<Instant>,
    /// When a message last went out.
    last_out: Option<Instant>,
    /// When a small message last went out (P69).
    last_small_out: Option<Instant>,
    /// macOS (P58): the wait follows `rtt` and counts from `last_out`.
    follows_path: bool,
    /// The round-trip time to the relay. Read only with `follows_path`.
    rtt: Duration,
}

impl Batch {
    /// The wait of the small messages.
    fn delay(&self) -> Duration {
        match self.follows_path {
            true => (self.rtt / RTT_PART).clamp(MIN_DELAY, MAX_DELAY),
            false => MAX_DELAY,
        }
    }

    /// Whether no message waits and no small one went out in the last 2 ms (macOS: no message in the last `delay`).
    fn is_quiet(&self, now: Instant) -> bool {
        let last_out = if self.follows_path { self.last_out } else { self.last_small_out };
        self.messages.is_empty() && last_out.is_none_or(|last_out| now.saturating_duration_since(last_out) >= self.delay())
    }

    /// The messages of one `send` call: after a quiet moment all go out at once (P26), else each one goes through
    /// [`Self::push`]. The messages that go out now are in `ready`, in order.
    fn accept(&mut self, messages: impl IntoIterator<Item = Bytes>, room: usize, now: Instant, ready: &mut Messages) {
        if !self.is_quiet(now) {
            return messages.into_iter().for_each(|message| self.push(message, room, now, ready));
        }
        ready.extend(messages);
        if !ready.is_empty() {
            self.last_out = Some(now);
        }
        if ready.iter().any(|message| message.len() < SMALL_MESSAGE_SIZE) {
            self.last_small_out = Some(now);
        }
    }

    /// Adds `message` when it is not quiet, and moves the messages that go out now to `ready`, in order. `room` is
    /// quinn's largest datagram: what one packet carries.
    fn push(&mut self, message: Bytes, room: usize, now: Instant, ready: &mut Messages) {
        if message.len() >= SMALL_MESSAGE_SIZE {
            self.take_all(now, ready);
            ready.push(message);
            return;
        }
        let size = message.len() + DATAGRAM_FRAME_OVERHEAD;
        if self.size + size > room.min(BATCH_SIZE) {
            self.take_all(now, ready);
        }
        if self.messages.is_empty() {
            let start = self.last_out.filter(|_| self.follows_path).unwrap_or(now);
            self.due = Some(start + self.delay());
        }
        self.messages.push(message);
        self.size += size;
    }

    fn take_due(&mut self, now: Instant, ready: &mut Messages) {
        if self.due.is_some_and(|due| due <= now) {
            self.take_all(now, ready);
        }
    }

    fn take_all(&mut self, now: Instant, ready: &mut Messages) {
        if !self.messages.is_empty() {
            self.last_small_out = Some(now);
        }
        ready.extend(self.messages.drain(..));
        self.size = 0;
        self.due = None;
        self.last_out = Some(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// quinn's largest datagram at the 1350-byte MTU with an 8-byte connection ID.
    const ROOM_AT_1350: usize = 1312;

    fn message(id: u8, len: usize) -> Bytes {
        Bytes::from(vec![id; len])
    }

    fn ids(messages: &Messages) -> Vec<u8> {
        messages.iter().map(|message| message[0]).collect()
    }

    /// A batch whose last message, a small one, went out at `last_out`.
    fn busy_since(last_out: Instant) -> Batch {
        Batch { last_out: Some(last_out), last_small_out: Some(last_out), ..Batch::default() }
    }

    #[test]
    fn small_messages_that_follow_closely_wait_2_ms() {
        let start = Instant::now();
        let mut batch = busy_since(start);
        let mut ready = Messages::new();
        for id in 0..3 {
            batch.push(
                message(id, 100),
                ROOM_AT_1350,
                start + Duration::from_micros(300 * u64::from(id)),
                &mut ready,
            );
        }
        assert!(ready.is_empty());
        assert_eq!(batch.due, Some(start + MAX_DELAY), "the first message sets the deadline");

        batch.take_due(start + Duration::from_micros(1999), &mut ready);
        assert!(ready.is_empty());
        batch.take_due(start + MAX_DELAY, &mut ready);
        assert_eq!(ids(&ready), [0, 1, 2]);
        assert_eq!(batch.due, None);
    }

    #[test]
    fn a_message_that_does_not_fit_sends_the_batch_and_starts_the_next() {
        let start = Instant::now();
        let later = start + Duration::from_millis(1);
        let mut batch = busy_since(start);
        let mut ready = Messages::new();
        // 12 messages of 100 bytes take 1236 bytes with their frame headers; a 13th does not fit into 1250.
        for id in 0..12 {
            batch.push(message(id, 100), ROOM_AT_1350, start, &mut ready);
        }
        assert!(ready.is_empty());
        batch.push(message(12, 100), ROOM_AT_1350, later, &mut ready);
        assert_eq!(ids(&ready), (0..12).collect::<Vec<_>>());
        assert_eq!(ids(&batch.messages), [12]);
        assert_eq!(batch.due, Some(later + MAX_DELAY));
    }

    #[test]
    fn a_large_message_goes_at_once_after_the_waiting_ones() {
        let start = Instant::now();
        let mut batch = busy_since(start);
        let mut ready = Messages::new();
        batch.push(message(0, 100), ROOM_AT_1350, start, &mut ready);
        batch.push(message(1, 599), ROOM_AT_1350, start, &mut ready);
        assert!(ready.is_empty());
        batch.push(message(2, SMALL_MESSAGE_SIZE), ROOM_AT_1350, start, &mut ready);
        assert_eq!(ids(&ready), [0, 1, 2]);
        assert!(batch.messages.is_empty());
        assert_eq!(batch.due, None);
    }

    #[test]
    fn it_is_quiet_2_ms_after_the_last_message_went_out() {
        let us = Duration::from_micros;
        let start = Instant::now();
        assert!(Batch::default().is_quiet(start), "nothing went out yet");

        let mut batch = busy_since(start);
        let mut ready = Messages::new();
        assert!(!batch.is_quiet(start + us(300)));
        batch.push(message(1, 100), ROOM_AT_1350, start + us(300), &mut ready);
        batch.push(message(2, 100), ROOM_AT_1350, start + us(600), &mut ready);
        assert!(ready.is_empty());
        let due = start + us(300) + MAX_DELAY;
        assert!(!batch.is_quiet(due + Duration::from_millis(10)), "messages wait");
        batch.take_due(due, &mut ready);
        assert_eq!(ids(&ready), [1, 2]);

        assert!(!batch.is_quiet(due + us(1999)), "still busy right after the batch went out");
        assert!(batch.is_quiet(due + MAX_DELAY), "quiet again");
    }

    /// Ombra patch P69: during an upload a lone small message goes at once, and small messages that follow closely
    /// still share a packet.
    #[test]
    fn during_an_upload_a_small_message_after_a_quiet_moment_goes_at_once() {
        let us = Duration::from_micros;
        let start = Instant::now();
        let mut batch = Batch::default();
        let mut ready = Messages::new();
        // Full-size messages each 300 us, as the calls of the TUN reader give them.
        for step in 0..10 {
            batch.accept([message(0, 1300)], ROOM_AT_1350, start + us(300 * step), &mut ready);
        }
        assert_eq!(ready.len(), 10);
        assert!(batch.is_quiet(start + us(3000)), "no small message went out");
        assert!(!Batch { follows_path: true, ..busy_since(start + us(2700)) }.is_quiet(start + us(3000)), "macOS");

        // The first small message goes at once, in the middle of the upload. The next ones wait for each other.
        ready.clear();
        batch.accept([message(1, 100)], ROOM_AT_1350, start + us(3000), &mut ready);
        assert_eq!(ids(&ready), [1]);
        ready.clear();
        assert!(!batch.is_quiet(start + us(3100)));
        batch.accept([message(2, 100)], ROOM_AT_1350, start + us(3100), &mut ready);
        batch.accept([message(3, 100)], ROOM_AT_1350, start + us(3200), &mut ready);
        assert!(ready.is_empty());
        // A full-size message takes them along, in order, and they count as small messages that went out.
        batch.accept([message(4, 1300)], ROOM_AT_1350, start + us(3300), &mut ready);
        assert_eq!(ids(&ready), [2, 3, 4]);
        assert!(!batch.is_quiet(start + us(5200)));
        assert!(batch.is_quiet(start + us(5300)));
    }

    #[test]
    fn on_macos_the_wait_follows_the_path_and_counts_from_the_last_packet() {
        let us = Duration::from_micros;
        let start = Instant::now();
        let on_path = |rtt_ms| Batch { follows_path: true, rtt: Duration::from_millis(rtt_ms), ..busy_since(start) };
        assert_eq!(on_path(0).delay(), MIN_DELAY);
        assert_eq!(on_path(12).delay(), us(1000));
        assert_eq!(on_path(60).delay(), MAX_DELAY, "a slow path, or a full uplink");
        assert_eq!(Batch { follows_path: false, ..on_path(12) }.delay(), MAX_DELAY, "Android");

        let mut batch = on_path(12);
        let mut ready = Messages::new();
        assert!(!batch.is_quiet(start + us(999)));
        assert!(batch.is_quiet(start + us(1000)));
        batch.push(message(0, 100), ROOM_AT_1350, start + us(700), &mut ready);
        batch.push(message(1, 100), ROOM_AT_1350, start + us(900), &mut ready);
        assert!(ready.is_empty());
        assert_eq!(batch.due, Some(start + us(1000)), "not 1 ms after the first message");
        batch.take_due(start + us(1000), &mut ready);
        assert_eq!(ids(&ready), [0, 1]);

        // The uplink fills while messages wait: they keep their time, and the next ones wait longer.
        batch.push(message(2, 100), ROOM_AT_1350, start + us(1100), &mut ready);
        batch.rtt = Duration::from_millis(60);
        batch.push(message(3, 100), ROOM_AT_1350, start + us(1200), &mut ready);
        assert_eq!(batch.due, Some(start + us(2000)));
        batch.take_due(start + us(2000), &mut ready);
        batch.push(message(4, 100), ROOM_AT_1350, start + us(2100), &mut ready);
        assert_eq!(batch.due, Some(start + us(4000)));
    }

    #[test]
    fn a_smaller_mtu_makes_smaller_batches() {
        let start = Instant::now();
        let mut batch = busy_since(start);
        let mut ready = Messages::new();
        // At the 1200-byte MTU quinn's largest datagram is 1162 bytes: 11 messages of 100 bytes fit, a 12th does not.
        for id in 0..12 {
            batch.push(message(id, 100), 1162, start, &mut ready);
        }
        assert_eq!(ids(&ready), (0..11).collect::<Vec<_>>());
        assert_eq!(ids(&batch.messages), [11]);
    }
}
