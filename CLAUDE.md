# Ombra: project rules

This file overrides `../CLAUDE.md` where they differ. All other rules of `../CLAUDE.md` apply.

- `docs/DESIGN.md` is the single source of truth. `rust/UPSTREAM.md` lists each patch of the Rust core (the P, Q and T
  numbers): a change in `rust/` gets its line there.
- Ombra Mac uses the same core: the submodule `core/` of the Ombra-Mac repo is this repo. A fix of the core goes here.

## How to measure a change

A speed test is not evidence for a change of Ombra, on the phone or on the Mac: the owner does not accept it.
`docs/research/measure.md` has the method, the rules and the noise of each tool. Read it before you measure. Use the
first tool of this table that can show the effect:

| Tool | Command | What is real | Who runs it |
|---|---|---|---|
| Lab on the loopback interface | `scripts/lab.zsh run <filter>`<br>`scripts/lab.zsh ab <git ref> 5 <filter>` | The client code of the core and the CPU. No network. Noise: about 3 % | Agents |
| The same on Android | Add `-d`, with `ANDROID_SERIAL` | The phone CPU and the Linux UDP path | Agents on the emulator. On the phone only when the owner asks |
| LAN lab | Add `-r` (only for `lab::bench`) | And a real interface and the radio. The far end is a container on the home server of the owner | Agents from the Mac. 5 rounds move some GB on the Wi-Fi of the owner |
| Real link | `scripts/bench.zsh ab <state A> <state B> 5` | The installed app through the real relay | Only the owner |

Filters: `lab::bench::bench_padding` (the CPU time for each GB and the delay of a small packet) and `lab::lab_*`
(emulated links, for example `lab::lab_slow_uplink`). Each script has its options in its header.

- Compare two sides in turn in one run, with 5 or more rounds. Only a change with the word "clear" counts. Decide
  before the run which number is the test. Do not compare with a number of another day.
- On a Mac, at a fixed rate, the test number is `client_instr_per_byte`, not the CPU time: the CPU time changes with the
  core type, and it can go up while the energy goes down (`measure.md`, section 7).
- A change with an option in the lab: `scripts/lab.zsh env 5 "<options A>" "<options B>" <filter>` runs one build with
  the two sets of options in turn.
- `LAB_FEATURES` is the cargo features of the working tree and `LAB_BASE_FEATURES` those of the git ref. So
  `LAB_FEATURES=connected-udp scripts/lab.zsh ab -r HEAD 5 lab::bench::bench_padding` compares the connected QUIC
  socket with the same code without it. On a Mac the labs have the behaviour of Ombra Mac: the feature `phone` gives
  that of the Android app. One difference: the labs on the loopback interface have no interface, so their socket has the
  address 0.0.0.0 (as before P74). `LAB_IFACE=lo0 LAB_BIND=127.0.0.1` gives it the fixed address of Ombra Mac. With `-r`
  it has that address without an option.
- The labs have no utun, no `pf`, no TUN of the VPN service and no real relay. A lab result does not close an owner
  test of the app.
- For a change of the congestion control of Ombra Mac (`bbr/delay_cap.rs`), run the link scenarios with `LAB_UTUN=1`,
  which puts the stand-in for the utun with its backpressure in front of the tunnel, as the Mac daemon has it. Always
  include `lab::lab_dips` (a link whose rate changes) and `lab::lab_jitter`: a change that helps one of them can cost
  rate in the other (P64 in `rust/UPSTREAM.md`).
- Write each number as an estimate, with the command and the date, in `docs/research/`. Raw output stays in `build/`.

The far end of the LAN lab is `rust/lab-relay`: the container `ombra-lab` in `~/docker/ombra-lab` on the home server.
Its address and its key are in `build/lab-relay`, which is not in git. Never put them, or an address or a host name of
the owner, into a tracked file.

- `scripts/lab.zsh relay <ssh target>` builds and starts the far end. It needs the SSH key of the owner (a YubiKey
  with a PIN and a touch), so ask the owner before you run it.
- Deploy it again after a change of `rust/lab-relay`, `rust/quinn-proto` or `rust/obscura-core/src/test_relay/exit.rs`.
  When no relay answers or `build/lab-relay` is not there, deploy it again too.
- `exit.rs` must not use another part of the crate: `rust/lab-relay` builds that file alone, because on Linux the core
  needs the desktop client of upstream.
