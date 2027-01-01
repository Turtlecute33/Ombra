# measure: how to measure a change of Ombra (2026-12-27)

The owner tests Ombra Mac and Ombra Android often. A speed test is not sufficient for that: it has an unknown
server, one short run and only the rate, and it has all the noise of the internet. This note says which tool to use
and gives the rules of a comparison. All numbers are estimates for one Mac (Apple M5), one home server and one Wi-Fi.

Tags: [V] = measured or read in code. [H] = hypothesis, not verified.

## 1. The three tools

Use them in this order. Each one has more real parts than the one before it, and more noise.

| | Lab on the loopback interface | LAN lab | Real link |
|---|---|---|---|
| Command | `scripts/lab.zsh run`, `ab` | `scripts/lab.zsh run -r`, `ab -r` | `scripts/bench.zsh ab` |
| What is tested | the client code of the core, as a test binary | the same | the installed app |
| Far end | the test relay and its exit, in the same process | the same relay and exit in a container on a server of the LAN (`rust/lab-relay`) | the real relay and exit, then `scripts/probe` on a server of the owner |
| Real parts | the CPU. With `-d`: the phone CPU, the Linux UDP path, the TUN reader and writer code | and the network interface, its queue, the radio | all: the utun or the TUN, the lock, the real relay |
| Not there | interface, radio, utun, TUN device, real relay | utun, `pf`, the TUN of the VPN service, real relay | nothing |
| Noise | about 3 % at full load on the Mac (`lab-2026-12.md` section 2) | see MS-4 | the relay, the exit, the internet and the radio: 250 to 600 Mbit/s for the same test on one evening (`lab-2026-12.md`) |
| Use it for | each change of the core | what the loopback interface cannot show: the queue of the interface, the radio, the cost of a real interface | the last check before a release, and large effects |

The link lab (`lab::lab_*`, an emulated link) runs only on the loopback interface. `-r` is for the CPU lab
(`lab::bench`).

## 2. Rules of a comparison

1. Compare two sides in turn in one session (A, B, B, A, ...). Do not compare with a number of another day.
2. Use 5 or more rounds. Only a change with the word "clear" counts: the ranges of the two sides do not overlap, which
   comes by chance in less than 1 of 100 comparisons of equal sides.
3. Decide before the run which number is the test. A table has many numbers, and some get "clear" by chance (MS-1).
4. On a new link, first compare a state with itself. The changes of that run are the noise of the link.
5. A case with a fixed rate has the same rate on both sides, so it compares the cost: the CPU time for each GB and the
   delay. A `max` case shows the client only when the client is the limit (`client_cpu_pct` near 100). On Wi-Fi the
   link is the limit (MS-3).
6. Stop the programs that use the network. The counters of the interface and the CPU time of the VPN process have
   all traffic of the machine (MS-2).
7. Write numbers as estimates. Raw output stays in `build/`, which is not in git. No address, network name or key
   goes into the repo.
8. On a Mac, at a fixed rate, the test number is the instructions for each byte (`client_instr_per_byte`), not the CPU
   time. The CPU time changes with the core type and its clock frequency, and a change that makes the work lighter can
   move the thread to the efficiency cores: its CPU time then goes up while its energy goes down (section 7).
9. When a change has an option in the lab, compare the two values of the option with one build
   (`scripts/lab.zsh env`). Then no second build and no other commit is in the result.

## 3. The LAN lab

The CPU lab with its relay and exit on another machine. The client is the same test binary, on the Mac or on the
phone. The far end is `rust/lab-relay`: it builds `src/test_relay/exit.rs` of the core alone, so it has the same
relay and exit code as the lab on the loopback interface, and only the network between them is different.

### Set up the far end

One time, and again after each change of `rust/lab-relay`, `rust/quinn-proto` or `src/test_relay/exit.rs`:

```zsh
SERVER=user@address                      # the SSH target of the server; the address is its address in the LAN
scripts/lab.zsh relay $SERVER
```

