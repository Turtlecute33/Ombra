# lab-2027-01-android: uses of the radio, wakes of the data path thread, and the changes of 0.2.25

All numbers are estimates for one Mac (Apple M5), one Android emulator on it (Android 17, arm64, Linux
6.12.81-android16-6) and one phone. The mode is Stealth with padding. `measure.md` has the rules of a comparison: two sides in turn,
5 or more rounds, and only "clear" counts (the ranges of the two sides do not overlap). The test number of each
comparison was fixed before its run.

The numbers of sections 3 and 4 are from the Mac and the emulator. Section 6 has the numbers of the phone of the owner
(a Pixel 9 Pro XL, Android 17), from 2027-01-02. No number is a measurement of energy.

Tags: [V] = measured or read in code. [H] = hypothesis, not verified.

## 1. What a lab can show for the battery

The battery review of 2026-10-25 (`device-test.md`) found that almost all the battery use of Ombra on a phone was the
radio, not the CPU: in 16 hours on mobile data the CPU of `:vpn` ran for 4.5 minutes. On mobile data the radio stays
on for some seconds after its last packet, so what counts is how many times traffic starts after a quiet time, more
than the number of the packets. The labs cannot measure a radio. They can count:

| Number | What it shows | Tool |
|---|---|---|
| Uses of the radio: starts of traffic on the client socket after 3 s or more without a packet | how often the tunnel makes the radio work | `lab::bench::sparse_padding` (new, T7) |
| UDP packets and bytes for each small exchange, and for each minute of a tunnel without traffic | what Ombra adds to sparse traffic | the same |
| Sleeps of the client thread for each second | how often the data path wakes a CPU core | `client_sleeps_per_s` of the CPU lab on Android |

The timers of the core stop while the phone sleeps (the clock of tokio does not count a suspend), so the numbers of a
tunnel without traffic are for the time in which the phone is awake for another reason [V, code].

## 2. Method

1. Three reviews that only read: the history of the project (all research notes and the notes of earlier sessions), the
   Kotlin side at idle, and the data path of the core. Each finding was checked in the code before a change.
2. The lab case `lab::bench::sparse_padding` (`measure_sparse` in `src/lab/bench.rs`): 6 exchanges, 15 s apart. One
   exchange is a small request, its answer, and 40 ms later a small packet without an answer, as the last ACK of a TCP
   exchange. Then 120 s without traffic. The gap is longer than the 10 s of the WireGuard keepalive: with a shorter
   gap the next exchange hides that packet.
3. Small C programs for the kernel facts: `scripts/udpcost-linux.c`, and a test of the write events of a UDP socket
   (section A01-3).
4. Comparisons with `scripts/lab.zsh ab` (the last commit against the working tree) and `scripts/lab.zsh env` (one
   program, two options), on the Mac with `LAB_FEATURES=phone` and on the emulator with `-d`.
5. A review of the changes by a second reader that had only the code. It found the fault of section A01-2.
6. The emulator needs `-feature -WiFiPacketStream,-Uwb,-BluetoothEmulation` when another emulator runs: without it, it
   waited for the `netsimd` of the other emulator and ended with a crash report.

## 3. Findings

### A01-1 [V] Each probe answer made the radio work a second time, 10 s later (P75)

- WireGuard must answer a data packet of its peer within 10 s, with an empty packet (a keepalive) when nothing else
  goes out (neptun `timers.rs`, `KEEPALIVE_TIMEOUT`).
- The answer of a liveness probe is a data packet from the exit. Upstream sends a probe with the first user packet
  after 1 s without a probe, and one 1 s after the last user packet. So the last packet of each exchange of an app is
  the answer of a probe, and the client sent a keepalive 10 s later. The probe of a tunnel without traffic (each 55 s)
  has the same end.
- quinn also sent its ACK of the answer in a packet of its own, which has the full size with padding.

P75: the keepalive goes with the answer of the probe when the tunnel is quiet, and 1 s after the last data packet of
the exit when nothing went out since. The probes do not change. `rust/UPSTREAM.md` has the exact rules.

