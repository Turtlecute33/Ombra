# speed-lab: the Stealth path on an emulated link (2026-11-30)

Code: `rust/obscura-core/src/lab.rs` (ignored tests). Run in `rust/obscura-core`:
`cargo test --release --locked --offline --lib lab:: -- --ignored --nocapture --test-threads=1`
(all scenarios: about 15 min; one: `lab::lab_slow_uplink --exact`).

Tags: [V] = measured in the lab or read in code. [H] = hypothesis, not verified.

## Method

- The real client code of a Stealth tunnel (QUIC with the floor and ack frequency, padding on or off, the BBR copy,
  WireGuard, the batched receive path `forward_to`) talks to the test relay and its WireGuard exit on the host.
- Between them is a link emulator: for each direction a rate, a one-way delay, a drop-tail buffer (in ms at the link
  rate), random loss, jitter that keeps the order, and a size limit. A phase can change the link during a run.
- The apps are Reno flows over ICMP echo. An upload request is 1280 bytes and its reply is short (the ACK of a TCP
  upload); a download request is 64 bytes and its reply is 1280 bytes. A Reno flow sends one ACK for each packet, so it
  sends about 2 times the ACKs of Linux TCP (delayed ACK).
- A ping each 20 ms gives the RTT under load. Each phase prints goodput, link use, ping p50/p95/max, losses at the app,
  the link and QUIC, QUIC datagrams, UDP datagrams sent and the QUIC window.
- Not modelled: the CPU and radio of a phone, the real relay (its congestion control, its ACK policy), CUBIC.
- The numbers are estimates for one Mac. Compare runs on the same Mac, not with phone numbers.

## Findings

### LAB-1 [V] Padding costs uplink on downloads, mostly for QUIC ACKs

| 100 Mbit/s download, RTT 30-40 ms | Download | Uplink used |
|---|---|---|
| Fast uplink, padding | 95 | 24 Mbit/s |
| Fast uplink, no padding | 95 | 8 Mbit/s |
| 10 Mbit/s uplink, padding | 34 | 10 (full) |
| 10 Mbit/s uplink, no padding | 95 | 8 |
| 10 Mbit/s uplink, padding, relay asks for an ACK each 10 packets | 62.5 | 10 (full) |

- quinn sends a QUIC ACK after each 2 packets from the relay (`ack_eliciting_threshold` 1, fixed in quinn-proto; only the
  peer can change it with ACK_FREQUENCY). With padding each ACK-only packet is 1350 bytes.
- A longer coalescer wait (5 or 10 ms instead of 2) does not help: 37.5 against 34 Mbit/s, and with a fast uplink the
  uplink use goes up (more ACK-only packets while the small messages wait).
- Options: a quinn-proto patch with a local ACK threshold (a vendored crate: owner decision), or a relay that sends
  ACK_FREQUENCY. VERIFY on the phone: a download on mobile data with padding on and off; quinn stats
  `frame_rx.ack_frequency` tell if the real relay sends ACK_FREQUENCY.
- 2026-12-23: done as quinn-proto patch Q2 with a threshold of 10 (P52, `lab-2026-12.md`). The download model of this
  lab counts each lost request as lost data, which a TCP flow does not do, so the 34 and 62.5 Mbit/s above are too
  low as numbers; the uplink use is valid.

### LAB-2 [V] The BBR copy fills deep buffers

- 10 Mbit/s uplink, RTT 40 ms, buffer 500 ms, 4 flows: goodput 6.7 Mbit/s, ping p50/p95 430/536 ms. The window grows to
  more than 40 MB. The phone showed 0.4 to 0.6 s on mobile data (`device-test.md`).
- The parked delivery-rate estimator (P45, local stash) gives 9.0 Mbit/s and 287/310 ms, but after a move to a slower
  path with a longer RTT the throughput falls to 0.9 Mbit/s (`min_rtt` stays the lifetime minimum without ProbeRTT).
- With a correct window the rest of the ping delay is the client's own queue: quinn's datagram send buffer of 256 KiB is
  about 210 ms at 10 Mbit/s (`quic_tuning.rs` `DATAGRAM_SEND_BUFFER_SIZE`). Next step: a time limit on that queue,
  measured here, together with a `min_rtt` refresh for P45.

### LAB-3 [V] No defect found in these cases

- Rekey under load: 2.5 min upload at 20 Mbit/s, no dip around 120 s.
- 30 ms jitter: no false losses, goodput as without jitter.
- Outages of 2 and 5 s during an upload: the tunnel lives and comes back at once. 12 s: `TunnelDead` (the app then
  connects again).
- A 10 ms buffer, a relay at 120 ms, a 1 Mbit/s link with 300 ms RTT: no stall.
- Idle: after the end of the traffic, no packet for 30 s, then one probe about each 55 s.
- Random loss: 1 % cuts 4 Reno flows from 44 to 11 Mbit/s, which is the Reno formula (about 11.6). The cost is the
  inner TCP, not Ombra.
- MTU black hole (datagrams over 1300 bytes dropped): without padding guard 2 ends the tunnel (`LargePacketsLost`);
  with padding all packets are full size and the liveness check ends it (`TunnelDead`).

### LAB-4 [V] Faults of the lab that gave false results, fixed

- The test relay sent nothing when quinn had lowered its MTU after loss: the real relay splits a WireGuard message that
  does not fit. Downloads stalled. The test relay now splits.
- The test relay used quinn's 30 s idle timeout, shorter than the 55 s idle probe. It now uses the client's 600 s.
- Short replies to all large echo requests also hit the large liveness probes, which then never returned, and guard 2
  ended the tunnel. Only marked lab requests now get short replies. A first guard 2 change (a companion probe for each
  large probe) was based on this false result and was not kept. P46 does not depend on it.
- A ping each 20 ms used half of a 1 Mbit/s link with padding. That scenario now pings each 250 ms.

### LAB-5 [H] Slow recovery after a long outage while the screen is off

A dead tunnel connects again with waits of 0, 1, 3, 7, 15, then 29 s, and each relay race can take 30 s when nothing
answers (`tunnel_state.rs` `connect_retry_delay`, `relay_selection.rs`). After a long outage without a network change
(for example in a train tunnel), the tunnel can come back 15 to 45 s after the network. A screen-on wake retries at once.
VERIFY on the phone: the time from the end of an outage to the first packet, with the screen off.

2026-12-23: a race without an answer now ends after 20 s (P51), because quinn sends nothing after second 17. A wake
ends only the wait between two races, not a race that runs. Still open: the wait of up to 29 s between the races, and
the full race for each try (`lab-2026-12.md`, open items).
