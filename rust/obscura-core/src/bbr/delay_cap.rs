//! A limit of the congestion window by delay (Ombra patch P59).
//!
//! The bandwidth estimate of this BBR is one packet divided by the time between two ACK frames, so its window has no
//! real limit, and an upload fills each buffer of the path (`docs/research/speed-lab.md`, LAB-2). This limit keeps the
//! queue of our own packets short. It uses no model of the path, because each model needs the RTT that the path has
//! without our queue, and that RTT changes: the queue of a download, or a move to another network, makes the RTT longer
//! too. A window that is cut for such a delay only loses throughput. So each change of the window is a test:
//!
//! - The RTT is long and the link carries as much as before: the window goes down a step. When the queue is ours, the
//!   RTT falls with the window and the rate stays. If not, the step is undone, and the new RTT is the base for a time.
//! - The RTT is long and the link carries less than before: the window goes up a step. When the rate goes up with it,
//!   the delay is not ours. If not, the link is slower now.
//! - The RTT is short and the window is full: the window grows.
//!
//! A test tells something only when nothing else changed in its period. The rate of a radio link falls for some 10 ms
//! again and again (other stations, a scan), and then comes back by itself: in such a period the RTT is longer and the rate
//! is lower than the step can make them, or the rate is higher. Such a period counts as a delay that is not our queue, the
//! RTT with our queue becomes the base, and the limit is off for 2 to 16 s after each dip (`lab_dips`). With the cargo
//! feature `delay-cap-dips` (Ombra patch P64, `judge_through_dips`) such a step is undone and tells nothing.
//!
//! The inner TCP flows find their limit at the datagram queue of quinn, which drops the oldest packets, and no longer
//! at a full buffer of the network.

use std::time::{Duration, Instant};

/// The delay that our own queue can add: this, or a part of the base RTT when that is longer. The inner TCP flows need
/// a queue to keep the link full after they lose a packet, and Wi-Fi changes its rate all the time. It is not more than
/// the 10 ms after which the FQ-CoDel of a macOS interface starts to drop packets (`netstat -qq`). With 8 ms, an upload lost
/// more of its rate in the first second after the path became longer (56 % of the link in place of 79 %, model).
const MIN_QUEUE: Duration = Duration::from_millis(10);
const QUEUE_PER_RTT: f64 = 0.75;
/// A step down leaves this part of the queue that is allowed, but takes between 10 % and 20 % of the window. A smaller
/// step does not show in the RTT, and a larger one costs more when the delay is not our queue.
const QUEUE_AFTER_STEP: f64 = 0.75;
const STEP_DOWN: std::ops::RangeInclusive<f64> = 0.8..=0.9;
const STEP_UP: f64 = 1.25;
/// The rates of two periods count as different from this ratio on.
const SAME_RATE: f64 = 1.1;
/// A period measures at least this long, or one RTT.
const MIN_PERIOD: Duration = Duration::from_millis(50);
/// How long an RTT that is not our queue counts as the base, without a step down. The time doubles until a step down
/// makes the queue short without a loss of rate.
const FIRST_HOLD: Duration = Duration::from_secs(2);
/// The time without a step down after one whose period had a change of the link. The base RTT stays.
const AFTER_A_CHANGE: Duration = Duration::from_millis(250);
/// Ombra patch P64: the way to judge a step that a dip of the rate of the link does not confuse (`judge_through_dips`). It
/// is behind a cargo feature until a test on a real link: on a link with much jitter it costs rate (`lab_jitter`).
const THROUGH_DIPS: bool = cfg!(feature = "delay-cap-dips");
const MAX_HOLD: Duration = Duration::from_secs(16);
/// Below this rate (0.5 Mbit/s) there is no step down: [`MIN_CAP_PACKETS`] are then more than 0.3 s of data, and a
/// period has only some packets. Before Ombra patch P63 it was 4 Mbit/s, because a smaller window moved the queue into
/// the datagram queue of quinn (256 KiB, 0.7 s at 3 Mbit/s). The reader of the Mac daemon now keeps that queue short
/// (P60), and the packets wait in the kernel, where a small flow goes first. Lab (`lab_slow_mac`, 3 Mbit/s, 4 flows,
/// 2 runs for each side): the ping during an upload is about 133 ms in place of 465 ms, with the same rate.
const MIN_RATE: f64 = 62_500.0;
const MIN_CAP_PACKETS: u64 = 16;