`LAB_FEATURES=phone LAB_BASE_FEATURES=phone LAB_REPEATS=1 LAB_QUIET_SECS=120 scripts/lab.zsh ab HEAD 5
lab::bench::sparse_padding`, the Mac, 2027-01-02. The test numbers: the uses of the radio and the UDP packets up for
each exchange, and the same two for each minute of the tunnel without traffic.

| Number | Last commit | Tree | |
|---|---|---|---|
| Uses of the radio for each exchange | 2.00 [2.00 .. 2.00] | 1.00 [1.00 .. 1.00] | -50 %, clear |
| UDP packets up for each exchange (the exchange itself: 2) | 6.00 [6.00 .. 6.17] | 5.17 [5.00 .. 5.50] | -14 %, clear |
| Bytes up for each exchange | 8100 [8100 .. 8325] | 6975 [6750 .. 7425] | -14 %, clear |
| UDP packets down for each exchange | 4.00 [4.00 .. 4.33] | 4.33 [4.00 .. 5.00] | |
| Tunnel without traffic: uses of the radio for each minute | 2.50 [2.50 .. 2.50] | 1.50 [1.50 .. 1.50] | -40 %, clear |
| Tunnel without traffic: UDP packets up for each minute | 4.00 [4.00 .. 4.00] | 3.00 [3.00 .. 3.50] | -25 %, clear |
| Tunnel without traffic: UDP packets down for each minute | 3.00 [3.00 .. 3.00] | 3.00 [3.00 .. 3.00] | |

What stays in a tunnel without traffic [V, code]: the probe of each 55 s with its answer and the keepalive, and a new
WireGuard handshake at each third probe (a session is at most 120 s old when data goes out). The test relay does not
pad its packets, so the bytes down of the lab are not those of the real relay.

The cost [V, link lab, section 4]: a small packet that follows the early keepalive in less than 2 ms waits for the
coalescer. The largest ping of an idle phase was 2.5 to 3.5 ms longer.

With frequent traffic [V]: the same comparison with exchanges 5 s apart (`LAB_GAP_MS=5000`, the Mac, 2027-01-02).
The next exchange then comes before the 10 s of WireGuard, so the client of before sent no keepalive at all.

| Number | Last commit | Tree | |
|---|---|---|---|
| Uses of the radio for each exchange | 1.00 [1.00 .. 1.00] | 1.00 [1.00 .. 1.00] | |
| UDP packets up for each exchange | 5.00 [5.00 .. 5.50] | 5.00 [5.00 .. 5.17] | |
| UDP packets down for each exchange | 3.00 [3.00 .. 3.50] | 4.00 [4.00 .. 4.33] | +33 %, clear |
| Instructions of the client for each exchange, thousands | 914 [887 .. 944] | 1005 [986 .. 1028] | +10 %, clear |

The early keepalive goes up in the packet of the ACK, so no packet more goes up. The relay acknowledges it: one packet
more comes down for each exchange, while the radio is on. This is the cost of P75 for traffic that is not sparse.

The same comparison with the final tree (P75 without the socket of A01-3; `LAB_QUIET_SECS=60`, the Mac, 2027-01-02) gave
the numbers of the first table again: uses of the radio 2.00 -> 1.00, UDP packets up 6.00 [6.00 .. 6.33] -> 5.17
[5.00 .. 5.33], and for the 60 s without traffic 3.00 -> 2.00 uses and 5.00 -> 4.00 packets up (all clear).

What the numbers do not tell: how long the radio of a phone stays on after a packet, and so how much energy one use
less saves. On LTE that time is some seconds [H].

### A01-2 [V] Fewer probes is the wrong way, and the lab cannot show why

A first version of P75 sent a liveness probe only when the exit was silent for 1 s after a user packet. In the lab of
that time (exchanges 3 s apart) it gave 5.0 -> 3.1 packets up for each exchange (-38 %, clear). It is not in the tree:

- A WireGuard peer that got a data packet and sent nothing back sends a keepalive 10 s later. Without the probe at the
  end of an exchange, the last data packet is the one of the app, so the exit sends that keepalive, and the radio of
  the phone works a second time to receive it. The second use only moves from the client to the exit.
