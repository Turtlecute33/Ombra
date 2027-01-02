#!/bin/zsh
# Prints the facts of an Android device that matter for the speed and the battery use of Ombra: the hardware, the
# kernel, the power state, the network settings, and the installed app. It only reads: no install, no tap, no setting
# changes, no `uiautomator` (which disconnects accessibility services on the phone of the owner).
#
#   ANDROID_SERIAL=<serial> scripts/device-info.zsh [package]      package: default app.ombra
#
# The output has no address, no network name and no account data: the lines of Wi-Fi are only the rate, the band and
# the signal. Do not add `ip addr`, `dumpsys wifi` or `dumpsys connectivity` without a filter, and do not put the
# serial into a tracked file. Some values need root or are hidden on a release build of Android: the line then says
# "not readable". The numbers are the state of one moment.
set -uo pipefail

readonly PACKAGE=${1:-app.ombra}
readonly REPO_DIR=${0:A:h:h}
[[ -n ${ANDROID_SERIAL:-} ]] || { print -u2 -- "error: set ANDROID_SERIAL to the device (adb devices)"; exit 1 }

sh() { adb shell "$@" 2>/dev/null | tr -d '\r' }
prop() { sh getprop $1 }
row() { printf '  %-34s %s\n' "$1" "${2:-not readable}" }
section() { print -- "\n## $1" }

section "Device"
row "Maker, model, device" "$(prop ro.product.manufacturer) $(prop ro.product.model) ($(prop ro.product.device))"
row "Android, API, security patch" "$(prop ro.build.version.release), $(prop ro.build.version.sdk), $(prop ro.build.version.security_patch)"
row "Build" "$(prop ro.build.id) $(prop ro.build.type) $(prop ro.build.tags)"
row "Kernel" "$(sh uname -r)"
row "SoC" "$(prop ro.soc.manufacturer) $(prop ro.soc.model), hardware $(prop ro.hardware)"
row "ABIs, page size" "$(prop ro.product.cpu.abilist), $(sh getconf PAGE_SIZE) bytes"
row "Memory" "$(sh cat /proc/meminfo | awk '/MemTotal|MemAvailable|SwapTotal/ { printf "%s %d MB  ", $1, $2 / 1024 }')"

section "CPU"
# One line for each frequency policy: its cores, the range of the clock, the governor.
sh 'for p in /sys/devices/system/cpu/cpufreq/policy*; do
  [ -d $p ] || continue
  echo "  cores $(cat $p/related_cpus): $(( $(cat $p/cpuinfo_min_freq) / 1000 )) to $(( $(cat $p/cpuinfo_max_freq) / 1000 )) MHz, governor $(cat $p/scaling_governor), now $(( $(cat $p/scaling_cur_freq) / 1000 )) MHz"
done'
row "Capacity of each core" "$(sh 'cat /sys/devices/system/cpu/cpu*/cpu_capacity' | tr '\n' ' ')"
row "Core types (CPU part)" "$(sh cat /proc/cpuinfo | awk -F': ' '/CPU part/ { print $2 }' | uniq -c | awk '{ printf "%sx %s  ", $1, $2 }')"
features=$(sh cat /proc/cpuinfo | awk -F': ' '/^Features/ { print $2; exit }')
wanted=()
for feature in aes pmull sha2 sha3 sve sve2 mte bti paca; do
  [[ " $features " == *" $feature "* ]] && wanted+=($feature) || wanted+=("no-$feature")
done
row "Features for the ciphers and MTE" "$wanted"
row "Online cores" "$(sh cat /sys/devices/system/cpu/online)"

section "Power and heat"
# temperature: tenths of a degree. status: 2 = charging, 3 = discharging, 5 = full.
row "Battery" "$(sh dumpsys battery | awk -F': ' '$1 ~ /^  (level|status|temperature|AC powered|USB powered|Wireless powered)$/ { gsub(/^ +/, "", $1); printf "%s=%s  ", $1, $2 }')"
row "Power save, Doze (deep, light)" "low_power=$(sh settings get global low_power), $(sh dumpsys deviceidle get deep), $(sh dumpsys deviceidle get light)"
row "Thermal status" "$(sh dumpsys thermalservice | awk '/Thermal Status/ { print $NF; exit }')"
sh dumpsys thermalservice | awk '/Current temperatures from HAL/ { on = 1; next } /Current cooling devices/ { on = 0 } on && /mName=/ { match($0, /mValue=[0-9.-]+/); value = substr($0, RSTART + 7, RLENGTH - 7); match($0, /mName=[^,}]+/); printf "  %-34s %s C\n", "  " substr($0, RSTART + 6, RLENGTH - 6), value }' | head -12