#[derive(Clone, Debug)]
pub(super) struct DelayCap {
    /// The largest window. `u64::MAX`: no limit, until the first step down.
    cap: u64,
    min_rtt: Duration,
    /// The RTT without our queue: `min_rtt`, or the RTT that a step showed, until `hold`.
    base_rtt: Duration,
    hold: Option<Instant>,
    next_hold: Duration,
    /// The rate of the link, in bytes per second.
    best_rate: f64,
    last_rate: f64,
    step: Option<Step>,
    period: Period,
}

/// The change of the window that the current period tests, and what the period before it measured.
#[derive(Clone, Copy, Debug)]
enum Step {
    Up { cap: u64, rate: f64 },
    Down { cap: u64, rtt: Duration, rate: f64, part: f64 },
}

/// What the ACKs of the packets that were sent after `start` tell.
#[derive(Clone, Copy, Debug)]
struct Period {
    start: Option<Instant>,
    first_ack: Option<Instant>,
    min_rtt: Duration,
    acked_bytes: u64,
    /// The bytes that the connection had received at the first ACK.
    received_before: u64,
    /// The window was full.
    limited: bool,
}

impl Period {
    fn new(start: Option<Instant>) -> Self {
        Self { start, first_ack: None, min_rtt: Duration::MAX, acked_bytes: 0, received_before: 0, limited: false }
    }
}

impl DelayCap {
    pub(super) fn new() -> Self {
        Self {
            cap: u64::MAX,
            min_rtt: Duration::MAX,
            base_rtt: Duration::MAX,
            hold: None,
            next_hold: FIRST_HOLD,
            best_rate: 0.0,
            last_rate: 0.0,
            step: None,
            period: Period::new(None),
        }
    }

    #[cfg(all(test, not(feature = "phone")))]
    pub(super) fn with_limit(cap: u64) -> Self {
        Self { cap, ..Self::new() }
    }

    /// The limit, after the first step down.
    pub(super) fn window(&self) -> Option<u64> {
        (self.cap != u64::MAX).then_some(self.cap)
    }

    pub(super) fn on_ack(&mut self, now: Instant, sent: Instant) {
        let rtt = now.saturating_duration_since(sent);
        self.min_rtt = self.min_rtt.min(rtt);
        self.base_rtt = self.base_rtt.min(rtt);
        if self.period.start.is_none_or(|start| sent >= start) {
            self.period.min_rtt = self.period.min_rtt.min(rtt);
        }
    }

    /// The end of an ACK frame. `received` counts all bytes that the connection got until now.
    pub(super) fn on_end_acks(&mut self, now: Instant, acked: u64, in_flight: u64, received: u64, mtu: u64) {
        let period = &mut self.period;
        period.limited |= in_flight.saturating_add(acked) >= self.cap - self.cap / 10;
        if period.min_rtt == Duration::MAX {
            return;
        }
        let Some(first_ack) = period.first_ack else {
            (period.first_ack, period.received_before) = (Some(now), received);
            return;
        };
        period.acked_bytes += acked;
        let time = now - first_ack;
        if time < period.min_rtt.max(MIN_PERIOD) {
            return;
        }
        let period = std::mem::replace(period, Period::new(Some(now)));
        let rate = period.acked_bytes as f64 / time.as_secs_f64();
        self.end_period(now, &period, rate, received - period.received_before, mtu);
    }

