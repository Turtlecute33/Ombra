use crate::MAC_CLIENT;
use crate::wake_instant::WakeInstant;
use etherparse::{IcmpEchoHeader, Icmpv4Type, PacketBuilder, SlicedPacket, TransportSlice};
use rand::{RngCore, thread_rng};
use static_assertions::{const_assert, const_assert_ne};
use std::cmp::min;
use std::collections::VecDeque;
use std::net::Ipv4Addr;
use std::time::Duration;

const MAX_ALLOWED_LOST_PROBES: usize = 4;
const MAX_ALLOWED_LOST_PROBES_AFTER_SLEEP: usize = 0;
const BUSY_PING_PERIOD: Duration = Duration::from_secs(1);
const IDLE_PING_PERIOD: Duration = Duration::from_secs(55);
const_assert_ne!(
    0,
    crate::quicwg::QUIC_IDLE_TIMEOUT
        .saturating_sub(IDLE_PING_PERIOD)
        .saturating_sub(Duration::from_millis(4999))
        .as_millis()
);
/// Ombra patch P75, Android only: when the last packet of the tunnel is a data packet from the exit, WireGuard owes the
/// exit a keepalive, and sends it 10 s later (neptun `timers.rs`, `KEEPALIVE_TIMEOUT`): a second use of the radio for
/// the same exchange. The keepalive goes this long after that data packet, when nothing went out since.
const KEEPALIVE_AFTER: Duration = Duration::from_secs(1);
const MIN_PROBE_LOST_PERIOD: Duration = Duration::from_secs(1);
const MAX_PROBE_LOST_PERIOD: Duration = Duration::from_secs(30);
/// The check after a wake or a move, until a probe is answered (Ombra patch P55, on Android P67): a probe each 250 ms,
/// and the tunnel is dead when none of them has an answer 2 s after the first one on macOS, and 3 s on Android. The
/// Wi-Fi of a Mac works again about 0.4 s after the wake (system log, 2026-12-25), so the first probe is lost. With one
/// probe each second, as Android had until P67, a dead tunnel was also found after 2 s, but one that lives was kept only
/// when the network was back 1 s after the wake and neither of the two probes was lost. The radio of a phone can need 1
/// to 2 s, and a tunnel without a WireGuard session needs two round trips for its first answer, so Android waits 3 s.
const MIN_PROBE_LOST_PERIOD_AFTER_SLEEP: Duration = Duration::from_secs(if MAC_CLIENT { 2 } else { 3 });
/// The longest time until a probe of this check is lost. One answer that came late, for example 5 s after a stop of the
/// radio, makes the time of all probes long (`slowest_pongs`, 30 s at most), and a wake keeps these answers: without
/// this limit, a tunnel that is dead after the wake was found only after that time.
const MAX_PROBE_LOST_PERIOD_AFTER_SLEEP: Duration = Duration::from_secs(5);
const MIN_PING_PERIOD_AFTER_SLEEP: Duration = Duration::from_millis(250);
/// A poll of this check that comes so long after its time shows that the system did not run, for example a phone that
/// went to sleep again before the answer came. The probes from before prove nothing then, and the check starts again.
const LATE_POLL: Duration = Duration::from_secs(1);
const SLOW_PONG_WINDOW: u32 = 100;
/// Ombra patch P4 (B1 guard 2): with the MTU floor, every 10th busy probe is a large one.
const LARGE_PROBE_INTERVAL: u32 = 10;
const MAX_LARGE_PROBES_LOST_IN_A_ROW: usize = 3;
/// After a rebind with the MTU floor, every second one of this many busy probes is large (Ombra patch P4, D1): the new
/// path is not tested for full-size packets. That gives the [`MAX_LARGE_PROBES_LOST_IN_A_ROW`] losses that end the
/// tunnel in about 6 s, not 30 s.
const BUSY_PROBES_WITH_LARGE_CHECKS_AFTER_REBIND: u32 = 6;
const_assert!(2 * MAX_LARGE_PROBES_LOST_IN_A_ROW == 6);
/// More than the probes of the longest probe lost period (30 s at one busy probe per second) plus the allowed losses.
const MAX_OUTSTANDING_PROBES: usize = 64;

/// A wake sends no probe when packets came from the exit in this time: the tunnel is alive, and the probe only uses the
/// radio, for example when the user looks at the lock screen during a download.
const WAKE_COOLDOWN: Duration = Duration::from_secs(3);

// Randomly generated value to reliably distinguish our probes from other pings
const PROBE_PREFIX: &[u8; 32] = b"obs-ping\x75\xf8\xb9\x47\x4b\xe1\x61\xeb\x1c\xb1\xeb\x5e\xc0\x6c\xde\xb7\xa1\x1b\x7b\xe5\x85\xca\x3a\x95";

pub struct LivenessChecker {
    next_id_seq: u32,
    mtu: u16,
    /// The size of the large probes, or `None` when the tunnel sends only small ones. With the MTU floor, quinn never
    /// lowers the MTU, so a path that drops full-size packets while small ones pass is found only by these probes.
    large_probe_mtu: Option<u16>,
    busy_probes_since_large_probe: u32,
    large_probes_lost_in_a_row: usize,
    src_ip: Ipv4Addr,
    dst_ip: Ipv4Addr,
    sent_user_traffic_since_last_ping: bool,
    /// The last probe went out in one call with user packets (Ombra patch P75).
    probe_with_user_packets: bool,
    /// The last time that a packet went to the relay: a user packet, a probe or a WireGuard message (P75).
    last_tx_at: Option<WakeInstant>,
    /// The last time that a data packet came from the exit: a packet for the apps or the answer of a probe (P75).
    last_data_rx_at: Option<WakeInstant>,
    /// The keepalive for the data packets from the exit went out before the time of WireGuard (P75), and no user packet
    /// and no probe went out since.
    keepalive_paid: bool,
    /// Probes sent after the last packet from the exit (Ombra patch P4, C4).
    probes_sent_since_received_traffic: usize,
    /// Whether a packet from the exit proves that the tunnel works (C4). Not after a rebind until a probe is answered:
    /// quinn reads the old socket until a packet comes on the new one, and the relay can send there while the new path
    /// is dead.
    traffic_proves_life: bool,
    /// Busy probes left of [`BUSY_PROBES_WITH_LARGE_CHECKS_AFTER_REBIND`].
    busy_probes_with_large_checks: u32,
    is_waking: bool,
    last_rx_at: Option<WakeInstant>,
    /// The last time that a packet went to the relay or came from the exit, on the clock that goes on while the system
    /// sleeps. It stays over a wake and a move.
    last_exchange_at: Option<WakeInstant>,
    /// The relay closes a connection this long after the last packet of the client. `None`: no such time is known.
    relay_forgets_after: Option<Duration>,
    /// At a wake or a move, the last packet was so long ago that the relay has no connection any more.
    relay_forgot: bool,
    outstanding_pongs: VecDeque<SentPing>,
    last_ping_sent_at: Option<WakeInstant>,
    slowest_pongs: VecDeque<ReceivedPong>,
    /// The time that the last poll gave for the next one.
    next_poll_at: Option<WakeInstant>,
}

struct SentPing {
    sent_at: WakeInstant,
    id_seq: u32,
    payload: Vec<u8>,
    large: bool,
}

impl LivenessChecker {
    /// Whether some busy probes are large (B1 guard 2).
    #[cfg(test)]
    pub(crate) fn checks_large_probes(&self) -> bool {
        self.large_probe_mtu.is_some()
    }