- The exit of the lab (`test_relay/exit.rs` `exit_answers`) runs its WireGuard timers only when a message comes and
  does not send what they write. So the lab counts no packet that an exit sends by itself. A real exit is WireGuard
  and follows the protocol [H: not seen on the wire in this session].
- With fewer probes the check has fewer samples of the round-trip time: one slow answer then counts for about
  90 minutes (100 probes), and the time until a probe is lost does not follow a path under load.

So the probe of upstream after the last user packet is useful for the radio: its answer makes the exit the last
sender, and P75 pays the keepalive in the same use of the radio.

### A01-3 [V] Each send woke the data path thread one more time (measured, not kept)

- tokio registers a socket for read and write events, edge triggered (`tokio` `PollEvented::new`, `mio` epoll with
  `EPOLLET`). The kernel calls `sock_def_write_space` each time it frees a packet of a UDP socket, and that wakes each
  waiter for write events while the socket has room.
- A test program (not in git) sends one packet of 1350 bytes each 10 ms and waits in `epoll_wait`. On the emulator:
  with read and write interest 200 of 200 sends gave a wake with `EPOLLOUT`; with read interest 0 of 200. To an
  address behind a real interface, all 200 wakes came after the thread slept (more than 20 us in `epoll_wait`). To the
  loopback interface none did: there the kernel frees the packet inside the send call.
- So in the app each `sendmsg` of the QUIC socket gave the worker thread one sleep and one wake more than necessary.

The experiment: a socket type `PhoneSocket` that is registered for read events only, in place of the socket of quinn.
It is not in the tree (the end of this section tells why).

(`LAB_QUINN_SOCKET` was the option of the experiment that gave the socket of quinn. It is not in the tree.)

`ANDROID_SERIAL=emulator-5580 LAB_REPEATS=1 LAB_CASES=Mbit scripts/lab.zsh env -d -r 5 "LAB_QUINN_SOCKET=1" ""
lab::bench::bench_padding`: one program, the socket of quinn against `PhoneSocket`, through the interface of the
emulator and the Wi-Fi of the Mac to the far end of the LAN lab, 2027-01-02. The test numbers: the sleeps of the client
thread for each second, and its CPU time for each GB.

| Case | Number | Socket of quinn | `PhoneSocket` | |
|---|---|---|---|---|
| Upload 10 Mbit/s | sleeps each second | 1938 [1890 .. 1950] | 1427 [1380 .. 1456] | -26 %, clear |
| | client CPU for each GB, s | 19.2 [18.1 .. 19.8] | 18.9 [17.6 .. 19.4] | -1.5 % |
| | ping p50, ms | 3.70 [3.64 .. 3.76] | 3.83 [3.61 .. 3.91] | |
| Download 25 Mbit/s | sleeps each second | 2149 [2118 .. 2160] | 1816 [1794 .. 1827] | -16 %, clear |
| | client CPU for each GB, s | 4.62 [4.54 .. 4.65] | 4.65 [4.53 .. 4.70] | +0.6 % |
| Download 100 Mbit/s | sleeps each second | 4858 [4831 .. 4861] | 4582 [4569 .. 4587] | -6 %, clear |
| | client CPU for each GB, s | 4.03 [3.96 .. 4.15] | 3.97 [3.94 .. 4.04] | -1.4 % |
| Upload as fast as the path carries (about 170 Mbit/s, 30 s runs) | sleeps each second | 1564 [1538 .. 1588] | 603 [595 .. 614] | -61 %, clear |
| | rate, Mbit/s | 170.5 [168.1 .. 172.6] | 172.0 [171.4 .. 174.3] | |

The fall of the sleeps is the number of `sendmsg` calls of each second. The CPU time has no clear change: a wake costs
little CPU time on the cores of the Mac, and the number does not hold the energy that a phone core needs to leave its
idle state [H]. So this is a measured fall of the wakes, not a measured gain of energy.