    fn end_period(&mut self, now: Instant, period: &Period, rate: f64, received: u64, mtu: u64) {
        if self.hold.is_some_and(|hold| now >= hold) {
            self.hold = None;
            self.base_rtt = self.min_rtt;
        }
        let rtt = period.min_rtt;
        let last_rate = std::mem::replace(&mut self.last_rate, rate);
        let step = self.step.take();
        self.best_rate = self.best_rate.max(rate);
        // The download can fill the buffer in front of us then.
        let mostly_receives = received > period.acked_bytes;
        let queue = MIN_QUEUE.max(self.base_rtt.mul_f64(QUEUE_PER_RTT));
        let longest_rtt = self.base_rtt + queue;
        let is_short = rtt <= longest_rtt;
        let ended = match step {
            Some(step) if THROUGH_DIPS => self.judge_through_dips(now, step, rtt, rate, is_short, mostly_receives),
            Some(step) => self.judge(now, step, rtt, rate, is_short, mostly_receives),
            None => false,
        };
        // `LAB_CAP_TRACE=1`: one line for each period, for a lab run.
        #[cfg(test)]
        if std::env::var_os("LAB_CAP_TRACE").is_some() {
            static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            eprintln!(
                "CAP t={:.3} rtt={:.1} base={:.1} min={:.1} rate={:.2} best={:.2} cap_kb={} limited={} receives={} step={:?} ended={} hold={:?}",
                now.duration_since(*START.get_or_init(|| now)).as_secs_f64(),
                rtt.as_secs_f64() * 1e3,
                self.base_rtt.as_secs_f64() * 1e3,
                self.min_rtt.as_secs_f64() * 1e3,
                rate * 8e-6,
                self.best_rate * 8e-6,
                if self.cap == u64::MAX { 0 } else { self.cap / 1000 },
                u8::from(period.limited),
                u8::from(mostly_receives),
                step.map(|step| match step {
                    Step::Up { .. } => "up",
                    Step::Down { .. } => "down",
                }),
                u8::from(ended),
                self.hold.map(|hold| hold.saturating_duration_since(now).as_millis()),
            );
        }
        if ended {
            return;
        }
        if is_short {
            if period.limited {
                self.cap = scale(self.cap, longest_rtt.div_duration_f64(rtt).min(STEP_UP));
            }
            return;
        }
        if rate < MIN_RATE {
            // A limit from a faster or a nearer path must not keep the rate below this. Without this growth, the limit of a
            // slow near path stayed for ever after a move to a far one.
            if period.limited {
                self.cap = scale(self.cap, STEP_UP);
            }
            return;
        }
        if rate > last_rate * SAME_RATE {
            // The flows still grow into the link.
            return;
        }
        if rate * SAME_RATE < self.best_rate {
            self.step = Some(Step::Up { cap: self.cap, rate });
            self.cap = scale(self.cap, STEP_UP);
            return;
        }
        if mostly_receives {
            // The queue of a download becomes shorter when a step down holds back our ACKs. The step would look right,
            // and it would slow both directions. A window that is full grows, because the best rate can be that of the
            // ACKs alone: an upload that starts during the download would stay at the old window.
            if period.limited {
                self.cap = scale(self.cap, STEP_UP);
            }
            return;
        }
        if self.hold.is_some() {
            return;
        }
        let part = (self.base_rtt + queue.mul_f64(QUEUE_AFTER_STEP))
            .div_duration_f64(rtt)
            .clamp(*STEP_DOWN.start(), *STEP_DOWN.end());
        self.step = Some(Step::Down { cap: self.cap, rtt, rate, part });
        // The bytes that the path held, without those that it dropped.
        self.cap = ((rate * rtt.as_secs_f64() * part) as u64).max(MIN_CAP_PACKETS * mtu);
    }

    /// What the step of the period before tells (Ombra patch P59). True: the period needs no more work.
    fn judge(&mut self, now: Instant, step: Step, rtt: Duration, rate: f64, is_short: bool, mostly_receives: bool) -> bool {
        match step {
            Step::Down { cap, rtt: rtt_before, rate: rate_before, part } => {
                // Half of the effect that the step has when the queue is ours, or not.
                let half = (1.0 + part) / 2.0;
                if rate < rate_before * half || (!is_short && rtt > rtt_before.mul_f64(half)) {
                    self.cap = cap;
                    self.not_our_queue(now, rtt, mostly_receives);
                    return true;
                }
                if is_short {
                    self.next_hold = FIRST_HOLD;
                }
            }
            Step::Up { rate: rate_before, .. } if !is_short => {
                if rate > rate_before * SAME_RATE {
                    self.not_our_queue(now, rtt, mostly_receives);
                    return true;
                }
                self.best_rate = rate;
            }
            Step::Up { .. } => {}
        }
        false
    }