The command copies the sources to `~/docker/ombra-lab` on the server and runs `docker compose up -d --build` there,
over one SSH connection. The server downloads the Rust crates of `Cargo.lock` for the build. The address and the key
are then in `build/lab-relay` on the Mac, and in `.env` on the server.

The container:

- The image is from `scratch`: one static program, no shell, no package manager.
- It runs as user 65532 with a read-only file system, no capabilities, `no-new-privileges`, a limit of 32 processes
  and 512 MB.
- It listens on UDP port 47810, only on the LAN address of the server.
- All keys come from one random seed. The exit answers only a client that has the seed. A device of the LAN without
  the seed can open a QUIC connection, and nothing more.
- It has no CPU limit, because a quota would stop the relay in the middle of a measurement. The program has three
  threads, as the relay of the labs on the loopback interface.
- The build image has a fixed digest, and cargo takes only the crates of `Cargo.lock`, with their checksums.

On the server:

```sh
cd ~/docker/ombra-lab
docker compose ps
docker compose logs relay
docker compose down                      # "scripts/lab.zsh relay" on the Mac starts it again
```

### Use it

```zsh
scripts/lab.zsh run -r lab::bench::bench_padding                       # one build
LAB_REPEATS=1 scripts/lab.zsh ab -r HEAD 5 lab::bench::bench_padding   # the working tree against HEAD, in turn
# A cargo feature against the same code without it, for example the connected QUIC socket (P62, PF-32 of Ombra Mac):
LAB_REPEATS=1 LAB_FEATURES=connected-udp scripts/lab.zsh ab -r HEAD 5 lab::bench::bench_padding
# The phone on Wi-Fi (ANDROID_SERIAL is set):
scripts/lab.zsh run -d -r lab::bench::bench_padding
```

- On the Mac, the script binds the socket of the client to the interface of the route to the server (`LAB_IFACE`),
  as the Mac daemon binds its socket. Only such a socket gets a peer with `connected-udp`.
- An installed Ombra Mac can stay connected in its default mode: the lock permits the LAN [V, 2026-12-27].
- On the phone the VPN can stay connected when "LAN access" is on in Ombra and "Block connections without VPN" is off:
  the routes of the tunnel then leave out the private ranges, and the test binary, which runs from `adb shell` outside
  the app, reaches the far end on the Wi-Fi [V, 2026-12-27, Android 17]. In each other case the VPN must be off, also
  "Always-on VPN" with its block of other connections.
- For a link with a fixed rate and delay, use `tc` on the router. `LAB_PATH` does not work with `-r`.
- With `-r` the bytes of an upload are those of the units with a reply, not those that the exit counted. So compare
  `-r` numbers only with `-r` numbers.

### First numbers

MS-3 [V] One run of 5 s for each case, Stealth with padding, the Mac on Wi-Fi, 2026-12-27. "Loopback" is the same far
end program on the Mac itself.

| Case | Loopback | LAN on Wi-Fi |
|---|---|---|
| Idle, ping p50 | 0.28 ms | 3.5 ms |
| Upload max | 1829 Mbit/s, 4.3 s of client CPU for each GB, client 99 % | 187 Mbit/s, 11.2 s, client 26 % |
| Download max | 1527 Mbit/s, 4.1 s, client 77 % | 301 Mbit/s, 7.6 s, client 29 % |
| Upload 10 Mbit/s | 44.9 s | 71.2 s |
| Download 25 Mbit/s | 24.4 s | 22.0 s |
| Download 100 Mbit/s | 7.1 s | 8.9 s |

On Wi-Fi the client is not the limit of the `max` cases, so their CPU time for each GB is not the cost at full load. No
QUIC packet and no ping was lost. MS-6 shows that the limit of `upload max` is the far end and not the link.

MS-4 [V] The noise of the LAN lab: the same client code on both sides (`ab -r HEAD`, 5 rounds, one run of 5 s for each
case, the Mac on Wi-Fi, 2026-12-27). Of 91 numbers, none was "clear". The medians of the two sides were this far apart:

| Number | Medians apart | Range inside one side |
|---|---|---|
| Rate of a `max` case | 0.6 % up, 1.2 % down | 185 to 240 Mbit/s up, 281 to 317 Mbit/s down |
| Bytes on the wire at a fixed rate (`wire_up_mbit`, `wire_down_mbit`) | 0.5 % or less | 3 % or less |
| Client CPU for each GB, `max` cases and 100 Mbit/s | 0.4 to 5 % | 5 to 18 % |
| Client CPU for each GB at 10 and 25 Mbit/s | 17 % and 13 % | 50 to 73 s, 26 to 37 s |
| Ping p50 | 1 % idle, about 6 % or less during a load | 3.3 to 4.0 ms idle |
| Ping p95 and p99 during a load | 10 % or less, about 17 % or less | |

So with 5 rounds of 5 s, a change of the CPU time below about 5 % at a high rate does not show, and at 10 and 25 Mbit/s
a change below about 20 % does not show. The bytes on the wire repeat best. For the low rates, use the default 8 s
and more rounds, or the loopback interface [H].

MS-5 [V] From the Android emulator (through the network of the Mac) the far end answered too: a download at
25 Mbit/s ran without a failed tunnel. This shows only that the path of `-d -r` works.

MS-6 [V] The connected QUIC socket (P62, C2 of Ombra Mac) against the same code without it:
`LAB_REPEATS=1 LAB_FEATURES=connected-udp scripts/lab.zsh ab -r HEAD 5 lab::bench::bench_padding`, runs of 8 s, the Mac
on Wi-Fi, 2026-12-27. The numbers of the test were fixed before the run: the ping during `upload max`, its rate, and the
client CPU for each GB. Medians and ranges of 5 runs for each side, without the socket and with it:

| Case | Number | Without | With | Change |
|---|---|---|---|---|
| Upload max | rate, Mbit/s | 196 [178 .. 223] | 188 [173 .. 216] | the ranges overlap |
| | ping p50, ms | 8.8 [7.9 .. 9.7] | 8.4 [7.8 .. 8.9] | the ranges overlap |
| | ping p95, ms | 14.6 [13.5 .. 16.4] | 14.7 [13.4 .. 15.5] | the ranges overlap |
| | client CPU for each GB, s | 11.8 [11.0 .. 14.0] | 11.6 [8.6 .. 13.8] | the ranges overlap |
| Download max | client CPU for each GB, s | 8.9 [8.2 .. 9.0] | 7.6 [7.3 .. 8.6] | -15 %, the ranges overlap |
| Upload 10 Mbit/s | client CPU for each GB, s | 79.6 [70.2 .. 81.8] | 45.2 [35.9 .. 48.2] | -43 %, clear |
| | ping p50, ms | 3.97 [3.77 .. 4.21] | 3.53 [3.45 .. 3.65] | -11 %, clear |
| Download 25 Mbit/s | client CPU for each GB, s | 39.8 [38.3 .. 43.5] | 27.8 [26.0 .. 28.6] | -30 %, clear |
| Download 100 Mbit/s | client CPU for each GB, s | 10.5 [9.4 .. 10.8] | 8.2 [7.3 .. 8.6] | -21 %, clear |
| Idle, a ping each 10 ms | client CPU, % of one core | 2.31 [2.24 .. 2.48] | 1.54 [1.51 .. 1.70] | -34 %, clear |

No tunnel failed. So on a real interface the socket gives its CPU gain at the rates of each day, and the ping during a
full upload is the same. **But this run does not answer the question of PF-32** (a stop of the flow by the kernel while
the queue of the interface is full): the counters of the Wi-Fi queue did not change in the 10 runs, which moved about
2.7 million packets up. Before and after: `flow control: 45`, `early: 82899` (`netstat -qq -I en0`, class BE). So the
queue of the Mac was never full: the far end was the limit of `upload max`, not the link (MS-3 said "the link"). The
lost units and the lost QUIC packets of each run (8 to 170) were lost behind the Mac. A likely cause [H]: the far end
has the default receive buffer of Linux, about 208 KiB, which holds about 90 full-size packets, and a relay thread that
is late for 5 ms at 200 Mbit/s fills it. To test: `SO_RCVBUF` of 8 MiB in `rust/lab-relay/src/main.rs` (with
`net.core.rmem_max` on the server), a log line with the size that it got, a new deploy, and this comparison again with
the two counters before and after each side. Only when `flow control` goes up with the socket does the lab show what
PF-32 saw.

