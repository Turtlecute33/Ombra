<div align="center">

<img src="docs/images/icon.png" width="96" alt="Ombra logo">

# Ombra

**Open-source Android client for Obscura VPN, built for speed and privacy.**<br>
An unofficial alternative to the official app. In my tests, downloads are about 13x faster
(estimate). No trackers, no Google Play Services.

[![Android 16+](https://img.shields.io/badge/Android-16%2B-3DDC84?logo=android&logoColor=white)](#download)
[![GrapheneOS](https://img.shields.io/badge/GrapheneOS-ready-FF6025)](#security)
[![Release](https://img.shields.io/github/v/release/Turtlecute33/Ombra?include_prereleases&color=FF6025)](https://github.com/Turtlecute33/Ombra/releases)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue)](LICENSE)

<img src="docs/images/banner.svg" width="100%" alt="Ombra for Obscura VPN: your phone, then a relay that sees your IP address, then an exit that sees your traffic">

[Download](#download) · [How it works](#how-it-works) ·
[Ombra vs the official app](#ombra-vs-the-official-obscura-app) · [Features](#features) ·
[Security](#security) · [Privacy](#privacy)

</div>

## Why Ombra

[Obscura VPN](https://obscura.net) sends your traffic through two hops. The entry relay sees your
IP address, and the exit sees your traffic. No server sees the two together.

Its Android app was slow on my phone: about 30 Mbit/s on a Wi-Fi network that gives 1.2 Gbit/s
(estimates). I made Ombra because I wanted a client for the same service that is:

- **Fast**: a data path made for phones. It also uses much less CPU time for each GB.
- **Native**: Jetpack Compose on top of the Obscura Rust core, with my own patches. No WebView.
- **Flexible**: you select the entry relay, the exit, the protocol and the hosting providers.
- **Private**: no analytics and no crash reporting. [Privacy](#privacy) lists each host that it
  contacts.

## How it works

1. **Log in** with your Obscura account number, or create an account in the app.
2. **Choose a route**: an entry relay and an exit, or "Fastest" for each of them.
3. **Tap Connect.** Android asks you to allow the VPN at the first connect.
4. **Turn on the kill switch**: "Always-on VPN" and "Block connections without VPN" are settings of
   Android. Ombra shows their status and opens the correct page.

<p align="center">
<img src="docs/screenshots/connect.png" width="30%" alt="Ombra connect screen: protected, with an entry relay in Frankfurt and an exit in Zürich">
<img src="docs/screenshots/locations.png" width="30%" alt="Ombra locations screen: pinned exits and the list of countries">
<img src="docs/screenshots/settings.png" width="30%" alt="Ombra settings screen: connection, DNS, split tunnelling and kill switch status">
</p>

## Ombra vs the official Obscura app

All numbers are **estimates**: the median of three 10 s runs for each cell, all configurations in
random order, exits in the same city. Phone: Pixel 9 Pro XL, Android 17, one 5 GHz Wi-Fi network.

| | Official app 1.185 | Ombra 0.2.10, Stealth with padding | Ombra, Speed | Ombra, TCP/TLS |
|---|---|---|---|---|
| Download, 4 streams | ~30 Mbit/s | **~400 Mbit/s** (~13x) | **~405 Mbit/s** (~13x) | **~475 Mbit/s** (~16x) |
| Download, 1 stream | ~50 Mbit/s | **~325 Mbit/s** (~6x) | **~335 Mbit/s** (~7x) | **~390 Mbit/s** (~8x) |
| Upload, 4 streams | ~70 Mbit/s | **~165 Mbit/s** (~2.4x) | **~390 Mbit/s** (~6x) | **~420 Mbit/s** (~6x) |
| Ping during an upload | ~430 to 470 ms | **~27 ms** | **~37 ms** | **~48 ms** |
| Idle ping | ~21 ms | ~25 ms | ~25 ms | ~25 ms |
| CPU time per GB downloaded | ~225 s | **~19 s** | **~20 s** | **~20 s** |

Without a VPN, the network gave about 1.2 Gbit/s down and 600 Mbit/s up. The official app ran with
its default settings (padding off); with padding on, it gave the same speeds. On 2 of its 6 connects
it chose UDP port 53 and fell to about 5 Mbit/s, and the medians include these runs. The WireGuard
app with the Obscura configuration gave about 290 Mbit/s down (4 streams) and 225 Mbit/s up.

Ombra 0.2.12 against 0.2.11, Stealth with padding, another network (estimates): 320 -> 680 Mbit/s
down and 170 -> 355 Mbit/s up with 4 streams, 325 -> 480 down and 100 -> 175 up with 1 stream. The
ping during a transfer went up by about 5 ms (upload) and 9 ms (download). The method and the raw
numbers are in [docs/research/device-test.md](docs/research/device-test.md).

The largest gain comes from TUN writes in their own thread and one worker thread for the Rust core.
Small packets share one padded packet, for about 10x less upload than one padded packet each.

## Features

- **Three protocols**: Stealth (WireGuard in QUIC, padded by default), Speed (WireGuard over UDP)
  and TCP/TLS. All of them use the two-hop relay.
- **Entry relay and exit**: by country, city or server, or "Fastest". Pin your favourites.
- **New exit address in one tap**: go to another server in the same city, for example when a
  service blocks the address of the exit.
- **DNS and routing**: DNS content blocking, custom DNS servers, split tunnelling, local network
  access and MTU options.
- **Stable connection**: a switch between Wi-Fi and mobile data keeps the tunnel. The relay race
  avoids UDP port 53 unless it is clearly faster.
- **Quick controls**: a Quick Settings tile, shortcuts and the kill switch status.

## Security

| Risk | What Ombra does |
|---|---|
| One company hosts the two hops | You can ask for different hosting providers for the entry relay and the exit, and exclude providers from each. A server with no known provider is not used where a rule applies. The provider names come with the app. |
| Sessions that can be linked | A new WireGuard key every 30 days, every day or at each connect. The exit can link your sessions only while it sees the same key. |
| Stolen keys | An Android Keystore key (StrongBox when available) encrypts the WireGuard key and the config file with your account number and login token. The config file stays plain text only when the Keystore cannot store a key. |
| Another person with your phone | The screen lock guards the account number: show, copy, add time, log out and delete. Screenshots are blocked on the account screens. A copied number is cleared after 60 s. |
| Logs | No log files, and almost nothing in logcat, unless you turn on Diagnostics. |
| A memory bug | The VPN core is written in Rust and runs in its own process, with memory tagging (MTE) where the system has it on. |

- **Speed mode is visible.** Use it only on networks that do not block WireGuard. Networks can see it
  and can tell which exit server you use. The relay cannot check that packets come from you.
- **An Android VPN covers only the profile that it runs in.** Apps in a Private Space, a work
  profile or another user need their own VPN.

## Privacy

No analytics, no crash reporting, no Google Play Services and no third-party SDK. The Kotlin code
makes no network calls: the Rust core makes all of them. Ombra connects only to these hosts:

- **The Obscura API**: `v1.api.prod.obscura.net` (built-in first address `66.42.95.12`). If it does
  not answer: the backup domain `crimsonlance.net`, then the backup API host that you set in
  Advanced. Ombra calls the API at start, after a login, every 12 h, at each connect and for account
  actions.
- **The entry relays** of the Obscura relay list, for the relay race and the tunnel. The exit gets
  your traffic only through the relay.
- **Only for a debug bundle, after you agree**: DNS lookups of `www.apple.com`, `google.com` and the
  Obscura API host through the DNS server of your network. Also HTTPS requests to `www.apple.com`,
  `google.com` and the Obscura API (also with `apple.com` and `google.com` as the TLS name).

Before you use it, know this:

- **The API calls go outside the tunnel**, also in Stealth mode. The network can see the name of the
  API (in the DNS lookup and in TLS), and the API sees your IP address. The User-Agent
  `Ombra-Android/<version>` tells the API that you use Ombra, as its documentation asks.
- **Referral**: when you create an account, a switch (on by default) adds the Obscura referral code
  of the Ombra developer. After your first payment, you and the developer each get one free month.
  Obscura links the two accounts until one month after the free months. Turn the switch off, and
  Ombra sends no referral. A login with an existing account never sends one.
- **Links and donations**: links, for example the payment page, open in your browser. A small
  donation card shows first 7 days after the install, then at most once each 3 months. It sends no
  notification and makes no request.

## Download

<a href="https://fonte.turtlecute.org/add/#https://github.com/Turtlecute33/Ombra"><img src="https://fonte.turtlecute.org/badge/get-it-on-fonte.svg" alt="Get Ombra on Fonte" height="80"></a>

[Fonte](https://github.com/Turtlecute33/Fonte) installs Ombra from this repository and keeps it up
to date. You can also get the APK from [Releases](https://github.com/Turtlecute33/Ombra/releases)
or from [Zapstore](https://zapstore.dev/apps/app.ombra).
Report problems in [Issues](https://github.com/Turtlecute33/Ombra/issues).

Ombra needs Android 16 or newer (API 36), an arm64 phone and an Obscura account.

Before you install, check the signing certificate. Its SHA-256 fingerprint is:

```text
484d7a1d0cc09100bde5e509d5c6050c7d75a43ba90a2b31e139ed02e70efb91
```

Compare it with the output of `apksigner verify --print-certs <file>.apk`, or use AppVerifier.
Do not install an APK with a different certificate.

## Build

Requirements: JDK 21, Android SDK 37, NDK 28.0.13004108, Rust 1.89.0 with the
`aarch64-linux-android` target, and cargo-ndk 4.

```sh
JAVA_HOME=/opt/homebrew/opt/openjdk@21 ./gradlew :app:assembleDebug :app:testDebugUnitTest
```

Release builds are signed with the key that `scripts/make-release-key.sh` makes; without it,
`assembleRelease` makes an unsigned APK. The release APK is about 12.7 MB, and the Rust core is about
9.2 MB of it (estimates). The layout, the tests and the release checks are in
[docs/DESIGN.md](docs/DESIGN.md), and the patches to the Rust core in
[rust/UPSTREAM.md](rust/UPSTREAM.md).

## Licence

Ombra is free software under the [GNU General Public License v3.0](LICENSE) (GPL-3.0-only). The Rust
core comes from [obscuravpn-client](https://github.com/Sovereign-Engineering/obscuravpn-client) by
Sovereign Engineering (GPL-3.0-only with a linking exception). Fonts: Manrope and JetBrains Mono
(OFL-1.1). The Rust crates and their licence texts are in
[app/src/main/assets/licenses](app/src/main/assets/licenses) and on the Licences screen of the app.

---

<sub>Ombra is an independent project. It is not made by, affiliated with or endorsed by Obscura.
"Obscura" is a trademark of its owner. More open-source apps by Turtlecute:
<a href="https://apps.turtlecute.org">apps.turtlecute.org</a>.</sub>