On the loopback interface of the emulator (`scripts/lab.zsh env -d 5 "LAB_QUINN_SOCKET=1" "" lab::bench::bench_padding`)
the sleeps are the same and the looks for events fall by 7 to 12 % at the fixed rates (clear). The CPU time for each GB
falls by 1.1 to 2.5 %, with ranges that overlap.

A full send buffer [V]: the model of a slow first hop of `lab-2026-12-27.md` (L27-3), a FIFO behind a rate limit of
20 Mbit/s on the interface of the emulator, so that each send waits for room. Upload as fast as the tunnel carries,
30 s runs, 5 for each side in turn:

| Number | Socket of quinn | `PhoneSocket` |
|---|---|---|
| Rate, Mbit/s | 17.81 [17.80 .. 17.90] | 17.81 [17.77 .. 17.84] |
| Ping p50, ms | 171.7 [156.9 .. 178.5] | 172.4 [157.4 .. 221.0] |
| Ping p95, ms | 217.7 [200.5 .. 249.0] | 218.7 [201.9 .. 285.6] |
| Messages that the queue of quinn dropped | 1385 [333 .. 1417] | 469 [317 .. 1336] |

No number has a clear change, and no tunnel failed in the 40 runs of this section.

Why it is not in the tree [V, phone]: the gain is in the CPU, and the CPU is not what Ombra costs on a phone.
`adb shell dumpsys batterystats` on the Pixel 9 Pro XL of the owner with 0.2.24, 2027-01-02, for the 3 h 40 min on
battery since the last charge (mostly mobile data, 1 h 45 min with the screen on; the numbers are the estimates of
Android):

| Number | Value |
|---|---|
| Drain of the phone | 1346 mAh |
| Mobile radio, all apps | 396 mAh (29 %) |
| Ombra (its UID) | 50.9 mAh (3.8 %), of which mobile radio 50.3 mAh and Wi-Fi 0.4 mAh |
| CPU time of Ombra | 1 min 50 s (39 s user, 71 s system): 0.8 % of the time on battery |

A fall of the wakes that gives no clear change of the CPU time, of a CPU time that is 0.8 % of the time, cannot show in
the battery. The cost was a new socket type of 150 lines in the data path, with an `unsafe` registration, that must
follow the socket of quinn at each update. The lab on the real Wi-Fi of the phone needs "Block connections without VPN"
off for 20 minutes, and was not run for this reason. The owner decided on 2027-01-02 to remove the change. A copy of
the code is in `build/perf-android-2027-01/` (not in git): `phone_socket.rs.txt` and `p76-removed.diff`.

### A01-4 [V] A connected socket gives no clear gain on Linux

On macOS a connected QUIC socket saves much CPU (P62). `scripts/udpcost-linux.c` sends from a socket without a peer, a
connected socket with the address in each send, and a connected socket without it, as single packets and as batches
of 10 with UDP GSO. On the emulator, 11 runs: 6.2 to 6.9 us for each packet with each kind, and the ranges overlap (one
packet each 0.5 ms: 6918 [6451 .. 7217] ns without a peer, 6204 [5834 .. 6859] ns connected without an address). So the
core has no connected socket on Android. To do on a phone: the same program with the network handle of the Wi-Fi.

### A01-5 [V] Checked, and not changed

- The Kotlin side does no periodic work while the tunnel is idle: one refresh of the account and the lists each 12 h,
  no wake lock, no alarm, and the status long-poll returns only at a change. The notification and the tile are written
  again only when their text changes.
- The toolchain (target CPU, PGO, another allocator, another cipher, a newer rustc) gave no gain on the Mac on
  2027-01-01 (`lab-2027-01.md`). Not repeated.
- The bookkeeping of quinn-proto for each packet (the loss timer is set for each packet, a tree of sent packets): about
  0.2 % of the 76 000 instructions of an uploaded packet. The ciphers and the kernel are the rest.
- The TUN of a `VpnService` has no `IFF_VNET_HDR`, so it takes and gives one packet for each system call, and an app
  cannot change that. A merge of TCP segments before the TUN write would give the kernel packets above the MSS without
  the GSO size: the kernel then warns of a "suspect GRO implementation". Not done.

