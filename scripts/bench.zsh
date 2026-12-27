#!/bin/zsh
# Measures an installed VPN app on a real link, against a far end that you control. scripts/probe (Go, only the
# standard library) makes the load on this Mac or on the phone, and is the far end on a server. A speed test has an
# unknown server, one short run and only the rate. This script has a fixed far end, loads at a fixed rate, the states
# in turn, and the numbers that the app controls: the delay that a load adds, the CPU time of the VPN process for each
# GB, the bytes on the physical interface and the TCP segments that were sent again.
#
#   scripts/bench.zsh serve <ssh host> [port]               start the far end on a server of yours, until Control-C
#   scripts/bench.zsh run [-d] <state> [rounds]             the plan for one state of the app
#   scripts/bench.zsh ab [-d] <state A> <state B> <rounds>  two states in turn (A, B, B, A, ...), then compare
#   scripts/bench.zsh compare <file A> <file B>             the table of scripts/lab.zsh compare for two result files
#
# First use the labs (scripts/lab.zsh): they compare two builds without a network, and they repeat within some percent.
# This script shows if a real link agrees. A real relay and a radio add noise that no method removes, so: compare
# only the two sides of one "ab", use 5 or more rounds, and believe only a change with the word "clear".
# Run "ab" one time with the same state on both sides: its changes show the noise of your link. Decide before a run
# which number you test: a table has many numbers, and about 1 of 100 gets "clear" by chance.
#
# state: a name for what you compare, for example "off" and "on", two builds, two settings, or Ombra and the official
#     app. The script asks you to set each state and waits. It does not touch the app.
# -d: on the Android device of ANDROID_SERIAL in place of this Mac. The probe goes to /data/local/tmp, runs with adb
#     shell (its traffic is in the VPN) and is removed at the end. Nothing is installed.
# serve: copies the probe to the server and runs it there. The port must be open for TCP and UDP in the firewall of
#     the server. The far end has a new random key each time, permits one test at a time, and ends with the SSH
#     session or after 3 hours. The address and the key are in build/bench/server while it runs.
#     Without SSH: run "ombra-probe serve" on the server by hand, and set BENCH_SERVER (IP:PORT) and BENCH_KEY here.
#
# BENCH_PLAN: the phases of a round. Default: idle download_25 upload_10 download_max upload_max. A number is a rate
#     in Mbit/s on 1 TCP stream: use rates below the limit of the link, so that the rate is the same on both sides
#     and only the cost changes. "max" is BENCH_STREAMS streams (4) without a limit: on a fast link, one phase moves
#     more than 1 GB, and it cannot show more than the line of the server. Remove the "max" phases on mobile data.
# BENCH_SECS: the time of each load (20). The first 3 s are not in the rate and not in the delay.
# BENCH_LINK: a name for the link in the result lines (link). Both sides of a comparison need the same name.
# BENCH_PROCESS: the process whose CPU time is measured. Default: app.ombra.mac.daemon, with -d app.ombra:vpn.
# BENCH_WIRE: the physical interface. Default: en0, with -d wlan0. Its counters have all traffic of the machine, as
#     has the CPU time of the VPN process: close the programs that use the network.
# BENCH_SETTLE: the wait after a change of the state (15 s), for the connect and the first packets.
#
# Results: mbit (after the warm-up), worst_s_mbit (the slowest second), ping_* (UDP echo to the far end during the
# phase, at random times with a mean of 20 ms), added_* (the delay during the load minus the delay in the 3 s before
# it), ping_loss_pct, retrans (of the sender: the server for a download), vpn_cpu_pct, vpn_cpu_ms_per_gb,
# wire_up_mbit and wire_down_mbit, rssi_dbm, battery_c. tunnel_ended counts the tests that failed.
# All numbers are estimates for one link at one time.
set -euo pipefail

readonly SELF=${0:A} REPO_DIR=${0:A:h:h}
readonly OUT_ROOT=$REPO_DIR/build/bench
readonly DEVICE_DIR=/data/local/tmp/ombra-bench
readonly -a PLAN=(${=BENCH_PLAN:-idle download_25 upload_10 download_max upload_max})

