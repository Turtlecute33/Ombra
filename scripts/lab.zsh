#!/bin/zsh
# Runs the labs of the Rust core (rust/obscura-core/src/lab.rs: emulated links; lab/bench.rs: CPU cost and packet
# delay on the loopback interface) and compares two builds. The labs are ignored tests of the core, so nothing of
# them is in the app. Never downloads: the toolchain and the crates must be there (cargo fetch --locked).
#
#   scripts/lab.zsh run [-d] [-r] <test filter>                 one build: the working tree
#   scripts/lab.zsh ab [-d] [-r] <git ref> <rounds> <filter>... two builds in turn (ref, tree, tree, ref, ...), then compare
#   scripts/lab.zsh env [-d] [-r] <rounds> <settings A> <settings B> <filter>...
#                                                              one build, two sets of options in turn, then compare
#   scripts/lab.zsh compare <base file> <new file>             the table for two files of lab output
#   scripts/lab.zsh relay <ssh target> [address]               put the far end of -r on a server with Docker, or update it
#
# -d: on the Android device of ANDROID_SERIAL (a phone, or an emulator of the same ABI) in place of this Mac: the real
#     CPU and the Linux UDP path (GSO, GRO), no radio and no real relay. The test binary goes to /data/local/tmp, runs
#     with adb shell and is removed at the end. The script installs nothing and does not touch the app or its data.
# -r: the relay and the exit run on another machine of the LAN (rust/lab-relay, the far end of "relay") in place of this
#     process, so the packets go through a real interface, for example Wi-Fi. Only for lab::bench. The loopback
#     interface has less noise: use -r for what it cannot show (the queue of the interface, the radio), with 5 or more
#     rounds. With -d the VPN of the phone must be off, or leave the LAN out of the tunnel. One far end serves one
#     client at a time. docs/research/measure.md has the method.
# relay: copies rust/lab-relay, rust/quinn-proto and src/test_relay/exit.rs to ~/docker/ombra-lab on the server, and
#     builds and starts the container there. The server downloads the crates of Cargo.lock for the build. address is
#     the address of the server in the LAN (default: the host of the ssh target). The container listens only there,
#     on UDP port 47810. The address and the key are in build/lab-relay: the exit answers only a client with this key.
# ab: the ref is built in a temporary worktree with the lab files of the working tree, so that both sides are measured
#     in the same way. This fails when the ref does not have the functions that the lab files call.
# env: the working tree with two sets of options, each one a list of NAME=value with spaces between, for example
#     scripts/lab.zsh env 5 "LAB_IFACE=lo0 LAB_BIND=0" "LAB_IFACE=lo0 LAB_BIND=127.0.0.1" lab::bench::bench_padding
#     An empty list ("") is the build as it is. Both sides are one program, so only the options are different, and no
#     second build changes the result. Use it for each change that has an option in the lab.
# compare: for each case, phase and number, the median and the range of each side and the change of the median.
#     "clear": 5 or more runs on each side and the two ranges do not overlap (by chance in less than 1 of 100
#     comparisons of equal builds). Any other change can be noise. tunnel_ended counts the runs whose tunnel failed.
#
# The filter is a test name such as lab::bench::bench_padding or lab::lab_slow_uplink. LAB_REPEATS, LAB_SECS, LAB_CASES,
# LAB_SEED, LAB_CLIENT_CPU, LAB_ECN, LAB_SNDBUF and LAB_REPLY_TIMEOUT_MS go to the tests (see the two source files). LAB_COOL=<s> waits between the
# runs on a device, so that it cools. LAB_FEATURES is the cargo features of the working tree (for example
# connected-udp or phone), and LAB_BASE_FEATURES those of the ref of "ab": with the ref HEAD, "ab" then compares a
# build with a feature and a build without it. The numbers are estimates for one machine.
set -euo pipefail

readonly SELF=${0:A} REPO_DIR=${0:A:h:h}
readonly CRATE=rust/obscura-core
# Not the target dir of scripts/build-rust.zsh: other rustflags there would build each crate again at each switch.
readonly TARGET_ROOT=$REPO_DIR/build/lab-target
readonly DEVICE_DIR=/data/local/tmp/ombra-lab
readonly NDK_VERSION=${NDK_VERSION:-28.0.13004108}
readonly SDK_DIR=${ANDROID_HOME:-${ANDROID_SDK_ROOT:-$HOME/Library/Android/sdk}}
readonly -a LAB_FILES=(src/lab.rs src/lab src/test_relay.rs src/test_relay)
readonly -a LAB_ENV=(LAB_ECN LAB_REPEATS LAB_SECS LAB_CASES LAB_SEED LAB_CLIENT_CPU LAB_LOG LAB_RELAY_BBR LAB_RELAY LAB_RELAY_KEY LAB_IFACE LAB_SNDBUF LAB_REPLY_TIMEOUT_MS LAB_PATH LAB_BURST LAB_EXCHANGES LAB_GAP_MS LAB_QUIET_SECS)
# The far end of -r: its address with the port, and its key (written by "relay").
readonly RELAY_FILE=$REPO_DIR/build/lab-relay
readonly RELAY_PORT=47810