## 4. Link lab: no clear change for the worse

`LAB_FEATURES=phone LAB_BASE_FEATURES=phone LAB_REPEATS=1 scripts/lab.zsh ab HEAD 5 lab::lab_outage lab::lab_handover
lab::lab_mtu_black_hole lab::lab_loss lab::lab_slow_uplink lab::lab_idle`, the Mac, 2027-01-02, the last commit against
the tree with P75 and the socket of A01-3. Of about 300 numbers, 11 are clear:

- Expected: in `lab_idle`, 3 -> 2 packets up from second 40 to 70 and 3 -> 4 datagrams from second 70 to 130 (the
  keepalive moved), and one more datagram in an idle phase of `lab_handover`.
- The cost of P75: the largest ping of two idle phases, 12.8 -> 15.3 ms and 43.3 -> 46.8 ms. Their p50 and p95 have no
  clear change.
- Small: the rate of 4 uploads on the 20 Mbit/s link, 18.25 -> 18.23 Mbit/s (-0.1 %), and three values of the
  congestion window that differ by 1 % or less.
- For the better: the ping p50 of 4 uploads after the move to the 20 Mbit/s link, 306 -> 294 ms.

The same tunnels end on both sides, in 5 of 5 runs each: the outage of 12 s, and the two MTU black holes (the tunnel
must end there). The outages of 2 s and 5 s end no tunnel on either side.

The same command again on 2027-01-02 (afternoon), the last commit against the final tree (P75 alone, the socket of quinn
on both sides). Of 273 numbers, 4 are clear:

- Expected: in `lab_idle`, 3 -> 2 packets up from second 40 to 70 and 3 -> 4 datagrams from second 70 to 130.
- The cost of P75: the largest ping of the idle phase on Wi-Fi of `lab_handover`, 13.5 [13.4 .. 14.6] -> 16.7
  [15.7 .. 17.3] ms. Its p50 (13.1 -> 13.2 ms) and its p95 have no clear change.
- For the better: 150 -> 145 dropped packets in the phase with 4 new flows and 1 % loss of `lab_loss`.

No rate and no ping p50 or p95 has a clear change. The same tunnels end on both sides, in 5 of 5 runs each.

## 5. Not changed: open items in order of expected value

1. [H] The packets that padding adds are the largest cost of Stealth on mobile data (each packet has 1378 bytes on the
   wire, also a packet that holds only an ACK). This is the choice of the user and a property of the mode.
2. [V] A tunnel without traffic makes a new WireGuard handshake at each third probe, 1 s or less after the probe. When
   the timers run at the answer of the probe, the new handshake replaces the early keepalive: one packet up less for
   each 165 s. Small.
3. [V] Each received UDP datagram is two allocations in quinn (`endpoint.rs`, the copy out of the receive buffer and the
   first split). The app has MTE and, on GrapheneOS, a hardened allocator, so an allocation costs more there than in a
   lab binary. A fix needs a copy of the quinn crate with a patch. To do first: the CPU lab on a phone with a lab
   binary that has MTE on.
4. [V] Speed mode has the same extra wake for each send as A01-3 shows, with its own socket type, and its receive loop
   has no yield while its socket has data. Speed mode has no case in the CPU lab.
5. [H] The two 1 Hz timers of an idle tunnel (the WireGuard tick and the liveness poll) wake the thread about 4 times
   each second while the phone is awake. A longer period needs a tick that follows the next WireGuard event.
6. [V] The test exit of the labs sends no packet by its own timers (A01-2). With a timer task in `test_relay.rs` the
   labs would count the keepalives of an exit.
7. [V] The items of `lab-2026-12-27.md` section 3 stay open (the time limit for the queue of quinn, the limit of the
   window by delay for Android).

## 6. The phone of the owner, 2027-01-02

Pixel 9 Pro XL, Android 17, on USB, Wi-Fi, always-on VPN with "Block connections without VPN" on. `scripts/device-info.zsh`
prints the facts of the device.