    pub fn new(mtu: u16, large_probe_mtu: Option<u16>, client_ip: Ipv4Addr, ping_target_ip: Ipv4Addr) -> Self {
        Self {
            next_id_seq: 0,
            mtu,
            large_probe_mtu,
            busy_probes_since_large_probe: 0,
            large_probes_lost_in_a_row: 0,
            src_ip: client_ip,
            dst_ip: ping_target_ip,
            sent_user_traffic_since_last_ping: false,
            probe_with_user_packets: false,
            last_tx_at: None,
            last_data_rx_at: None,
            keepalive_paid: false,
            probes_sent_since_received_traffic: 0,
            traffic_proves_life: true,
            busy_probes_with_large_checks: 0,
            is_waking: false,
            last_rx_at: None,
            last_exchange_at: None,
            relay_forgets_after: None,
            relay_forgot: false,
            outstanding_pongs: Default::default(),
            last_ping_sent_at: None,
            slowest_pongs: Default::default(),
            next_poll_at: None,
        }
    }

    /// The relay closes the connection `time` after the last packet of the client: the idle timeout of QUIC (RFC 9000,
    /// section 10.1), which counts on the clock of the relay, also while this system sleeps. The timers of quinn stop in a
    /// sleep, so quinn itself does not see it. macOS (Ombra Mac): after a sleep of two times `time`, the tunnel is dead at
    /// the wake, with no wait for the probes ([`MIN_PROBE_LOST_PERIOD_AFTER_SLEEP`]), so the next connect starts that
    /// much sooner (Ombra patch P65, on Android P67).
    pub fn with_relay_timeout(mut self, time: Duration) -> Self {
        self.relay_forgets_after = Some(time);
        self
    }

    /// Call when a WireGuard message goes to the relay that this type does not see: a handshake or a keepalive. It also
    /// keeps the connection open at the relay.
    pub fn sent_wg_message(&mut self, now: WakeInstant) {
        self.sent_to_relay(now);
    }

    /// A packet goes to the relay now. The first one after a time without a packet shows a sleep: see
    /// [`Self::see_if_the_relay_forgot`]. A tunnel that is awake sends a probe each 55 s at least.
    fn sent_to_relay(&mut self, now: WakeInstant) {
        self.see_if_the_relay_forgot(now);
        self.last_exchange_at = Some(now);
        self.last_tx_at = Some(now);
    }

    /// Call for each batch with a data packet from the exit: a packet for the apps or the answer of a probe, not a
    /// handshake message and not a keepalive (Ombra patch P75).
    pub fn received_data(&mut self) {
        self.received_data_at(WakeInstant::now());
    }

    fn received_data_at(&mut self, now: WakeInstant) {
        self.last_data_rx_at = Some(now);
    }

    /// The answer of a probe came into a tunnel without traffic: no other probe waits for its answer, the probe did not
    /// go out with user packets, and no user packet went out since. Then nothing else answers the exit, and the
    /// WireGuard keepalive can go at once (Ombra patch P75).
    pub fn is_quiet(&self) -> bool {
        !self.probe_with_user_packets && !self.sent_user_traffic_since_last_ping && self.outstanding_pongs.is_empty()
    }

    /// The exit sent the last data packet [`KEEPALIVE_AFTER`] ago or earlier, and nothing went out since: the
    /// WireGuard keepalive goes now, not 10 s after that packet (Ombra patch P75). Only one time until the next user
    /// packet or probe: a stream that only comes in gets its keepalives from WireGuard, each 10 s, as before.
    pub fn keepalive_is_due(&self) -> bool {
        self.keepalive_is_due_at(WakeInstant::now())
    }

    fn keepalive_is_due_at(&self, now: WakeInstant) -> bool {
        !MAC_CLIENT
            && !self.keepalive_paid
            && self.last_data_rx_at.is_some_and(|rx| {
                self.last_tx_at.is_none_or(|tx| rx > tx) && now.saturating_duration_since(rx) >= KEEPALIVE_AFTER
            })
    }

    /// Call when the keepalive of [`Self::is_quiet`] or [`Self::keepalive_is_due`] goes out.
    pub fn paid_keepalive(&mut self) {
        self.paid_keepalive_at(WakeInstant::now());
    }

    fn paid_keepalive_at(&mut self, now: WakeInstant) {
        self.sent_to_relay(now);
        self.keepalive_paid = true;
    }

    /// The relay has no connection any more, so the next poll ends the tunnel. The caller can poll at once.
    pub fn relay_forgot(&self) -> bool {
        self.relay_forgot
    }

    /// Before a packet to the relay, a wake or a move changes the times. Two times the timeout: the relay starts its
    /// time again one time, when it sends its first packet after the last one of the client, for example a packet of a
    /// server for an open connection that comes in the sleep. That packet is at most one timeout later, so after two of
    /// them the connection is closed in each case. Not only at a wake: after a sleep, a packet of an app or the probe
    /// of the idle tunnel often goes out before the system tells the wake, and that packet would hide the sleep.
    fn see_if_the_relay_forgot(&mut self, now: WakeInstant) {
        if let (Some(timeout), Some(at)) = (self.relay_forgets_after, self.last_exchange_at)
            && now.saturating_duration_since(at) >= timeout * 2
        {
            self.relay_forgot = true;
        }
    }

    fn probe_lost_period(&self) -> Duration {
        let (min, max) = if self.is_waking {
            (MIN_PROBE_LOST_PERIOD_AFTER_SLEEP, MAX_PROBE_LOST_PERIOD_AFTER_SLEEP)
        } else {
            (MIN_PROBE_LOST_PERIOD, MAX_PROBE_LOST_PERIOD)
        };
        self.twice_the_slowest_rtt().clamp(min, max)
    }

    /// Zero without a pong.
    fn twice_the_slowest_rtt(&self) -> Duration {
        self.slowest_pongs.front().map(|pong| pong.rtt * 2).unwrap_or_default()
    }

    /// Whether no probe was answered since the last wake or move.
    pub fn is_waking(&self) -> bool {
        self.is_waking
    }

    // returns the number of likely lost probes, as well as when the next one would be considered lost
    fn lost_probe_count_and_time_of_next_loss(&self, now: WakeInstant) -> (usize, Option<WakeInstant>) {
        let probe_lost_period = self.probe_lost_period();
        for (i, outstanding_pong) in self.outstanding_pongs.iter().enumerate() {
            let expires_at = outstanding_pong.sent_at + probe_lost_period;
            if expires_at > now {
                return (self.without_probes_before_received_traffic(i), Some(expires_at));
            }
        }
        (self.without_probes_before_received_traffic(self.outstanding_pongs.len()), None)
    }

    /// A packet from the exit proves that the tunnel worked after the probes sent before it, so of the `lost_probes`
    /// oldest outstanding probes only those sent after it count. Probes share the datagram queue with bulk data, and
    /// on a slow uplink they can wait longer than the lost period while the tunnel works (Ombra patch P4, C4).
    fn without_probes_before_received_traffic(&self, lost_probes: usize) -> usize {
        let probes_before_received_traffic = self.outstanding_pongs.len().saturating_sub(self.probes_sent_since_received_traffic);
        lost_probes.saturating_sub(probes_before_received_traffic)
    }