die() { print -u2 -- "error: $*"; exit 1 }

# Removes the worktree of an A/B and the test binaries on the device. Also after Ctrl-C, which skips an EXIT trap.
cleanup() {
  if [[ -n ${work:-} ]]; then
    git -C $REPO_DIR worktree remove --force $work/base 2>/dev/null || true
    rm -rf $work
  fi
  if (( device )); then adb shell "rm -rf $DEVICE_DIR" || true; fi
}
usage() { awk 'NR > 1 && !/^#/ { exit } NR > 1 { print substr($0, 3) }' $SELF; exit 2 }

# Builds the test binary of the crate in $1 into the target dir $2 and prints its path. $3: 1 for Android.
# $4: cargo features.
build() {
  local tree=$1 target=$2 device=$3 exe
  # Two words: zsh does not split the result of one expansion.
  local -a features=(${4:+--features} ${4:+$4})
  local -a cargo=(cargo test)
  if (( device )); then
    export ANDROID_NDK_HOME=$SDK_DIR/ndk/$NDK_VERSION
    [[ -d $ANDROID_NDK_HOME ]] || die "NDK $NDK_VERSION missing"
    cargo=(cargo ndk -t arm64-v8a -P 35 test)
  fi
  # rust-toolchain.toml and .cargo/config.toml are read from the working dir. rustup must not install a toolchain.
  (cd $tree/$CRATE && RUSTUP_AUTO_INSTALL=0 CARGO_TARGET_DIR=$target $cargo --release --lib --no-run --frozen $features) &>$target.log \
    || { tail -30 $target.log >&2; die "the build of $tree failed (log: $target.log)" }
  # The newest test binary: cargo-ndk does not pass on the JSON messages of cargo that name it.
  setopt local_options extended_glob
  local deps=$target/release/deps
  (( device )) && deps=$target/aarch64-linux-android/release/deps
  local -a found=($deps/obscuravpn_client-[0-9a-f]##(N.*om[1]))
  (( $#found )) || die "no test binary in $target"
  exe=$found[1]
  if (( device )); then
    # Without the debug sections the push is small; the symbol table stays for simpleperf.
    local -a strip=($ANDROID_NDK_HOME/toolchains/llvm/prebuilt/*/bin/llvm-strip(N))
    $strip[1] --strip-debug -o $exe.lab $exe
    exe=$exe.lab
  fi
  print -- $exe
}

# Runs the test filter $3 of the binary $1 (on the device: the pushed name $1), and appends the output to $2.
run() {
  local exe=$1 out=$2 filter=$3 device=$4 name
  # The settings of one side of "env": they come after the options of the caller, and win.
  local -a env=() side_env=(${=5:-})
  # On the device the words go through a shell again: a value such as "upload max" needs its quotes there.
  for name in $LAB_ENV; do
    [[ -n ${(P)name:-} ]] || continue
    if (( device )); then env+=("$name=${(qq)${(P)name}}"); else env+=("$name=${(P)name}"); fi
  done
  for name in $side_env; do
    [[ $name == [A-Z_]*=* ]] || die "not NAME=value: $name"
    if (( device )); then env+=("${name%%=*}=${(qq)${name#*=}}"); else env+=($name); fi
  done
  local -a args=($filter --exact --ignored --nocapture --test-threads=1)
  if (( device )); then
    print -- "# battery $(adb shell dumpsys battery | sed -n 's/ *temperature: //p') (0.1 C), $(adb shell dumpsys thermalservice 2>/dev/null | grep -m1 'Thermal Status')" | tee -a $out
    adb shell "cd $DEVICE_DIR && TMPDIR=$DEVICE_DIR $env ./$exe $args" 2>&1 | tee -a $out
    sleep ${LAB_COOL:-0}
  else
    env $env $exe $args 2>&1 | tee -a $out
  fi
}

push() {
  [[ -n ${ANDROID_SERIAL:-} ]] || die "set ANDROID_SERIAL to the device (adb devices)"
  adb shell "mkdir -p $DEVICE_DIR"
  adb push $1 $DEVICE_DIR/$2 >/dev/null
  adb shell "chmod 755 $DEVICE_DIR/$2"
}

compare() {
  awk -v base=$1 '
    function sorted(side, key,    i, j, t) {
      for (i = 1; i <= n[side, key]; i++) s[i] = v[side, key, i]
      for (i = 2; i <= n[side, key]; i++) for (j = i; j > 1 && s[j - 1] > s[j]; j--) { t = s[j]; s[j] = s[j - 1]; s[j - 1] = t }
      return n[side, key]
    }
    function stats(side, key,    m) {
      m = sorted(side, key)
      med[side] = (s[int((m + 1) / 2)] + s[int(m / 2) + 1]) / 2; lo[side] = s[1]; hi[side] = s[m]
    }
    # The test harness prints the name of the test in front of the first line of a test.
    { sub(/^test .* \.\.\. LAB /, "LAB ") }
    /^LAB / {
      side = (FILENAME == base) ? 1 : 2
      # The numbers of a run whose tunnel failed mean nothing: only the failure counts.
      failed = / tunnel_ended=1/
      for (i = 2; i <= NF; i++) {
        split($i, kv, "=")
        if (kv[1] == "case") c = kv[2]; else if (kv[1] == "phase") p = kv[2]
        else if (kv[1] != "run" && kv[2] != "NaN" && (!failed || kv[1] == "tunnel_ended")) {
          key = c " / " p SUBSEP kv[1]
          v[side, key, ++n[side, key]] = kv[2] + 0
          if (!(key in seen)) { seen[key] = 1; order[++count] = key }
        }
      }
    }
    END {
      for (k = 1; k <= count; k++) {
        key = order[k]; split(key, part, SUBSEP)
        if (!n[1, key] || !n[2, key]) continue
        stats(1, key); stats(2, key)
        if (part[2] == "tunnel_ended") { sum[1] = sum[2] = 0
          for (side = 1; side <= 2; side++) for (i = 1; i <= n[side, key]; i++) sum[side] += v[side, key, i] }
        if (med[1] == 0 && med[2] == 0 && !(part[2] == "tunnel_ended" && sum[1] + sum[2] > 0)) continue
        if (part[1] != group) { group = part[1]; printf "\n%s\n", group }
        change = med[1] ? sprintf("%+.1f %%", (med[2] - med[1]) * 100 / med[1]) : "-"
        clear = (n[1, key] >= 5 && n[2, key] >= 5 && (lo[2] > hi[1] || hi[2] < lo[1])) ? "clear" : ""
        if (part[2] == "tunnel_ended") { printf "  %-20s %d of %d runs  ->  %d of %d runs\n", part[2], sum[1], n[1, key], sum[2], n[2, key]; continue }
        printf "  %-20s %11.2f [%.2f .. %.2f] n=%d  ->  %11.2f [%.2f .. %.2f] n=%d  %9s  %s\n", part[2], med[1], lo[1], hi[1], n[1, key], med[2], lo[2], hi[2], n[2, key], change, clear
      }
    }' $1 $2
}

(( $# )) || usage
readonly command=$1; shift
device=0
while [[ ${1:-} == -[dr] ]]; do
  if [[ $1 == -d ]]; then
    device=1
  else
    { IFS= read -r LAB_RELAY && IFS= read -r LAB_RELAY_KEY } 2>/dev/null <$RELAY_FILE \
      || die "no far end: run '$SELF relay <ssh target>' first"
  fi
  shift
done
# On this Mac the socket of the client is bound to the interface of the route to the far end, as the Mac daemon binds
# its socket. Only such a socket gets a peer (connected-udp).
if [[ -n ${LAB_RELAY:-} ]] && (( ! device )); then
  : ${LAB_IFACE:=$(route -n get ${LAB_RELAY%:*} | awk '$1 == "interface:" { print $2 }')}
fi
readonly side=${${device:#0}:+device}
mkdir -p $TARGET_ROOT

case $command in
  run)
    (( $# == 1 )) || usage
    exe=$(build $REPO_DIR $TARGET_ROOT/new-${side:-host} $device "${LAB_FEATURES:-}")
    if (( device )); then
      trap cleanup EXIT; trap 'cleanup; exit 130' INT TERM HUP
      push $exe new; exe=new
    fi
    run $exe /dev/null $1 $device
    ;;
  ab)
    (( $# >= 3 )) || usage
    readonly ref=$1 rounds=$2
    readonly -a filters=(${@:3})
    readonly work=$(mktemp -d)
    trap cleanup EXIT; trap 'cleanup; exit 130' INT TERM HUP
    git -C $REPO_DIR worktree add --quiet --detach $work/base $ref
    for file in $LAB_FILES; do
      rm -rf $work/base/$CRATE/$file
      cp -R $REPO_DIR/$CRATE/$file $work/base/$CRATE/$file
    done
    # lab/bench.rs uses the TUN code of the app on Android.
    sed -i '' 's/^mod tunnel;$/pub(crate) mod tunnel;/' $work/base/$CRATE/src/android/mod.rs
    print -u2 -- "==> build $ref"
    base=$(build $work/base $TARGET_ROOT/base-${side:-host} $device "${LAB_BASE_FEATURES:-}")
    print -u2 -- "==> build the working tree"
    new=$(build $REPO_DIR $TARGET_ROOT/new-${side:-host} $device "${LAB_FEATURES:-}")
    if (( device )); then
      push $base base; push $new new
      base=base new=new
    fi
    readonly out=$TARGET_ROOT/ab-$(date +%Y%m%d-%H%M%S)
    mkdir -p $out
    # The order changes in each round, so that heat and other drift do not always hit the same side.
    for round in {1..$rounds}; do
      for filter in $filters; do
        for turn in 1 2; do
          if (( (round + turn) % 2 == 0 )); then
            print -u2 -- "==> round $round of $rounds, $filter: $ref"
            run $base $out/base.txt $filter $device >/dev/null
          else
            print -u2 -- "==> round $round of $rounds, $filter: working tree"
            run $new $out/new.txt $filter $device >/dev/null
          fi
        done
      done
    done
    print -- "base = $ref, new = the working tree, $rounds rounds of $filters${side:+ on $ANDROID_SERIAL}"
    compare $out/base.txt $out/new.txt
    print -- "\nraw output: $out"
    ;;
  env)
    (( $# >= 4 )) || usage
    readonly rounds=$1 settings_a=$2 settings_b=$3
    readonly -a filters=(${@:4})
    exe=$(build $REPO_DIR $TARGET_ROOT/new-${side:-host} $device "${LAB_FEATURES:-}")
    if (( device )); then
      trap cleanup EXIT; trap 'cleanup; exit 130' INT TERM HUP
      push $exe new; exe=new
    fi
    readonly out=$TARGET_ROOT/env-$(date +%Y%m%d-%H%M%S)
    mkdir -p $out
    print -r -- "A: $settings_a" >$out/settings.txt; print -r -- "B: $settings_b" >>$out/settings.txt
    # The order changes in each round, as in "ab".
    for round in {1..$rounds}; do
      for filter in $filters; do
        for turn in 1 2; do
          if (( (round + turn) % 2 == 0 )); then
            print -u2 -- "==> round $round of $rounds, $filter: A ($settings_a)"
            run $exe $out/a.txt $filter $device $settings_a >/dev/null
          else
            print -u2 -- "==> round $round of $rounds, $filter: B ($settings_b)"
            run $exe $out/b.txt $filter $device $settings_b >/dev/null
          fi
        done
      done
    done
    print -- "A = ($settings_a), B = ($settings_b), $rounds rounds of $filters${side:+ on $ANDROID_SERIAL}"
    compare $out/a.txt $out/b.txt
    print -- "\nraw output: $out"
    ;;
  compare)
    (( $# == 2 )) || usage
    compare $1 $2
    ;;
  relay)
    (( $# >= 1 && $# <= 2 )) || usage
    readonly target=$1 address=${2:-${1#*@}}
    [[ $address == <->.<->.<->.<-> ]] || die "give the address of the server in the LAN as the second word"
    # The key of the last time stays, so that a client with the old file still works.
    key=
    if [[ -r $RELAY_FILE ]]; then { read -r && IFS= read -r key } <$RELAY_FILE; fi
    [[ -n $key ]] || key=$(openssl rand -hex 32)
    (umask 077; print -r -l -- $address:$RELAY_PORT $key >$RELAY_FILE)
    # The folder of the server: the two Docker files, the key, and the three source parts under src/.
    readonly work=$(mktemp -d)
    trap 'rm -rf $work' EXIT; trap 'rm -rf $work; exit 130' INT TERM HUP
    mkdir -p $work/src/lab-relay $work/src/obscura-core/src/test_relay
    cp $REPO_DIR/rust/lab-relay/{compose.yaml,Dockerfile,.dockerignore} $work
    cp -R $REPO_DIR/rust/lab-relay/{Cargo.toml,Cargo.lock,rust-toolchain.toml,src} $work/src/lab-relay
    cp -R $REPO_DIR/rust/quinn-proto $work/src
    cp $REPO_DIR/$CRATE/src/test_relay/exit.rs $work/src/obscura-core/src/test_relay
    (umask 077; print -r -l -- LAB_RELAY_KEY=$key LAB_RELAY_ADDRESS=$address >$work/.env)
    # One SSH connection. The key is in the archive, not in an argument.
    COPYFILE_DISABLE=1 tar --no-xattrs -C $work -czf - . | ssh $target 'set -e; umask 077
      mkdir -p ~/docker/ombra-lab; cd ~/docker/ombra-lab; rm -rf src; tar -xzf -
      docker compose up -d --build --quiet-pull; docker compose ps
      echo "server: $(uname -m), $(nproc) CPUs"'
    print -- "the far end is $address:$RELAY_PORT (UDP). Use it with: $SELF run -r lab::bench::bench_padding"
    ;;
  *) usage ;;
esac