die() { print -u2 -- "error: $*"; exit 1 }
usage() { awk 'NR > 1 && !/^#/ { exit } NR > 1 { print substr($0, 3) }' $SELF; exit 2 }
# A state name is a part of a file name.
state() { [[ $1 == [[:alnum:]._-]## ]] || die "a state name has only letters, digits, '.', '_' and '-': $1" }

# Builds the probe for one system and prints its path. The probe has no dependency, so nothing is downloaded.
build() {
  local exe=$OUT_ROOT/bin/probe-$1-$2
  (cd $REPO_DIR/scripts/probe && CGO_ENABLED=0 GOTOOLCHAIN=local GOPROXY=off GOOS=$1 GOARCH=$2 \
    go build -trimpath -ldflags='-s -w' -o $exe .) >&2 || die "the build of the probe failed"
  print -- $exe
}

# Reads the far end and puts the probe in its place.
prepare() {
  server=${BENCH_SERVER:-} key=${BENCH_KEY:-}
  if [[ -z $server || -z $key ]]; then
    { IFS= read -r server && IFS= read -r key } 2>/dev/null <$OUT_ROOT/server \
      || die "no far end: run '$SELF serve <ssh host>' in another window, or set BENCH_SERVER and BENCH_KEY"
  fi
  if (( device )); then
    [[ -n ${ANDROID_SERIAL:-} ]] || die "set ANDROID_SERIAL to the device (adb devices)"
    exe=$(build linux arm64)
    adb shell -n "mkdir -p $DEVICE_DIR"
    adb push $exe $DEVICE_DIR/probe &>/dev/null || die "adb push failed"
    adb shell -n "chmod 755 $DEVICE_DIR/probe"
  else
    exe=$(build darwin arm64)
  fi
}
# Removes the probe from the device. Also after Ctrl-C, which skips an EXIT trap. zsh runs an EXIT trap of a function
# at the end of that function, so the traps are set outside of a function.
cleanup() { if (( device )); then adb shell -n "rm -rf $DEVICE_DIR" || true; fi }

# Runs one phase and appends its lines to a file. $1: the file, $2: the phase, $3: the number of the round,
# $4: more words for the result line.
measure() {
  local pid
  local -a args=(run -server $server -case ${BENCH_LINK:-link} -phase $2 -run $3 -secs ${BENCH_SECS:-20}
    -streams ${BENCH_STREAMS:-4})
  # The key goes in through the standard input or the environment, not as an argument.
  if (( device )); then
    pid=$(adb shell -n "pidof ${BENCH_PROCESS:-app.ombra:vpn}" || true)
    print -r -- $key | adb shell "cd $DEVICE_DIR && ./probe $args -pid ${${pid%% *}:-0} -wire ${BENCH_WIRE:-wlan0} -extra '$4'"
  else
    pid=$(pgrep -f ${BENCH_PROCESS:-app.ombra.mac.daemon} | head -1 || true)
    PROBE_KEY=$key $exe $args -pid ${pid:-0} -wire ${BENCH_WIRE:-en0} -extra "$4"
  fi | tee -a $1 || print -u2 -- "the phase $2 failed"
}

# The state of the radio and of the heat, as words for the result lines: a change of them between the two sides can
# look like a change of the app.
around() {
  local rssi
  if (( device )); then
    rssi=$(adb shell -n cmd wifi status | grep -m1 -o 'RSSI: -[0-9]*' || true)
    printf 'battery_c=%.1f%s\n' $(( $(adb shell -n dumpsys battery | sed -n 's/ *temperature: //p') / 10.0 )) "${rssi:+ rssi_dbm=${rssi#RSSI: }}"
  else
    rssi=$(system_profiler SPAirPortDataType 2>/dev/null | grep -m1 -o 'Signal / Noise: -[0-9]*' || true)
    print -- "${rssi:+rssi_dbm=${rssi#Signal / Noise: }}"
  fi
}

# Runs the plan one time. $1: the state, $2: the file, $3: the number of the round.
plan() {
  local phase extra=$(around)
  for phase in $PLAN; do
    print -u2 -- "==> round $3, $1: $phase"
    measure $2 $phase $3 "$extra"
    sleep 2
  done
}

ask() {
  print -u2 -n -- "\nSet the state \"$1\". Then press Return: "
  read -r
  print -u2 -- "==> wait ${BENCH_SETTLE:-15} s"
  sleep ${BENCH_SETTLE:-15}
}

# A VPN can get another exit server at a connect, and the exits are not equal.
exits() {
  local count=$(grep -h '^# peer' $1 | sort -u | wc -l)
  (( count <= 1 )) || print -- "note: \"$2\" came from $((count)) addresses (a new exit, or a new address of the line): its runs are not from one path"
}

(( $# )) || usage
readonly command=$1; shift
device=0
if [[ ${1:-} == -d ]]; then device=1; shift; fi
setopt extended_glob

case $command in
  serve)
    (( $# >= 1 && $# <= 2 )) || usage
    readonly host=$1 port=${2:-47800}
    exe=$(build linux ${BENCH_SERVER_ARCH:-amd64})
    address=$(ssh -G $host | awk '$1 == "hostname" { print $2 }')
    # The probe on the phone has no resolver: the far end must be a number.
    [[ $address == <->.<->.<->.<-> || $address == [[:xdigit:]:]## ]] || die "the SSH config of $host needs the IP address as HostName"
    [[ $address == *:* ]] && address="[$address]"
    key=$(openssl rand -hex 32)
    (umask 077; print -r -l -- $address:$port $key >$OUT_ROOT/server)
    # The server reads the key from the standard input, and ends when that closes: this process keeps it open.
    coproc { print -r -- $key; exec sleep 11000 }
    readonly holder=$!
    ended() { kill $holder 2>/dev/null || true; rm -f $OUT_ROOT/server }
    trap ended EXIT; trap 'ended; exit 130' INT TERM HUP
    scp -q $exe $host:.ombra-probe
    print -u2 -- "==> the far end runs on $address:$port (TCP and UDP). Control-C ends it."
    ssh $host "./.ombra-probe serve -temp -listen :$port" <&p
    ;;
  run)
    (( $# >= 1 && $# <= 2 )) || usage
    state $1
    trap cleanup EXIT; trap 'cleanup; exit 130' INT TERM HUP
    prepare
    readonly out=$OUT_ROOT/$(date +%Y%m%d-%H%M%S)-$1.txt
    for round in {1..${2:-1}}; do plan $1 $out $round; done
    exits $out $1
    print -- "raw output: $out"
    ;;
  ab)
    (( $# == 3 )) || usage
    readonly a=$1 b=$2 rounds=$3
    state $a; state $b
    trap cleanup EXIT; trap 'cleanup; exit 130' INT TERM HUP
    prepare
    readonly out=$OUT_ROOT/$(date +%Y%m%d-%H%M%S)-$a-vs-$b
    mkdir -p $out
    # The order changes in each round, so that a slow change of the link does not always hit the same side.
    now=
    for round in {1..$rounds}; do
      for turn in 1 2; do
        if (( (round + turn) % 2 == 0 )); then state=$a file=$out/a.txt; else state=$b file=$out/b.txt; fi
        [[ $state == $now ]] || ask $state
        now=$state
        plan $state $file $round
      done
    done
    print -- "\nA = $a, B = $b, $rounds rounds of $PLAN${${device:#0}:+ on $ANDROID_SERIAL}"
    $REPO_DIR/scripts/lab.zsh compare $out/a.txt $out/b.txt
    print
    exits $out/a.txt $a
    exits $out/b.txt $b
    print -- "raw output: $out"
    ;;
  compare)
    (( $# == 2 )) || usage
    $REPO_DIR/scripts/lab.zsh compare $1 $2
    ;;
  *) usage ;;
esac