    /// Call for each packet (or batch of packets) from the exit.
    pub fn received_traffic(&mut self) {
        let now = WakeInstant::now();
        self.last_exchange_at = Some(now);
        if self.traffic_proves_life {
            self.probes_sent_since_received_traffic = 0;
            self.last_rx_at = Some(now);
        }
    }

    // Call when sending a packet that does not originate from the liveness checker. May return a packet for sending.
    #[must_use = "may return a packet, which needs to be sent"]
    pub fn sent_traffic(&mut self) -> Option<Vec<u8>> {
        self.sent_traffic_at(WakeInstant::now())
    }

    fn sent_traffic_at(&mut self, now: WakeInstant) -> Option<Vec<u8>> {
        self.sent_to_relay(now);
        self.keepalive_paid = false;
        if self.last_ping_sent_at.is_none_or(|last_ping| now > last_ping + BUSY_PING_PERIOD) {
            // Ping is overdue. Don't wait for next poll call.
            tracing::info!(message_id = "k5jg6f3w", "liveness checker sent_traffic returning packet");
            let probe = self.send_ping(now, true);
            self.probe_with_user_packets = true;
            return Some(probe);
        }
        self.sent_user_traffic_since_last_ping = true;
        None
    }

    /// [`Self::wake`], but no probe when packets came from the exit in the last [`WAKE_COOLDOWN`].
    #[must_use = "the returned packet needs to be sent"]
    pub fn maybe_wake(&mut self) -> Option<Vec<u8>> {
        let now = WakeInstant::now();
        if self.traffic_proves_life && !self.is_waking && self.last_rx_at.is_some_and(|at| now.saturating_duration_since(at) < WAKE_COOLDOWN) {
            return None;
        }
        Some(self.wake())
    }

    // Call after sleep. Reduces the number of lost probes needed to classify as dead until a probe succeeded. Returns a packet for sending.
    #[must_use = "the returned packet needs to be sent"]
    pub fn wake(&mut self) -> Vec<u8> {
        self.wake_at(WakeInstant::now())
    }

    fn wake_at(&mut self, now: WakeInstant) -> Vec<u8> {
        tracing::info!(message_id = "OsZ6HBJO", "liveness checker wake called");
        // Reset state to force an "aggressive" liveness check when the user wakes the device.
        // - Higher risk of broken connection after sleep.
        // - Likely chance that something will use the network (we probably woke for a reason).
        self.see_if_the_relay_forgot(now);
        // A wake soon after a rebind must keep its guards until a probe is answered.
        // The slowest pongs also stay: on a slow mobile network the time until a probe counts as lost stays long.
        let (traffic_proves_life, busy_probes_with_large_checks) = (self.traffic_proves_life, self.busy_probes_with_large_checks);
        let (last_exchange_at, relay_forgets_after, relay_forgot) = (self.last_exchange_at, self.relay_forgets_after, self.relay_forgot);
        let slowest_pongs = std::mem::take(&mut self.slowest_pongs);
        // The numbers of the probes go on: the list of the slowest answers forgets an answer by the distance of its
        // number. With numbers from 0 again, one slow answer after a wake stayed over each later wake, and the checks
        // then sent one probe each second in place of four.
        let next_id_seq = self.next_id_seq;
        *self = Self::new(self.mtu, self.large_probe_mtu, self.src_ip, self.dst_ip);
        self.next_id_seq = next_id_seq;
        self.traffic_proves_life = traffic_proves_life;
        self.busy_probes_with_large_checks = busy_probes_with_large_checks;
        self.slowest_pongs = slowest_pongs;
        (self.last_exchange_at, self.relay_forgets_after, self.relay_forgot) = (last_exchange_at, relay_forgets_after, relay_forgot);
        self.is_waking = true;
        // The first poll comes at once, or with the next run of the timer of before, at most this much later. One that
        // comes late shows a system that slept again after this wake.
        self.next_poll_at = Some(now + BUSY_PING_PERIOD);
        // Immediately test connection after wake.
        self.send_ping(now, false)
    }

    /// Call after a move to a new socket (Ombra patch P4, D1): as [`Self::wake`], and the new path gets the large probes
    /// sooner. With `old_socket_reads` (QUIC), packets from the exit prove nothing until a probe is answered. Returns a
    /// packet for sending.
    #[must_use = "the returned packet needs to be sent"]
    pub fn rebind(&mut self, old_socket_reads: bool) -> Vec<u8> {
        self.rebind_at(WakeInstant::now(), old_socket_reads)
    }

    fn rebind_at(&mut self, now: WakeInstant, old_socket_reads: bool) -> Vec<u8> {
        let probe = self.wake_at(now);
        // A new network has a different RTT.
        self.slowest_pongs.clear();
        self.traffic_proves_life = !old_socket_reads;
        if self.large_probe_mtu.is_some() {
            self.busy_probes_with_large_checks = BUSY_PROBES_WITH_LARGE_CHECKS_AFTER_REBIND;
        }
        probe
    }

    pub fn poll(&mut self) -> LivenessCheckerPoll {
        self.poll_at(WakeInstant::now())
    }

    fn poll_at(&mut self, now: WakeInstant) -> LivenessCheckerPoll {
        if self.relay_forgot {
            tracing::error!(
                message_id = "Gd4mWq8Z",
                "liveness checker poll returning Dead: no packet for longer than the idle timeout of the relay"
            );
            return LivenessCheckerPoll::Dead;
        }
        // The system did not run since the probes of the check after a wake or a move went out: their answers could
        // not come, or wait in the socket. A new probe starts the check again, with its full time.
        if self.is_waking
            && self
                .next_poll_at
                .take()
                .is_some_and(|planned| now.saturating_duration_since(planned) > LATE_POLL)
        {
            tracing::info!(message_id = "Lp4sWk7N", "liveness checker poll came late, starting the check again");
            self.outstanding_pongs.clear();
            self.probes_sent_since_received_traffic = 0;
            return LivenessCheckerPoll::SendPacket(self.send_ping(now, false));
        }
        let (lost_probes, next_probe_loss) = self.lost_probe_count_and_time_of_next_loss(now);
        let max_lost_probes = if self.is_waking {
            MAX_ALLOWED_LOST_PROBES_AFTER_SLEEP
        } else {
            MAX_ALLOWED_LOST_PROBES
        };
        if lost_probes > max_lost_probes {
            tracing::error!(
                message_id = "2sonYhc2",
                lost_probes,
                max_lost_probes,
                "liveness checker poll returning Dead"
            );
            return LivenessCheckerPoll::Dead;
        }
        if self.large_probes_lost_in_a_row >= MAX_LARGE_PROBES_LOST_IN_A_ROW {
            tracing::error!(
                message_id = "Hn3vKq8T",
                large_probes_lost_in_a_row = self.large_probes_lost_in_a_row,
                "liveness checker poll returning LargeProbesLost: the path drops full-size packets"
            );
            return LivenessCheckerPoll::LargeProbesLost;
        }

        let ping_period = if self.is_waking {
            // On a slow path not faster than the answers come, because each probe can carry a new handshake.
            self.twice_the_slowest_rtt().clamp(MIN_PING_PERIOD_AFTER_SLEEP, BUSY_PING_PERIOD)
        } else if self.sent_user_traffic_since_last_ping || lost_probes != 0 || self.slowest_pongs.is_empty() {
            // Also until the first answer of a new tunnel. A packet from the exit takes a lost probe out of the count
            // (C4), and the exit sends such packets into a tunnel that connected again with the same key. The connect
            // waits for the first answer, so with the idle period a lost first probe held it for 55 s.
            BUSY_PING_PERIOD
        } else {
            IDLE_PING_PERIOD
        };
        tracing::info!(
            message_id = "KZjNGhxu",
            lost_probes,
            max_lost_probes,
            since_last_ping_ms = self.last_ping_sent_at.map(|i| now.saturating_duration_since(i).as_millis()),
            until_next_probe_loss_ms = next_probe_loss.map(|i| i.saturating_duration_since(now).as_millis()),
            ping_period_ms = ping_period.as_millis(),
            "liveness checker probe loss ok"
        );

        if self.last_ping_sent_at.is_none_or(|last_ping| last_ping + ping_period <= now) {
            tracing::info!(message_id = "7UnUaqos", "liveness checker poll returning SendPacket",);
            // No large probe before the first answer after a wake or a move: with a probe each 250 ms (P55), three of them would be
            // lost before the network works, and guard 2 would take that for a small MTU.
            let busy = self.sent_user_traffic_since_last_ping && !self.is_waking;
            return LivenessCheckerPoll::SendPacket(self.send_ping(now, busy));
        }

        const_assert!(BUSY_PING_PERIOD.as_nanos() <= IDLE_PING_PERIOD.as_nanos());
        let mut next_poll = now + BUSY_PING_PERIOD;
        if let Some(next_probe_loss) = next_probe_loss {
            next_poll = min(next_poll, next_probe_loss)
        }
        if let Some(last_ping_sent_at) = self.last_ping_sent_at {
            next_poll = min(next_poll, last_ping_sent_at + ping_period)
        }
        tracing::info!(
            message_id = "Yd79pARH",
            until_next_poll_ms = next_poll.saturating_duration_since(now).as_millis(),
            "liveness checker poll returning AliveUntil",
        );
        self.next_poll_at = Some(next_poll);
        LivenessCheckerPoll::AliveUntil(next_poll)
    }