    /// The same for a link whose rate changes (Ombra patch P64, cargo feature `delay-cap-dips`): a step tells something
    /// only when nothing else changed in its period.
    fn judge_through_dips(&mut self, now: Instant, step: Step, rtt: Duration, rate: f64, is_short: bool, mostly_receives: bool) -> bool {
        match step {
            Step::Down { cap, rtt: rtt_before, rate: rate_before, part } => {
                // Half of the effect that the step has when the queue is ours, or not.
                let half = (1.0 + part) / 2.0;
                let (rtt_fell, rate_fell) = (rtt <= rtt_before.mul_f64(half), rate < rate_before * half);
                if is_short {
                    // The queue is gone with the step: it was ours, and the window stays. The rate can be lower for a
                    // moment, because the inner flows slow down when the tunnel holds their packets. In `judge`, a lower
                    // rate undoes such a step, the flows fill the path again, and the next step holds them again.
                    self.next_hold = FIRST_HOLD;
                } else if rate_fell || !rtt_fell {
                    self.cap = cap;
                    // A delay that is not our queue stays as it was, and the rate falls as the window or not at all. A
                    // longer RTT or a much lower rate is a change of the link in this period, for example a dip of a radio
                    // link: the step tells nothing, and the next one waits a moment.
                    if rtt <= rtt_before.mul_f64(SAME_RATE) && rate * SAME_RATE >= rate_before * part {
                        self.not_our_queue(now, rtt, mostly_receives);
                    } else {
                        self.hold = Some(now + AFTER_A_CHANGE);
                    }
                    return true;
                }
            }
            Step::Up { cap, rate: rate_before } if !is_short => {
                let rose = rate > rate_before * SAME_RATE;
                if rose && rate <= rate_before * STEP_UP * SAME_RATE {
                    // The window was the limit, as on a path that became longer. Up again at once, until the link carries
                    // what it did before. Then a step down tells if the delay is our queue. The end of a dip can look the
                    // same, so this is no proof that the delay is not ours.
                    if rate * SAME_RATE < self.best_rate {
                        self.step = Some(Step::Up { cap: self.cap, rate });
                        self.cap = scale(self.cap, STEP_UP);
                        return true;
                    }
                } else {
                    // No more rate: the link is slower now. Or more than the step can give: the rate of the link came back
                    // by itself, as after a dip. The larger window only makes the queue longer.
                    self.cap = cap;
                    if !rose {
                        self.best_rate = rate;
                    }
                }
            }
            Step::Up { .. } => {}
        }
        false
    }

    fn not_our_queue(&mut self, now: Instant, rtt: Duration, mostly_receives: bool) {
        self.base_rtt = rtt;
        self.hold = Some(now + self.next_hold);
        // The queue of a download is gone with the download.
        if !mostly_receives {
            self.next_hold = (self.next_hold * 2).min(MAX_HOLD);
        }
    }
}