MS-7 [V] `scripts/lab.zsh` gave cargo the words `--features connected-udp` as one argument, so `LAB_FEATURES` never
worked, and no run before 2026-12-27 compared a feature. The line of `build` is corrected.

## 4. The real link

`scripts/bench.zsh` measures the installed app through the real relay. `scripts/probe` (Go, standard library only)
makes the load on the Mac or on the phone and is the far end on a server of the owner. Only the owner runs it: it
needs an account and a real relay.

```zsh
scripts/bench.zsh serve $SERVER          # window 1: the far end, until Control-C. The port must be open for TCP and UDP
scripts/bench.zsh ab off on 5            # the Mac: the script asks for each state and waits
scripts/bench.zsh ab -d off on 5         # the phone
```

It gives the rate, the slowest second, the delay that a load adds (UDP echo at random times), the CPU time of the VPN
process for each GB, the bytes on the physical interface and the TCP segments that were sent again. The header of the
script has each option. A `max` phase moves more than 1 GB on a fast link.

MS-1 [V] In a run of `bench.zsh` with the same state on both sides (the loopback interface, 5 rounds, 34 numbers,
2026-12-26), 2 numbers were "clear": the p99 and the largest value of the ping during an upload. Other tests ran on
the Mac at that time. The largest value is not in the results any more.

MS-2 [V] During the tests of 2026-12-26 the daemon of the connected Ombra Mac used about 10 % of one core for 9 Mbit/s
down and 7 Mbit/s up of other traffic.

## 5. What was not built, and why

- A far end for the VPN test on the router or on a machine of the LAN: the tunnel ends at the exit of Obscura. A far
  end in the LAN is reached outside the tunnel, or from the internet side through the relay and down the line of the
  owner again. The noise of the relay stays.
- The test relay on the router: its CPU is expected to be the limit, and that load disturbs the Wi-Fi that the router
  serves [H]. The router is the right place for a fixed link (`tc`).
- The test relay on a VPS: the line of the owner, the route to the VPS and its shared CPU are in the path again [H].
  It is a possible later step for real internet conditions with a relay that we control.
- The lab binary of the core for Linux: on Linux the crate needs the desktop client of upstream (D-Bus, TPM, systemd
  crates) [V, `Cargo.toml`]. So the far end is the small crate `rust/lab-relay`.

Expected order from the least noise to the most [H, only the first is measured]: the loopback interface, the LAN with
Ethernet, the LAN with Wi-Fi, a test relay on a VPS, the real relay.

## 6. Limits and open points

- The LAN lab does not have the utun and `pf` of the Mac, the TUN of the Android VPN service, or the real relay. A
  result of it does not replace the owner test with the app.
- The LAN lab ran from the Mac on Wi-Fi, from the Android emulator, and from the phone on Wi-Fi (2026-12-27,
  `lab-2026-12-27.md`). One far end serves one client at a time: all clients have the same keys.
- `bench.zsh` ran only on the loopback interface of the Mac and from the Android emulator, and its `serve` command only
  with stand-ins for `ssh` and `scp`. It did not run through a real relay.
- The far end is test code. A device of the LAN can send it packets, so the container has the limits of section 3.
- `upload max` with `-r` is limited by the far end, not by the queue of the Mac (MS-6). Until the far end has a larger
  receive buffer, this case cannot show what a full interface queue does.
- The link lab has `lab_dips` since 2026-12-27: a link whose rate falls for a moment again and again. All other links
  of the lab have a constant rate, and a fault of the limit of the window by delay did not show on them (P64).