    // Checks if a packet is an expected probe response and returns the probe latency if it is.
    // Only an IPv4 packet with protocol 1 (ICMP) can be a pong: all other packets skip the clock and the parser.
    pub fn process_potential_probe_response(&mut self, packet: &[u8]) -> Option<Duration> {
        if !(packet.len() >= 20 && packet[0] >> 4 == 4 && packet[9] == 1) {
            return None;
        }
        self.process_potential_probe_response_at(packet, WakeInstant::now())
    }

    fn process_potential_probe_response_at(&mut self, packet: &[u8], now: WakeInstant) -> Option<Duration> {
        let ip = SlicedPacket::from_ip(packet).ok()?;
        let Some(TransportSlice::Icmpv4(icmp)) = ip.transport else { return None };
        let pong_id_seq = {
            let Icmpv4Type::EchoReply(IcmpEchoHeader { id, seq }) = icmp.icmp_type() else {
                return None;
            };
            let id = id.to_be_bytes();
            let seq = seq.to_be_bytes();
            u32::from_be_bytes([id[0], id[1], seq[0], seq[1]])
        };
        if !icmp.payload().starts_with(PROBE_PREFIX) {
            return None;
        }
        let last_sent_id_seq = self.next_id_seq.wrapping_sub(1);
        let mut matched_pong_index = None;
        for (i, SentPing { payload, id_seq, .. }) in self.outstanding_pongs.iter().enumerate() {
            if payload == icmp.payload() && *id_seq == pong_id_seq {
                matched_pong_index = Some(i);
                break;
            }
        }
        if let Some(matched_pong_index) = matched_pong_index {
            let sent_at = self.outstanding_pongs[matched_pong_index].sent_at;
            let probe_rtt = now.checked_duration_since(sent_at).unwrap_or_default();
            self.update_slowest_pongs_list(pong_id_seq, probe_rtt);
            self.count_large_probe_losses(matched_pong_index);
            self.outstanding_pongs.drain(0..=matched_pong_index);
            tracing::info!(
                message_id = "ETUFSKaF",
                pong_id_seq,
                last_sent_id_seq,
                ?probe_rtt,
                outstanding_pongs_len = self.outstanding_pongs.len(),
                slowest_pongs_len = self.slowest_pongs.len(),
                slowest_pong_rtt = ?self.slowest_pongs.front().map(|p|p.rtt),
                "received liveness checker pong"
            );
            self.is_waking = false;
            self.traffic_proves_life = true;
            Some(probe_rtt)
        } else {
            tracing::info!(
                message_id = "tDMDB46X",
                pong_id_seq,
                last_sent_id_seq,
                "ignoring liveness checker pong with unrecognized payload"
            );
            None
        }
    }

    // Maintain list of the slow pongs (high rtt) with these requirements:
    // - must correspond to any of the last SLOW_PONG_WINDOW sent pings
    // - no more recent pong was slower
    // - in order of respective sent ping (oldest first)
    fn update_slowest_pongs_list(&mut self, id_seq: u32, rtt: Duration) {
        while self
            .slowest_pongs
            .front()
            .is_some_and(|oldest| id_seq.wrapping_sub(oldest.id_seq) > SLOW_PONG_WINDOW)
        {
            self.slowest_pongs.pop_front();
        }
        while self.slowest_pongs.back().is_some_and(|newest| newest.rtt <= rtt) {
            self.slowest_pongs.pop_back();
        }
        self.slowest_pongs.push_back(ReceivedPong { id_seq, rtt });
    }

    /// Probes sent before the answered one count as lost. Large ones lost while a small one returns mean that the path
    /// drops full-size packets; an answered large one shows that it does not.
    fn count_large_probe_losses(&mut self, answered_index: usize) {
        if self.outstanding_pongs[answered_index].large {
            self.large_probes_lost_in_a_row = 0;
        } else {
            self.large_probes_lost_in_a_row += self.outstanding_pongs.range(..answered_index).filter(|ping| ping.large).count();
        }
    }

    fn next_probe_is_large(&mut self, busy: bool) -> bool {
        if !busy || self.large_probe_mtu.is_none() {
            return false;
        }
        if self.busy_probes_with_large_checks > 0 {
            self.busy_probes_with_large_checks -= 1;
            return self.busy_probes_with_large_checks % 2 == 0;
        }
        self.busy_probes_since_large_probe += 1;
        let large = self.busy_probes_since_large_probe >= LARGE_PROBE_INTERVAL;
        if large {
            self.busy_probes_since_large_probe = 0;
        }
        large
    }

    /// `busy`: the probe is sent because the tunnel carries user traffic.
    fn send_ping(&mut self, now: WakeInstant, busy: bool) -> Vec<u8> {
        self.sent_to_relay(now);
        let large = self.next_probe_is_large(busy);
        let size = self.large_probe_mtu.filter(|_| large).unwrap_or(self.mtu);
        self.last_ping_sent_at = Some(now);
        self.probes_sent_since_received_traffic += 1;
        self.sent_user_traffic_since_last_ping = false;
        self.probe_with_user_packets = false;
        self.keepalive_paid = false;

        let id_seq = self.next_id_seq;
        self.next_id_seq += 1;
        let id_seq_bytes = id_seq.to_be_bytes();
        let id = u16::from_be_bytes(id_seq_bytes[0..2].try_into().unwrap());
        let seq = u16::from_be_bytes(id_seq_bytes[2..4].try_into().unwrap());
        let builder = PacketBuilder::ipv4(self.src_ip.octets(), self.dst_ip.octets(), 255).icmpv4_echo_request(id, seq);
        let overhead = builder.size(0);
        debug_assert_eq!(overhead, 28);
        let mut payload: Vec<u8> = vec![0; usize::from(size) - overhead];
        payload[0..32].copy_from_slice(PROBE_PREFIX);
        thread_rng().fill_bytes(&mut payload[32..]);
        let total_size = builder.size(payload.len());
        debug_assert_eq!(total_size, usize::from(size));
        let mut packet = Vec::<u8>::with_capacity(total_size);
        builder.write(&mut packet, &payload).unwrap();

        self.outstanding_pongs.push_back(SentPing { sent_at: now, id_seq, payload, large });
        self.forget_oldest_probes_before_received_traffic();
        packet
    }