section "Network (no addresses)"
row "Interfaces that are up" "$(sh ip -br link | awk '$2 == "UP" || $2 == "UNKNOWN" { printf "%s ", $1 }')"
row "Wi-Fi link" "$(sh dumpsys wifi | awk '/mWifiInfo/ { n = split($0, part, ", "); for (i = 1; i <= n; i++) if (part[i] ~ /^(Wi-Fi standard|RSSI|Link speed|Tx Link speed|Rx Link speed|Frequency|Max Supported)/) printf "%s  ", part[i]; exit }')"
row "rmem_max, wmem_max" "$(sh cat /proc/sys/net/core/rmem_max), $(sh cat /proc/sys/net/core/wmem_max)"
row "TCP congestion control" "$(sh cat /proc/sys/net/ipv4/tcp_congestion_control)"
row "Queue of wlan0" "$(sh tc qdisc show dev wlan0 | head -1)"
row "Private DNS" "$(sh settings get global private_dns_mode)"

section "VPN settings of the system"
row "Always-on VPN app" "$(sh settings get secure always_on_vpn_app)"
row "Block connections without VPN" "$(sh settings get secure always_on_vpn_lockdown)"

section "App $PACKAGE"
dump=$(sh dumpsys package $PACKAGE)
if [[ $dump != *versionName=* ]]; then
  row "Installed" "no"
  exit 0
fi
row "Version" "$(print -- $dump | awk -F= '/versionName=/ && !name { name = $2 } /versionCode=/ && !code { split($2, part, " "); code = part[1] } END { print name " (" code ")" }')"
row "Installed, updated" "$(print -- $dump | awk -F= '/firstInstallTime=|lastUpdateTime=/ { printf "%s  ", $2 }')"
row "Debuggable" "$([[ $dump == *DEBUGGABLE* ]] && print yes || print no)"
apk=$(sh pm path $PACKAGE | awk -F: '/base.apk/ { print $2; exit }')
installed_sha=$(sh sha256sum $apk | awk '{ print $1 }')
row "SHA-256 of the installed APK" "$installed_sha"
# The release folders of the repo: build/release-<version>/Ombra-<version>.apk.
match="no APK of build/release-* has this hash"
for file in $REPO_DIR/build/release-*/Ombra-*.apk(N); do
  [[ $(shasum -a 256 $file | awk '{ print $1 }') == $installed_sha ]] && match="the same as ${file#$REPO_DIR/}"
done
row "Compared with the repo" "$match"
row "Standby bucket" "$(sh am get-standby-bucket $PACKAGE)"
row "Background restriction" "$(sh cmd appops get $PACKAGE RUN_ANY_IN_BACKGROUND | head -1)"
row "On the battery exemption list" "$([[ $(sh dumpsys deviceidle whitelist) == *$PACKAGE* ]] && print yes || print no)"
vpn_pid=$(sh pidof $PACKAGE:vpn)
row "Process :vpn" "${vpn_pid:+pid $vpn_pid}"
if [[ -n $vpn_pid ]]; then
  row "  threads of :vpn" "$(sh ps -T -p $vpn_pid -o TID,NI,PCPU,TIME,CMD | awk 'NR > 1 { n++ } /tokio|ombra-tun|ombra-ipc|ombra-net|ombra-cfg/ { printf "%s(nice %s, %s) ", $5, $2, $4 } END { printf "- %d threads", n }')"
  row "  memory of :vpn" "$(sh dumpsys meminfo $vpn_pid | awk '/TOTAL PSS|TOTAL RSS/ { printf "%s %s %d MB  ", $1, $2, $3 / 1024 } /Native Heap/ && !n++ { printf "native heap %d MB  ", $3 / 1024 }')"
fi
# The line of the app in the estimate of Android, in mAh. Android splits the energy of the radio by packets.
uid=$(print -- $dump | awk -F'[= ]+' '/ (userId|appId)=/ { for (i = 1; i < NF; i++) if ($i == "userId" || $i == "appId") { print $(i + 1) - 10000; exit } }')
row "Battery use since the last charge" "$(sh dumpsys batterystats --usage | awk -v uid="UID u0a$uid:" '/Computed drain/ { gsub(/^ +/, ""); printf "%s  |  ", $0 } index($0, uid) { gsub(/^ +/, ""); print; exit }' | cut -c1-220)"