### A01-6 [V] P75 as a lab program on the phone

`LAB_REPEATS=1 LAB_QUIET_SECS=60 scripts/lab.zsh ab -d HEAD 5 lab::bench::sparse_padding`: the Android build of the core
on the loopback interface of the phone, the last commit against the tree (which then had P75 and the socket of A01-3),
5 runs for each side in turn. No run has a spread.

| Number | Last commit | Tree | |
|---|---|---|---|
| Uses of the radio for each exchange | 2.00 | 1.00 | -50 %, clear |
| UDP packets up for each exchange | 6.00 | 5.00 | -17 %, clear |
| Bytes up for each exchange | 8100 | 6750 | -17 %, clear |
| UDP packets down for each exchange | 4.00 | 4.00 | |
| 60 s without traffic: uses of the radio | 3.00 | 2.00 | -33 %, clear |
| 60 s without traffic: UDP packets up | 5.00 | 4.00 | -20 %, clear |

No tunnel ended, and each exchange had its reply.

### A01-7 [V] The installed app: uses of the radio by the tunnel alone

`scripts/radio.zsh 600` reads `/proc/net/dev` one time each second. A use of the radio "by the tunnel alone" is a start
of traffic on the Wi-Fi interface, after 3 s or more without traffic, with no packet of an app on the TUN until the next
use. With the block on, all traffic of the apps goes through the TUN, so these uses are the probes, the keepalives and
the handshakes of Ombra. Windows of 10 minutes with the screen off (the screen did not wake in a window): one with
0.2.24, then the install of 0.2.25 (27), then four with 0.2.25.

| Number | 0.2.24, 14:28 | 0.2.25, 14:41 | 0.2.25, 15:29 | 0.2.25, 15:40 | 0.2.25, 15:51 |
|---|---|---|---|---|---|
| Uses of the radio by the tunnel alone | 24 | 18 | 12 | 7 | 16 |
| All uses of the radio | 44 | 39 | 29 | 45 | 38 |
| Packets up on the interface for each packet of an app | 1.37 | 1.12 | 1.25 | 1.34 | 1.26 |
| Bytes up on the interface for each byte of an app | 4.17 | 4.46 | 3.99 | 5.80 | 4.31 |
| Packets of the apps in the window | 742 | 1247 | 961 | 1116 | 829 |
| Longest time without traffic | 40 s | 45 s | 48 s | 32 s | 47 s |

How to read it: the four windows of 0.2.25 have 7 to 18 uses by the tunnel alone, and the one window of 0.2.24 has 24.
A tunnel without traffic has 25 and 15 of them in 10 minutes in the lab (A01-1). So the count agrees with the lab. But
0.2.24 has one window only, a window of 0.2.25 changes by a factor of 2 by itself, and Android does not install an
older version over a newer one, so the versions cannot run in turn. This is an indication, not a result. The count of
all uses of the radio shows no difference: on this phone the traffic of the apps starts about 3 of the 4 uses of each
minute. The phone on USB does not sleep as a phone on battery does. During the last three windows a second adb shell
read the state of the phone each 3 s (no network traffic).

### A01-8 [V] Where the battery of the phone goes

The table of A01-3: for 3 h 40 min on battery the mobile radio had 29 % of the drain, and Ombra 3.8 %, of which 99 % are
radio. So a change for the battery of Ombra must be a change of what the radio does. A change of the CPU work can not
show.

### Not tested

- P75 on mobile data, and the battery: `dumpsys batterystats --usage` for a day with 0.2.24 and a day with 0.2.25 is
  one day against one day, so an indication only. No energy was measured.
- The keepalive of a real exit was not seen on the wire (A01-2).
- The checks with a person at the phone (the Connect screen after an unlock, Wi-Fi off and on, airplane mode, a call or
  a video) and the wake after a real sleep: the phone was locked and on USB for the session. With 0.2.25 it kept the
  same `:vpn` process and a tunnel with traffic for more than 80 minutes, with no warning of Ombra in the log. The
  owner then used the app on the phone and said that it works. The single steps were not recorded.