    /// Packets from the exit keep a tunnel alive whose probes get no answer (C4), so without a limit the outstanding
    /// probes would grow by one each second. Probes sent before the last packet from the exit never count as lost, so
    /// the oldest of them go first, and the loss count stays the same.
    fn forget_oldest_probes_before_received_traffic(&mut self) {
        let probes_before_received_traffic = self.outstanding_pongs.len().saturating_sub(self.probes_sent_since_received_traffic);
        let excess = self.outstanding_pongs.len().saturating_sub(MAX_OUTSTANDING_PROBES);
        self.outstanding_pongs.drain(..excess.min(probes_before_received_traffic));
    }
}

#[must_use = "this `LivenessCheckerPoll` may need to be handled"]
#[derive(Debug)]
pub enum LivenessCheckerPoll {
    Dead,
    /// Large probes were lost while small ones returned (Ombra patch P4, B1 guard 2).
    LargeProbesLost,
    AliveUntil(WakeInstant),
    SendPacket(Vec<u8>),
}

struct ReceivedPong {
    id_seq: u32,
    rtt: Duration,
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT_IP: Ipv4Addr = Ipv4Addr::new(10, 64, 0, 2);
    const GATEWAY_IP: Ipv4Addr = Ipv4Addr::new(10, 64, 0, 1);
    const SMALL: u16 = 100;
    const LARGE: u16 = 1280;

    fn pong(probe: &[u8]) -> Vec<u8> {
        let ip = SlicedPacket::from_ip(probe).unwrap();
        let Some(TransportSlice::Icmpv4(icmp)) = ip.transport else {
            panic!("probe is not ICMPv4")
        };
        let Icmpv4Type::EchoRequest(IcmpEchoHeader { id, seq }) = icmp.icmp_type() else {
            panic!("probe is not an echo request")
        };
        let mut reply = Vec::new();
        PacketBuilder::ipv4(GATEWAY_IP.octets(), CLIENT_IP.octets(), 64)
            .icmpv4_echo_reply(id, seq)
            .write(&mut reply, icmp.payload())
            .unwrap();
        reply
    }

    #[test]
    fn tcp_and_ipv6_packets_are_no_probe_response() {
        let mut checker = LivenessChecker::new(1280, None, CLIENT_IP, GATEWAY_IP);
        let mut tcp = Vec::new();
        PacketBuilder::ipv4(GATEWAY_IP.octets(), CLIENT_IP.octets(), 64)
            .tcp(443, 50000, 1, 1000)
            .write(&mut tcp, b"data")
            .unwrap();
        assert_eq!(checker.process_potential_probe_response(&tcp), None);
        let mut ipv6 = Vec::new();
        PacketBuilder::ipv6([1; 16], [2; 16], 64)
            .udp(53, 50000)
            .write(&mut ipv6, b"data")
            .unwrap();
        assert_eq!(checker.process_potential_probe_response(&ipv6), None);
        assert_eq!(checker.process_potential_probe_response(&[]), None);
    }

    /// Sends user traffic for `seconds`, so one busy probe goes out per second, and answers the probes that `answer`
    /// accepts. Returns the sizes of all probes and the time at the end.
    fn busy_tunnel(
        checker: &mut LivenessChecker,
        start: WakeInstant,
        seconds: u32,
        mut answer: impl FnMut(&[u8]) -> bool,
    ) -> (Vec<usize>, WakeInstant) {
        let mut now = start;
        let mut sizes = Vec::new();
        for _ in 0..seconds {
            now = now + Duration::from_millis(1001);
            let Some(probe) = checker.sent_traffic_at(now) else { continue };
            sizes.push(probe.len());
            if answer(&probe) {
                assert!(
                    checker
                        .process_potential_probe_response_at(&pong(&probe), now + Duration::from_millis(20))
                        .is_some()
                );
            }
        }
        (sizes, now)
    }

    fn is_large(probe: &[u8]) -> bool {
        probe.len() == usize::from(LARGE)
    }

    /// A checker of a tunnel whose first probe has its answer, as each connected tunnel.
    fn connected(start: WakeInstant) -> LivenessChecker {
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(start) else { panic!("no first probe") };
        assert!(checker.process_potential_probe_response_at(&pong(&probe), start + Duration::from_millis(20)).is_some());
        checker.received_data_at(start + Duration::from_millis(20));
        checker
    }

    /// Ombra patch P75: the keepalive goes with the answer of a probe only when nothing else will answer the exit.
    #[test]
    fn a_tunnel_is_quiet_when_the_answer_of_its_only_probe_comes_and_no_user_packet_went_out() {
        let start = WakeInstant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut checker = connected(start);
        assert!(checker.is_quiet());
        // The probe of the idle tunnel, from the poll.
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(at(55_000)) else { panic!("no idle probe") };
        assert!(!checker.is_quiet(), "a probe is open");
        assert!(checker.process_potential_probe_response_at(&pong(&probe), at(55_020)).is_some());
        assert!(checker.is_quiet());
        // A probe that goes out in one call with user packets: the apps can answer the exit themselves.
        let probe = checker.sent_traffic_at(at(60_000)).expect("a probe with the first user packet");
        assert!(checker.process_potential_probe_response_at(&pong(&probe), at(60_020)).is_some());
        assert!(!checker.is_quiet());
        // The probe of a second later, after the last user packet: its answer ends the exchange.
        assert!(checker.sent_traffic_at(at(60_100)).is_none());
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(at(61_000)) else { panic!("no probe after user traffic") };
        assert!(checker.process_potential_probe_response_at(&pong(&probe), at(61_020)).is_some());
        assert!(checker.is_quiet());
        // A user packet after the probe: not quiet.
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(at(120_000)) else { panic!("no idle probe") };
        assert!(checker.sent_traffic_at(at(120_010)).is_none());
        assert!(checker.process_potential_probe_response_at(&pong(&probe), at(120_020)).is_some());
        assert!(!checker.is_quiet());
        // Two probes of the check after a wake: only the answer of the last one.
        let first = checker.wake_at(at(200_000));
        let LivenessCheckerPoll::SendPacket(second) = checker.poll_at(at(200_250)) else { panic!("no second probe") };
        assert!(checker.process_potential_probe_response_at(&pong(&first), at(200_300)).is_some());
        assert!(!checker.is_quiet());
        assert!(checker.process_potential_probe_response_at(&pong(&second), at(200_320)).is_some());
        assert!(checker.is_quiet());
    }