/// `u64::MAX`, no limit, stays: a float that is too large becomes the largest `u64`.
fn scale(cap: u64, factor: f64) -> u64 {
    (cap as f64 * factor) as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    const PACKET: u64 = 1350;
    const RTT: Duration = Duration::from_millis(11);
    /// 400 Mbit/s.
    const FAST: f64 = 50e6;
    /// What the inner TCP flows have in flight when nothing limits them.
    const OFFERED: u64 = 4_000_000;

    /// An upload without an end over one link with a deep buffer.
    struct Upload {
        cap: DelayCap,
        now: Instant,
        link_free: Instant,
        /// The send time and the ACK time of each packet in flight.
        sent: VecDeque<(Instant, Instant)>,
        received: u64,
        /// What the apps send, in bytes per second. `None`: as much as the window takes.
        app_rate: Option<f64>,
        /// What the apps have in flight at most.
        offered: u64,
    }

    impl Upload {
        fn new() -> Self {
            let now = Instant::now();
            Self {
                cap: DelayCap::new(),
                now,
                link_free: now,
                sent: VecDeque::new(),
                received: 0,
                app_rate: None,
                offered: OFFERED,
            }
        }

        /// Runs for `time` on a link of `rate` bytes per second with `rtt`, while the connection receives `download`
        /// bytes per second. Returns the part of the link that the upload used and the longest delay of its queue.
        fn run(&mut self, time: Duration, rate: f64, rtt: Duration, download: f64) -> (f64, Duration) {
            const TICK: Duration = Duration::from_micros(500);
            let (end, mut acked_in_all, mut longest_queue, mut credit) = (self.now + time, 0, Duration::ZERO, 0.0);
            while self.now < end {
                self.now += TICK;
                self.received += (download * TICK.as_secs_f64()) as u64;
                let mut acked = 0;
                while let Some(&(sent, ack)) = self.sent.front()
                    && ack <= self.now
                {
                    self.sent.pop_front();
                    self.cap.on_ack(self.now, sent);
                    acked += PACKET;
                }
                if acked > 0 {
                    let in_flight = PACKET * self.sent.len() as u64;
                    self.cap.on_end_acks(self.now, acked, in_flight, self.received, PACKET);
                    acked_in_all += acked;
                }
                credit += self.app_rate.unwrap_or(f64::INFINITY) * TICK.as_secs_f64();
                while credit >= PACKET as f64 && PACKET * (self.sent.len() as u64 + 1) <= self.cap.window().unwrap_or(self.offered).min(self.offered)
                {
                    credit -= PACKET as f64;
                    self.link_free = self.link_free.max(self.now) + Duration::from_secs_f64(PACKET as f64 / rate);
                    longest_queue = longest_queue.max(self.link_free - self.now);
                    self.sent.push_back((self.now, self.link_free + rtt));
                }
            }
            (acked_in_all as f64 / (rate * time.as_secs_f64()), longest_queue)
        }

        /// The link carries nothing for `time`, as a radio link in a dip: each packet that waits in its queue gets to the
        /// other side that much later.
        #[cfg(feature = "delay-cap-dips")]
        fn stop(&mut self, time: Duration, rtt: Duration) {
            self.link_free = self.link_free.max(self.now) + time;
            for (_, ack) in &mut self.sent {
                if *ack > self.now + rtt {
                    *ack += time;
                }
            }
        }
    }

    const fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[cfg(feature = "delay-cap-dips")]
    const fn millis(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    /// A radio link stops for some 10 ms again and again, and then has its rate again. Before, the period of a stop looked as
    /// a path whose delay is not our queue: the limit was off for 2 to 16 s after each one, and the queue was as long as what
    /// the apps offer (0.6 s here).
    #[cfg(feature = "delay-cap-dips")]
    #[test]
    fn a_link_that_stops_for_a_moment_again_and_again_keeps_its_short_queue() {
        const STOP: Duration = millis(40);
        let rate = FAST / 8.0;
        let mut upload = Upload::new();
        upload.run(secs(20), rate, RTT, 0.0);
        let mut used_in_all = 0.0;
        for cycle in 0..20 {
            upload.stop(STOP, RTT);
            let (used, queue) = upload.run(millis(960), rate, RTT, 0.0);
            used_in_all += used * 0.96 / 20.0;
            // The packets of the stop itself wait that long.
            assert!(queue < STOP + millis(25), "cycle {cycle}: {queue:?}");
        }
        assert!(used_in_all > 0.9, "{used_in_all}");
        // No stop any more: the queue is short at once, and not only after a hold.
        let (used, queue) = upload.run(secs(1), rate, RTT, 0.0);
        assert!(used > 0.95, "{used}");
        assert!(queue < millis(25), "{queue:?}");
    }

    /// The rate of a radio link falls to a part for a moment, again and again.
    #[cfg(feature = "delay-cap-dips")]
    #[test]
    fn a_link_with_dips_of_its_rate_keeps_its_short_queue() {
        let rate = FAST / 8.0;
        let mut upload = Upload::new();
        upload.run(secs(20), rate, RTT, 0.0);
        for cycle in 0..40 {
            upload.run(millis(60), rate * 0.4, RTT, 0.0);
            let (_, queue) = upload.run(millis(440), rate, RTT, 0.0);
            assert!(queue < millis(80), "cycle {cycle}: {queue:?}");
        }
        let (used, queue) = upload.run(secs(1), rate, RTT, 0.0);
        assert!(used > 0.95, "{used}");
        assert!(queue < millis(25), "{queue:?}");
    }

    /// Without the limit the queue is 4 MB: 69 ms at 400 Mbit/s, and 1.6 s after the link became slower.
    #[test]
    fn an_upload_fills_the_link_with_a_short_queue() {
        let mut upload = Upload::new();
        upload.run(secs(2), FAST, RTT, 0.0);
        let (used, queue) = upload.run(secs(5), FAST, RTT, 0.0);
        assert!(used > 0.98, "{used}");
        assert!(queue < Duration::from_millis(25), "{queue:?}");

        let slow = FAST / 20.0;
        upload.run(secs(10), slow, RTT, 0.0);
        let (used, queue) = upload.run(secs(5), slow, RTT, 0.0);
        assert!(used > 0.98, "{used}");
        assert!(queue < Duration::from_millis(25), "{queue:?}");

        // The link is fast again: the window grows with it.
        upload.run(secs(2), FAST, RTT, 0.0);
        let (used, _) = upload.run(secs(5), FAST, RTT, 0.0);
        assert!(used > 0.98, "{used}");
    }

    /// A path with a longer RTT, as after a move to another network or behind the queue of another download. With a
    /// window from the smallest RTT of the connection (patch P45, not used) the rate fell to almost nothing.
    #[test]
    fn a_delay_that_is_not_our_queue_costs_almost_no_throughput() {
        let mut upload = Upload::new();
        upload.run(secs(5), FAST, RTT, 0.0);
        let longer = RTT * 5;
        let (used, _) = upload.run(secs(1), FAST, longer, 0.0);
        assert!(used > 0.6, "the first second: {used}");
        let (used, queue) = upload.run(secs(30), FAST, longer, 0.0);
        assert!(used > 0.95, "{used}");
        assert!(queue < longer, "{queue:?}");

        // The window still grows when this path becomes faster.
        upload.run(secs(20), FAST / 5.0, longer, 0.0);
        upload.run(secs(5), FAST, longer, 0.0);
        let (used, _) = upload.run(secs(5), FAST, longer, 0.0);
        assert!(used > 0.95, "{used}");
    }

    /// The download fills the buffer in front of us: no step down, so the upload keeps its rate.
    #[test]
    fn no_step_down_while_the_connection_mostly_receives() {
        let mut upload = Upload::new();
        upload.run(secs(5), FAST, RTT, 2.0 * FAST);
        assert_eq!(upload.cap.window(), None);
        upload.run(secs(5), FAST, RTT, 0.0);
        assert!(upload.cap.window().is_some_and(|window| window < OFFERED));
    }

    /// A download runs alone, with its queue in front of us, and the best rate becomes that of its ACKs. Then an upload
    /// starts beside it. It must not stay at the window that fitted the path without this queue.
    #[test]
    fn an_upload_that_starts_during_a_download_gets_the_link() {
        let mut upload = Upload::new();
        upload.run(secs(8), FAST / 4.0, RTT, 0.0);
        let behind_download = RTT + Duration::from_millis(60);
        upload.app_rate = Some(FAST / 40.0);
        upload.run(secs(5), FAST / 4.0, behind_download, FAST);
        upload.app_rate = None;
        upload.run(secs(3), FAST / 4.0, behind_download, FAST);
        let (used, _) = upload.run(secs(5), FAST / 4.0, behind_download, FAST);
        assert!(used > 0.9, "{used}");
    }

    /// The limit of a slow near link is too small for a far one, where it gives less than `MIN_RATE`.
    #[test]
    fn after_a_slow_near_link_an_upload_gets_a_fast_far_one() {
        let mut upload = Upload::new();
        upload.run(secs(40), FAST / 40.0, RTT, 0.0);
        let limit = upload.cap.window();
        assert!(limit.is_some_and(|window| window < 60_000), "{limit:?}");
        let far = Duration::from_millis(100);
        upload.run(secs(10), FAST / 8.0, far, 0.0);
        let (used, _) = upload.run(secs(10), FAST / 8.0, far, 0.0);
        assert!(used > 0.9, "{used}");
    }

    /// Ombra patch P63: 3 Mbit/s and 1 Mbit/s, with apps that fill a buffer of 1 s. Before, a link below 4 Mbit/s got no
    /// limit, and the queue stayed that long.
    #[test]
    fn a_slow_link_gets_a_short_queue_too() {
        for (rate, rtt, longest) in [(375_000.0, Duration::from_millis(60), 100), (125_000.0, Duration::from_millis(150), 250)] {
            let mut upload = Upload::new();
            upload.offered = rate as u64;
            upload.run(secs(20), rate, rtt, 0.0);
            let (used, queue) = upload.run(secs(20), rate, rtt, 0.0);
            assert!(used > 0.95, "{rate}: {used}");
            assert!(queue < Duration::from_millis(longest), "{rate}: {queue:?}");
        }
    }

    #[test]
    fn a_very_slow_link_gets_no_limit() {
        let mut upload = Upload::new();
        upload.run(secs(60), MIN_RATE * 0.9, RTT, 0.0);
        assert_eq!(upload.cap.window(), None);
    }
}