- When the behaviour of the exit changes, change the number in the labels of `SeededKeys` (`exit.rs`): an old far end
  then refuses the client, and the error names the cause.

## 7. The counters of the kernel (macOS, 2027-01-01)

On macOS the CPU lab reads what the kernel counted for the client thread, with the request `PROC_PIDTHREADCOUNTS` of
`proc_pidinfo`. The request is in XNU (`bsd/sys/proc_info_private.h`) and not in the SDK, so it is only in the lab and in
`scripts/threads.c`, never in the client. It needs no root for a thread of the same user.

| Number | What it is |
|---|---|
| `client_instr_per_byte`, `client_cycles_per_byte` | Instructions and cycles of the client thread for each byte of data. The instructions do not change with the core or its clock frequency |
| `client_nj_per_byte`, `client_mw` | The energy that the kernel estimates for the thread, for each byte and as mean power. An estimate of a model, not of a meter |
| `client_minstr_per_s` | Million instructions each second: for a case without data, such as `idle` |
| `client_fast_core_pct` | The part of the CPU time of the thread on the performance cores |
| `client_in_kernel_pct` | The part of the CPU time of the thread in system calls |
| `client_parks_per_s` | How many times the worker of tokio looked for events of the kernel: each sleep, and some looks without a sleep (all systems) |

MS-8 [V] The noise of these numbers: the same code on both sides (`LAB_REPEATS=1 scripts/lab.zsh ab HEAD 5
lab::bench::bench_padding`, the loopback interface, 2027-01-01). How far the medians of the two sides were apart:

| Number | Upload max, download max | Upload 10, download 25 Mbit/s | Download 100 Mbit/s |
|---|---|---|---|
| Client CPU for each GB | 0.2 %, 0.0 % | 1.4 %, 3.2 % | 10.9 % |
| Instructions for each byte | 0.1 %, 0.2 % | 0.1 %, 0.5 % | 2.6 % |
| Energy for each byte | 0.2 %, 0.1 % | 5.5 %, 7.0 % | 20.6 % |

In one command with three runs, the CPU time for each GB of an upload at 10 Mbit/s was 14.7 s and then 36.1 s. So a
change below about 20 % did not show in the CPU time at a low rate, and a change of 1 % shows in the instructions.

MS-9 [V] The CPU time can go the wrong way. With the fixed address of the socket (P74), `upload max` on Wi-Fi needed
45 % fewer instructions and 70 % less energy, and 16 % more CPU time: macOS had moved the thread from the performance
cores (88 % of its time) to the efficiency cores (4 %) (`lab-2027-01.md`, L01-2).

Options for these questions:

- `LAB_BIND=0` gives the client socket the address 0.0.0.0, as before P74, and `LAB_BIND=<IPv4 address>` that address.
  The labs on the loopback interface have no interface, so their socket has 0.0.0.0 also with P74: use
  `LAB_IFACE=lo0 LAB_BIND=127.0.0.1` there for the socket of Ombra Mac. With `-r` the socket has the address of the
  interface without an option.
- `LAB_CLIENT_QOS=utility` gives the client thread the class that the efficiency cores take first.
- `LAB_CAP_TRACE=1` prints one line for each period of the limit of the window by delay (`bbr/delay_cap.rs`).

`scripts/lab.zsh env <rounds> "<options A>" "<options B>" <filter>` runs one build with the two lists of options in
turn, and compares them. An empty list is the build as it is.

For the threads of another process, such as the daemon of Ombra Mac:

```zsh
cc -O2 -o build/threads scripts/threads.c
sudo build/threads $(pgrep -x app.ombra.mac.daemon) 30        # a process of root needs root; it only reads
```

It gives, for each thread, the priority, the CPU time on each core type, the instructions and the mean power in that
time. Only the owner runs it with `sudo`.

`scripts/udpcost.c` measures the CPU time of one UDP send for each kind of socket (the address 0.0.0.0, a fixed
address, connected), on an interface that you name. Its header has the command. It showed the cost that P74 removes,
before any change of the core.