    /// Ombra patch P75: an exchange that ends with a data packet from the exit gets its keepalive 1 s later, one time.
    #[test]
    fn the_keepalive_is_due_a_second_after_the_last_data_packet_from_the_exit() {
        let start = WakeInstant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let phone = !MAC_CLIENT;
        let mut checker = connected(start);
        // The answer of the first probe is such a packet.
        assert!(!checker.keepalive_is_due_at(at(900)));
        assert_eq!(checker.keepalive_is_due_at(at(1020)), phone);
        checker.paid_keepalive_at(at(1020));
        assert!(!checker.keepalive_is_due_at(at(5000)));
        // A request of an app with its probe, and the answer. No more packet of the app.
        let _ = checker.sent_traffic_at(at(10_000));
        checker.received_data_at(at(10_030));
        assert!(!checker.keepalive_is_due_at(at(10_500)));
        assert_eq!(checker.keepalive_is_due_at(at(11_030)), phone);
        // The app answers in time: its packet is the answer for the exit.
        let _ = checker.sent_traffic_at(at(11_000));
        assert!(!checker.keepalive_is_due_at(at(12_000)));
        // A stream that only comes in: one keepalive before its time, the next ones are those of WireGuard.
        checker.received_data_at(at(20_000));
        assert_eq!(checker.keepalive_is_due_at(at(21_000)), phone);
        checker.paid_keepalive_at(at(21_000));
        checker.received_data_at(at(22_000));
        assert!(!checker.keepalive_is_due_at(at(30_000)));
        // The next probe ends that: the tunnel takes part in an exchange again.
        let _ = checker.send_ping(at(60_000), false);
        checker.received_data_at(at(60_020));
        assert_eq!(checker.keepalive_is_due_at(at(61_020)), phone);
        // A WireGuard message of the timers after the data packet (a keepalive, a handshake) pays too.
        checker.sent_wg_message(at(61_030));
        assert!(!checker.keepalive_is_due_at(at(62_000)));
    }

    #[test]
    fn test_probe_packet_size() {
        let mut checker = LivenessChecker::new(SMALL, None, Ipv4Addr::LOCALHOST, Ipv4Addr::LOCALHOST);
        assert_eq!(checker.send_ping(WakeInstant::now(), true).len(), usize::from(SMALL));
    }

