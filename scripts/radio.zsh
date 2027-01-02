#!/bin/zsh
# Counts what the radio of a phone carries for the tunnel, while the phone does what it does: the packets and the bytes
# of the physical interfaces against those of the TUN, and how often the physical interfaces have traffic after a
# quiet time (a use of the radio). It only reads /proc/net/dev one time each second: no install, no tap, no load.
#
#   ANDROID_SERIAL=<serial> scripts/radio.zsh [seconds, default 300] [quiet gap in seconds, default 3]
#
# Use it with the VPN connected and the screen off, for the same time with two builds of the app, and compare:
#   "packets up for each TUN packet": what Ombra adds (QUIC ACK packets, liveness probes, keepalives; with padding each
#       one has the full size). Ombra patch P75 made this number smaller for sparse traffic.
#   "uses of the radio": the starts of traffic after a quiet gap. On mobile data each one keeps the radio on for some
#       seconds more.
#   "by the tunnel alone": the uses of the radio with no packet of an app on the TUN. These are the probes, the
#       keepalives and the handshakes of Ombra. The traffic of the apps does not change this number much, so it is
#       the number to compare between two builds (P75 removes the keepalive that came 10 s after an exchange).
# Limits: the counters have the traffic of all apps, also traffic outside the VPN, and two windows of time never have
# the same traffic, so this is an indication and not a comparison in turn (docs/research/measure.md). A phone on USB
# does not sleep as a phone on battery does. The numbers are estimates.
set -euo pipefail

readonly SECONDS_TO_WATCH=${1:-300} GAP=${2:-3}
[[ -n ${ANDROID_SERIAL:-} ]] || { print -u2 -- "error: set ANDROID_SERIAL to the device (adb devices)"; exit 1 }

print -- "watching /proc/net/dev for $SECONDS_TO_WATCH s ..."
adb shell "i=0; while [ \$i -le $SECONDS_TO_WATCH ]; do echo TICK; cat /proc/net/dev; sleep 1; i=\$((i+1)); done" | tr -d '\r' | awk -v gap=$GAP '
  # /proc/net/dev: name: rx_bytes rx_packets errs drop fifo frame compressed multicast tx_bytes tx_packets ...
  function kind(name) {
    if (name ~ /^tun/) return "tun"
    if (name ~ /^(wlan|rmnet|ccmni|eth|swlan|r_rmnet)/ && name !~ /^rmnet_ipa/) return "phy"
    return ""
  }
  /^TICK/ {
    if (tick > 1) {
      # The traffic of the second before this tick.
      if (up["phy"] + down["phy"] > 0) {
        active++
        if (quiet >= gap || !started) uses++
        started = 1
        quiet = 0
      } else {
        quiet++
        if (quiet > longest) longest = quiet
      }
      for (k in up) { total_up[k] += up[k]; total_down[k] += down[k]; bytes_up[k] += b_up[k]; bytes_down[k] += b_down[k] }
    }
    delete up; delete down; delete b_up; delete b_down
    tick++
    next
  }
  {
    split($0, half, ":")
    name = half[1]; gsub(/ /, "", name)
    k = kind(name)
    if (k == "" || split(half[2], n, " ") < 10) next
    if (name in rx_p) {
      down[k] += n[2] - rx_p[name]; up[k] += n[10] - tx_p[name]
      b_down[k] += n[1] - rx_b[name]; b_up[k] += n[9] - tx_b[name]
      # The packets of each second, for the uses of the radio by the tunnel alone.
      both = n[2] - rx_p[name] + n[10] - tx_p[name]
      if (k == "phy") { second[name, tick] = both; all[name] += both } else tun_second[tick] += both
    }
    rx_b[name] = n[1]; rx_p[name] = n[2]; tx_b[name] = n[9]; tx_p[name] = n[10]
    seen[k] = seen[k] " " name
  }
  END {
    secs = tick - 2
    if (secs < 1) { print "no data"; exit 1 }
    # The kernel sends a packet of an app to the TUN interface (its tx counters), and the VPN app writes a packet for
    # the apps into it (its rx counters).
    printf "%d s. Physical interfaces: %d packets up (%d bytes), %d down (%d bytes). TUN: %d packets from the apps (%d bytes), %d to them (%d bytes).\n",
      secs, total_up["phy"], bytes_up["phy"], total_down["phy"], bytes_down["phy"], total_up["tun"], bytes_up["tun"], total_down["tun"], bytes_down["tun"]
    if (total_up["tun"] > 0)
      printf "packets up for each TUN packet: %.2f, bytes up for each TUN byte: %.2f\n", total_up["phy"] / total_up["tun"], bytes_up["phy"] / bytes_up["tun"]
    else
      print "no packet from the apps on a TUN interface: is the VPN connected?"
    if (total_down["tun"] > 0)
      printf "packets down for each TUN packet: %.2f, bytes down for each TUN byte: %.2f\n", total_down["phy"] / total_down["tun"], bytes_down["phy"] / bytes_down["tun"]
    printf "seconds with traffic on a physical interface: %d of %d (%.0f %%)\n", active, secs, active * 100 / secs
    printf "uses of the radio (traffic after %d s or more without traffic): %d, that is %.1f for each minute; longest quiet time %d s\n", gap, uses, uses * 60 / secs, longest
    # The interface of the tunnel is the one with the most packets. A use of it with no packet on the TUN, from the
    # second before its start to the start of the next use, has only packets that Ombra makes itself.
    for (name in all) if (main == "" || all[name] > all[main]) main = name
    started = 0; quiet = 0
    for (s = 2; s < tick; s++) {
      if (second[main, s] > 0) {
        if (quiet >= gap || !started) {
          if (started && of_apps == 0) alone++
          main_uses++; started = 1; of_apps = tun_second[s - 1]
        }
        quiet = 0
      } else quiet++
      if (started) of_apps += tun_second[s]
    }
    if (started && of_apps == 0) alone++
    printf "uses of the radio on %s: %d, and %d of them by the tunnel alone (no packet of an app on the TUN), that is %.1f for each minute\n", main, main_uses, alone, alone * 60 / secs
  }'