    #[test]
    fn every_tenth_busy_probe_is_large_with_the_floor() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let (sizes, now) = busy_tunnel(&mut checker, WakeInstant::now(), 30, |_| true);
        assert_eq!(sizes.len(), 30);
        let large: Vec<usize> = sizes
            .iter()
            .enumerate()
            .filter(|(_, size)| **size == usize::from(LARGE))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(large, [9, 19, 29]);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));

        // Idle probes and the probe after a wake are small.
        assert_eq!(checker.send_ping(now, false).len(), usize::from(SMALL));
        assert_eq!(checker.wake().len(), usize::from(SMALL));

        let mut without_floor = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let (sizes, _) = busy_tunnel(&mut without_floor, WakeInstant::now(), 30, |_| true);
        assert!(sizes.iter().all(|size| *size == usize::from(SMALL)));
    }

    #[test]
    fn three_large_probes_lost_while_small_ones_return() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        // The third large probe is sent at second 30 and counts as lost when the small one after it returns.
        let (_, now) = busy_tunnel(&mut checker, WakeInstant::now(), 30, |probe| !is_large(probe));
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        let (_, now) = busy_tunnel(&mut checker, now, 1, |probe| !is_large(probe));
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::LargeProbesLost));
    }

    #[test]
    fn an_answered_large_probe_resets_the_large_probe_losses() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let mut large_probes = 0;
        // Large probes 1, 2, 4 and 5 are lost, the third returns.
        let (_, now) = busy_tunnel(&mut checker, WakeInstant::now(), 51, |probe| {
            if !is_large(probe) {
                return true;
            }
            large_probes += 1;
            large_probes == 3
        });
        assert_eq!(large_probes, 5);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
    }

    #[test]
    fn packets_from_the_exit_keep_the_tunnel_alive_while_probes_are_lost() {
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let mut now = WakeInstant::now();
        for _ in 0..20 {
            now = now + Duration::from_millis(1001);
            assert!(checker.sent_traffic_at(now).is_some());
            checker.received_traffic();
            assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        }
        // The exit goes quiet: dead once more than 4 probes sent after its last packet are lost.
        let (_, now) = busy_tunnel(&mut checker, now, 5, |_| false);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        let (_, now) = busy_tunnel(&mut checker, now, 1, |_| false);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::Dead));
    }

    #[test]
    fn unanswered_probes_stay_few_while_the_exit_sends_packets() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let mut now = WakeInstant::now();
        for _ in 0..1000 {
            now = now + Duration::from_millis(1001);
            assert!(checker.sent_traffic_at(now).is_some());
            checker.received_traffic();
            assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
            assert!(checker.outstanding_pongs.len() <= MAX_OUTSTANDING_PROBES);
        }
        // The probes after the last packet from the exit still count.
        let (_, now) = busy_tunnel(&mut checker, now, 5, |_| false);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        let (_, now) = busy_tunnel(&mut checker, now, 1, |_| false);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::Dead));
    }

    /// The time until the check after a wake or a move says dead, when no probe gets an answer while the apps send and
    /// packets come from the exit.
    fn dead_after_with_traffic(checker: &mut LivenessChecker, start: WakeInstant) -> Duration {
        let mut now = start;
        while now.saturating_duration_since(start) < Duration::from_secs(60) {
            let _ = checker.sent_traffic_at(now);
            checker.received_traffic();
            match checker.poll_at(now) {
                LivenessCheckerPoll::SendPacket(_) => {}
                LivenessCheckerPoll::AliveUntil(next) => now = next,
                LivenessCheckerPoll::Dead => return now.saturating_duration_since(start),
                LivenessCheckerPoll::LargeProbesLost => unreachable!("no large probes"),
            }
        }
        panic!("not dead after 60 s");
    }

    #[test]
    fn after_a_rebind_packets_from_the_exit_prove_nothing_until_a_probe_returns() {
        let near = |time: Duration, expected: Duration| time.abs_diff(expected) < Duration::from_millis(50);
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let mut now = WakeInstant::now();
        // From the old socket: the relay still sends to the old address.
        let _ = checker.rebind_at(now, true);
        let time = dead_after_with_traffic(&mut checker, now);
        assert!(near(time, MIN_PROBE_LOST_PERIOD_AFTER_SLEEP), "{time:?}");

        // A wake (screen on) before the first answer keeps the guard.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.rebind_at(now, true);
        let _ = checker.wake_at(now);
        let time = dead_after_with_traffic(&mut checker, now);
        assert!(near(time, MIN_PROBE_LOST_PERIOD_AFTER_SLEEP), "{time:?}");

        // An answered probe shows that the new path works; then packets from the exit count again.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let probe = checker.rebind_at(now, true);
        assert!(checker.process_potential_probe_response_at(&pong(&probe), now).is_some());
        for _ in 0..20 {
            now = now + Duration::from_millis(1001);
            assert!(checker.sent_traffic_at(now).is_some());
            checker.received_traffic();
            assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        }

        // A new socket that replaced the old one (Speed mode): packets from the exit count at once.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.rebind_at(now, false);
        for _ in 0..5 {
            now = now + Duration::from_millis(1001);
            assert!(checker.sent_traffic_at(now).is_some());
            checker.received_traffic();
            assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        }
    }

    #[test]
    fn after_a_rebind_with_the_floor_full_size_losses_end_the_tunnel_in_about_6_s() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let probe = checker.rebind(true);
        assert!(!is_large(&probe));
        let start = WakeInstant::now();
        assert!(checker.process_potential_probe_response_at(&pong(&probe), start).is_some());
        let (sizes, now) = busy_tunnel(&mut checker, start, 6, |probe| !is_large(probe));
        let large: Vec<usize> = sizes
            .iter()
            .enumerate()
            .filter(|(_, size)| **size == usize::from(LARGE))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(large, [1, 3, 5]);
        // The third large probe counts as lost when the small one after it returns.
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::AliveUntil(_)));
        let (_, now) = busy_tunnel(&mut checker, now, 1, |probe| !is_large(probe));
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::LargeProbesLost));

        // Then every tenth busy probe is large again.
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let _ = checker.rebind_at(start, true);
        let (sizes, _) = busy_tunnel(&mut checker, start, 26, |_| true);
        let large: Vec<usize> = sizes
            .iter()
            .enumerate()
            .filter(|(_, size)| **size == usize::from(LARGE))
            .map(|(i, _)| i)
            .collect();
        assert_eq!(large, [1, 3, 5, 15, 25]);
    }

    #[test]
    fn all_probes_lost_is_dead_not_large_probes_lost() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let (_, now) = busy_tunnel(&mut checker, WakeInstant::now(), 10, |_| false);
        assert!(matches!(checker.poll_at(now), LivenessCheckerPoll::Dead));
    }

    #[test]
    fn a_wake_sends_no_probe_soon_after_packets_from_the_exit() {
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        assert!(checker.maybe_wake().is_some(), "no packet yet");
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        checker.received_traffic();
        assert!(checker.maybe_wake().is_none());
        // After a rebind the old socket's packets prove nothing.
        let _ = checker.rebind(true);
        checker.received_traffic();
        assert!(checker.maybe_wake().is_some());
    }

    #[test]
    fn wake_preserves_slowest_pongs_while_rebind_clears_them() {
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let start = WakeInstant::now();
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(start) else {
            panic!("expected probe");
        };
        // Twice this time is more than the shortest time of the check after a wake, on macOS and on Android.
        let high_rtt = Duration::from_millis(1800);
        assert!(checker.process_potential_probe_response_at(&pong(&probe), start + high_rtt).is_some());
        assert_eq!(checker.probe_lost_period(), high_rtt * 2);

        let _ = checker.wake();
        assert_eq!(checker.probe_lost_period(), high_rtt * 2, "wake keeps adapted RTT");

        let _ = checker.rebind(true);
        assert_eq!(
            checker.probe_lost_period(),
            MIN_PROBE_LOST_PERIOD_AFTER_SLEEP,
            "rebind resets RTT for new network"
        );
    }

    /// Without padding, an app that sends all the time, and a network that works only 1.6 s after the move: the lost probes
    /// must not look like a small MTU.
    #[test]
    fn after_a_move_no_large_probe_goes_before_the_first_answer() {
        let mut checker = LivenessChecker::new(SMALL, Some(LARGE), CLIENT_IP, GATEWAY_IP);
        let _ = checker.rebind(true);
        let start = WakeInstant::now();
        let (mut now, mut answered) = (start, false);
        while now.saturating_duration_since(start) < Duration::from_secs(4) {
            let _ = checker.sent_traffic_at(now);
            match checker.poll_at(now) {
                LivenessCheckerPoll::SendPacket(probe) if now.saturating_duration_since(start) >= Duration::from_millis(1600) => {
                    answered |= checker.process_potential_probe_response_at(&pong(&probe), now).is_some();
                }
                LivenessCheckerPoll::SendPacket(_) => {}
                LivenessCheckerPoll::AliveUntil(next) => now = next,
                end @ (LivenessCheckerPoll::Dead | LivenessCheckerPoll::LargeProbesLost) => panic!("{end:?}"),
            }
        }
        assert!(answered);
    }

    /// Ombra patch P55: the number of probes and the time from a wake until the tunnel is dead, without an answer.
    fn probes_until_dead(checker: &mut LivenessChecker, wake: WakeInstant) -> (usize, Duration) {
        let (mut now, mut probes) = (wake, 1);
        loop {
            match checker.poll_at(now) {
                LivenessCheckerPoll::SendPacket(_) => probes += 1,
                LivenessCheckerPoll::AliveUntil(next) => now = next,
                LivenessCheckerPoll::Dead => return (probes, now.saturating_duration_since(wake)),
                LivenessCheckerPoll::LargeProbesLost => unreachable!("no large probes"),
            }
        }
    }

    /// After a night of sleep, the relay closed the connection hours ago. The time of the probes only made the wait for
    /// the next connect longer.
    #[test]
    fn after_a_sleep_of_two_idle_timeouts_the_tunnel_is_dead_at_the_wake() {
        const TIMEOUT: Duration = Duration::from_secs(600);
        let checker = || LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP).with_relay_timeout(TIMEOUT);
        let start = WakeInstant::now();
        let is_dead = |checker: &mut LivenessChecker, now| matches!(checker.poll_at(now), LivenessCheckerPoll::Dead);

        // Each kind of packet to the relay, then a sleep of 20 minutes.
        for send in [
            (|checker, at| drop(checker.sent_traffic_at(at))) as fn(&mut LivenessChecker, WakeInstant),
            |checker, at| drop(checker.send_ping(at, false)),
            |checker, at| checker.sent_wg_message(at),
        ] {
            let (mut slept, wake) = (checker(), start + TIMEOUT * 2);
            send(&mut slept, start);
            let _ = slept.wake_at(wake);
            assert!(is_dead(&mut slept, wake));
            // A move to another network changes nothing.
            let _ = slept.rebind_at(wake + Duration::from_secs(1), true);
            assert!(is_dead(&mut slept, wake + Duration::from_secs(1)));

            // A shorter sleep: the relay can still have the connection, so the probes decide.
            let (mut napped, wake) = (checker(), start + (TIMEOUT * 2 - Duration::from_secs(5)));
            send(&mut napped, start);
            let _ = napped.wake_at(wake);
            let (probes, time) = probes_until_dead(&mut napped, wake);
            assert!(probes == PROBES_OF_THE_CHECK && time > CHECK - Duration::from_millis(100), "{probes} probes, {time:?}");
        }

        // The wake comes after the first packet: a packet of an app, the probe of the idle tunnel or a WireGuard message
        // goes out as soon as the system runs again, before the system tells the wake.
        for send in [
            (|checker, at| drop(checker.sent_traffic_at(at))) as fn(&mut LivenessChecker, WakeInstant),
            |checker, at| drop(checker.poll_at(at)),
            |checker, at| checker.sent_wg_message(at),
        ] {
            let (mut slept, wake) = (checker(), start + TIMEOUT * 2);
            let _ = slept.sent_traffic_at(start);
            assert!(matches!(slept.poll_at(start), LivenessCheckerPoll::AliveUntil(_)));
            send(&mut slept, wake);
            assert!(slept.relay_forgot());
            assert!(is_dead(&mut slept, wake));
            let _ = slept.wake_at(wake + Duration::from_millis(300));
            assert!(is_dead(&mut slept, wake + Duration::from_millis(300)));
        }
        // A tunnel that is awake and idle sends its probe each 55 s, so it is never dead by this rule.
        let mut idle = checker();
        let (probe, mut now) = (idle.send_ping(start, false), start);
        assert!(idle.process_potential_probe_response_at(&pong(&probe), start).is_some());
        while now.saturating_duration_since(start) < TIMEOUT * 3 {
            match idle.poll_at(now) {
                LivenessCheckerPoll::SendPacket(probe) => assert!(idle.process_potential_probe_response_at(&pong(&probe), now).is_some()),
                LivenessCheckerPoll::AliveUntil(next) => now = next,
                end @ (LivenessCheckerPoll::Dead | LivenessCheckerPoll::LargeProbesLost) => panic!("{end:?}"),
            }
        }

        // The system comes back on another network.
        let mut moved = checker();
        moved.sent_wg_message(start);
        let _ = moved.rebind_at(start + TIMEOUT * 2, true);
        assert!(is_dead(&mut moved, start + TIMEOUT * 2));

        // A packet from the exit also shows a connection that the relay has.
        let (mut heard, wake) = (checker(), WakeInstant::now() + (TIMEOUT * 2 - Duration::from_secs(5)));
        heard.sent_wg_message(start);
        heard.received_traffic();
        let _ = heard.wake_at(wake);
        assert!(!is_dead(&mut heard, wake));

        // Without the time of the relay (TCP/TLS and Speed mode), and without a packet before, the probes decide.
        let mut other = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        other.sent_wg_message(start);
        let _ = other.wake_at(start + TIMEOUT * 2);
        assert!(!is_dead(&mut other, start + TIMEOUT * 2));
        let mut new = checker();
        let _ = new.wake_at(start + TIMEOUT * 2);
        assert!(!is_dead(&mut new, start + TIMEOUT * 2));
    }

    /// The time of the check after a wake or a move, and its probes: one each 250 ms.
    const CHECK: Duration = MIN_PROBE_LOST_PERIOD_AFTER_SLEEP;
    const PROBES_OF_THE_CHECK: usize = if MAC_CLIENT { 8 } else { 12 };

    #[test]
    fn after_a_wake_a_probe_goes_each_250_ms_until_the_tunnel_is_dead() {
        let near = |time: Duration, expected: Duration| time.abs_diff(expected) < Duration::from_millis(50);
        let start = WakeInstant::now();
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.wake_at(start);
        let (probes, time) = probes_until_dead(&mut checker, start);
        assert!(probes == PROBES_OF_THE_CHECK && near(time, CHECK), "{probes} probes, {time:?}");

        // An answer to any of them ends the check: the next probe is the idle one.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.wake_at(start);
        let mut now = start;
        let probe = loop {
            match checker.poll_at(now) {
                LivenessCheckerPoll::SendPacket(probe) if now.saturating_duration_since(start) >= Duration::from_millis(1700) => break probe,
                LivenessCheckerPoll::SendPacket(_) => {}
                LivenessCheckerPoll::AliveUntil(next) => now = next,
                end @ (LivenessCheckerPoll::Dead | LivenessCheckerPoll::LargeProbesLost) => panic!("{end:?}"),
            }
        };
        assert!(checker.process_potential_probe_response_at(&pong(&probe), now).is_some());
        assert!(!checker.is_waking());
        assert!(matches!(
            checker.poll_at(now + Duration::from_secs(5)),
            LivenessCheckerPoll::AliveUntil(_)
        ));

        // On a slow path, the probes and the end wait for the time that the answers took before.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        checker.update_slowest_pongs_list(0, Duration::from_millis(1200));
        let _ = checker.wake_at(start);
        let (probes, time) = probes_until_dead(&mut checker, start);
        assert!(probes == 3 && near(time, CHECK.max(Duration::from_millis(2400))), "{probes} probes, {time:?}");

        // A slow answer after a wake leaves the list of the slowest answers as each other one: 100 probes later.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let probe = checker.wake_at(start);
        assert!(checker.process_potential_probe_response_at(&pong(&probe), start + Duration::from_millis(1500)).is_some());
        let mut now = start;
        for _ in 0..=SLOW_PONG_WINDOW {
            now = now + Duration::from_secs(2);
            let probe = checker.wake_at(now);
            assert!(checker.process_potential_probe_response_at(&pong(&probe), now + Duration::from_millis(20)).is_some());
        }
        assert_eq!(checker.twice_the_slowest_rtt(), Duration::from_millis(40));

        // One answer that came very late before the wake does not make the check that long.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        checker.update_slowest_pongs_list(0, Duration::from_secs(8));
        let _ = checker.wake_at(start);
        let (_, time) = probes_until_dead(&mut checker, start);
        assert!(near(time, MAX_PROBE_LOST_PERIOD_AFTER_SLEEP), "{time:?}");
    }

    /// A phone wakes for a moment (the end of Doze with the screen off) and sleeps again before the answer of the probe
    /// comes. At the next run of the timers, minutes later, the probe from before must not end the tunnel.
    #[test]
    fn a_poll_that_comes_late_starts_the_check_after_a_wake_again() {
        let start = WakeInstant::now();
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.wake_at(start);
        assert!(matches!(checker.poll_at(start), LivenessCheckerPoll::AliveUntil(_)));
        let later = start + Duration::from_secs(600);
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(later) else {
            panic!("no new probe")
        };
        assert!(matches!(checker.poll_at(later), LivenessCheckerPoll::AliveUntil(_)));
        assert!(checker.process_potential_probe_response_at(&pong(&probe), later + Duration::from_millis(40)).is_some());
        assert!(!checker.is_waking());

        // Without an answer, the check has its full time again.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.wake_at(start);
        assert!(matches!(checker.poll_at(start), LivenessCheckerPoll::AliveUntil(_)));
        assert!(matches!(checker.poll_at(later), LivenessCheckerPoll::SendPacket(_)));
        let (probes, time) = probes_until_dead(&mut checker, later);
        assert!(probes == PROBES_OF_THE_CHECK && time > CHECK - Duration::from_millis(100), "{probes} probes, {time:?}");

        // The same when the system slept before the first poll after the wake.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let _ = checker.wake_at(start);
        assert!(matches!(checker.poll_at(later), LivenessCheckerPoll::SendPacket(_)));

        // A tunnel that is not in this check keeps its count of lost probes.
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        let (_, now) = busy_tunnel(&mut checker, start, 10, |_| false);
        assert!(matches!(checker.poll_at(now + Duration::from_secs(600)), LivenessCheckerPoll::Dead));
    }

    /// A new tunnel to the same exit with the same key gets the packets of the connections of before. The connect waits
    /// for the first answer, and a probe that is lost must go again after 1 s, not after the idle period of 55 s.
    #[test]
    fn a_lost_first_probe_is_sent_again_while_the_exit_sends() {
        let start = WakeInstant::now();
        let mut checker = LivenessChecker::new(SMALL, None, CLIENT_IP, GATEWAY_IP);
        assert!(matches!(checker.poll_at(start), LivenessCheckerPoll::SendPacket(_)));
        checker.received_traffic();
        let now = start + Duration::from_millis(1100);
        let LivenessCheckerPoll::SendPacket(probe) = checker.poll_at(now) else {
            panic!("no second probe")
        };
        // After the first answer an idle tunnel has the idle period.
        assert!(checker.process_potential_probe_response_at(&pong(&probe), now).is_some());
        checker.received_traffic();
        assert!(matches!(
            checker.poll_at(now + Duration::from_secs(5)),
            LivenessCheckerPoll::AliveUntil(_)
        ));
    }
}
