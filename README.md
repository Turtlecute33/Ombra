<p align="center">
  <img src="docs/images/banner.svg" alt="Ombra: a fast, private Android client for Obscura VPN" width="100%">
</p>

# Ombra

An independent Android client for [Obscura VPN](https://obscura.net), built for speed and privacy: a
native Jetpack Compose app on top of the upstream Obscura Rust core, with our own patches. Ombra is not
made by Obscura.

Android 16 or newer (API 36), arm64.

## Changes from the official app

**Speed**

- **A data path for phones.** TUN writes run in their own thread, the Rust core uses one worker thread,
  and its threads get normal Linux scheduling. This is the largest gain: downloads about 13x faster.
- **Speed mode.** Plain WireGuard over UDP through the same two-hop relay, for networks that do not
  block WireGuard. Networks can see it and can tell which exit server you use. The relay cannot
  check that packets come from you.
- **QUIC tuned for a tunnel.** A 1350-byte packet floor (no packet is split in two), fewer ACKs,
  a shorter datagram queue, larger UDP buffers.
- **Cheaper padding.** Small packets share one padded packet (about 10x less upload than one padded
  packet each), and a packet after a quiet moment does not wait.
- **Better connects.** The relay race avoids UDP port 53 unless it is clearly faster, failed connects
  back off, and a switch between Wi-Fi and mobile data keeps the tunnel.

**Control**

- Choose the entry relay and the exit: country, city, server or "Fastest". Pin favourites.
- One tap changes the exit to another server in the same city, for example when a service blocks
  the address of the exit.
- Hosting providers: ask for different hosting providers for the entry relay and the exit, and
  exclude providers from each of the two. One provider that hosts the two servers can see the two
  ends of your connection. The provider names come with the app (public data, made for each
  release); Ombra does not use a server with no known provider where a rule applies, and it does
  not let a rule take your last possible route away.
- Three protocols: Stealth (WireGuard in QUIC, with packet padding by default), Speed (WireGuard over
  UDP), TCP/TLS.
- DNS content blocking, custom DNS servers, split tunnelling, local network access, MTU options.
- Kill switch status, Quick Settings tile, shortcuts.

**Privacy**

- No analytics, no crash reporting, no Google Play Services, no third-party SDKs. The app code makes
  no network calls; the Rust core makes all of them (see [Network](#network)).
- The WireGuard secret key is encrypted with an Android Keystore key (StrongBox when available) and
  never written to the config file. The config file, with the account number and the login token, is
  encrypted too (it stays plain text only when the Android Keystore cannot store a key).
- A new WireGuard key every 30 days, every day or at each connect. The exit server can link your
  sessions only while it sees the same key.
- No log files and almost nothing in logcat unless you turn on Diagnostics.
- Screenshots blocked on the account screens; a copied account number is cleared after 60 s. The
  screen lock guards the account number: show, copy, add time, log out and delete.
- Referral: when you create an account, a switch (on by default) adds the Obscura referral code of
  the Ombra developer. After your first payment, you and the developer each get one free month.
  Obscura links the two accounts until one month after the free months. Turn the switch off, and
  Ombra sends no referral. Login with an existing account never sends one.
- Ombra talks to the Obscura API outside the tunnel, also in Stealth mode. The network can see the
  name of the API (in the DNS lookup and in TLS), and the API sees your IP address.
- An Android VPN covers only the profile that it runs in. Apps in a Private Space, a work profile or
  another user need their own VPN.
- The Obscura API sees that you use Ombra and which version: the User-Agent is
  `Ombra-Android/<version>`, as the Obscura API documentation asks of other clients.
- Settings › Support has links to donate and to the developer on X and Nostr. They open in your
  browser. The app itself does not connect to these hosts.
- A small donation card shows when you open the app: first 7 days after the install, then at most
  once each 3 months. It sends no notification and makes no request.

The full list of patches to the Rust core is in [rust/UPSTREAM.md](rust/UPSTREAM.md).

## Network

Ombra connects only to these hosts:

- The Obscura API, `v1.api.prod.obscura.net` (built-in first address `66.42.95.12`). When it cannot
  be reached: the backup domain `crimsonlance.net`, then the backup API host that you set in Advanced.
  Ombra calls the API when it starts, after a login, every 12 h, at each connect and for account
  actions.
- The entry relays from the Obscura relay list: the relay race and the tunnel. The exit gets your
  traffic only through the relay.
- Only for a debug bundle, after you agree on its page: DNS lookups of `www.apple.com`,
  `google.com` and the Obscura API host through the DNS server of your network, HTTPS requests to
  `www.apple.com` and `google.com`, and HTTPS requests to the Obscura API (also with `apple.com` and
  `google.com` as the TLS name).

Links, for example the payment page, open in your browser.

## Results

Pixel 9 Pro XL, Android 17, one 5 GHz Wi-Fi network: about 1.2 Gbit/s down and 600 Mbit/s up
without a VPN. Official Obscura app v1.185 against Ombra 0.2.10, exits in the same city. The numbers
are **estimates**: the median of three 10 s runs per cell, all configs in random order.

| | Official app | Ombra, Stealth with padding | Ombra, Speed | Ombra, TCP/TLS |
|---|---|---|---|---|
| Download, 4 streams | ~30 Mbit/s | **~400 Mbit/s** (~13x) | **~405 Mbit/s** (~13x) | **~475 Mbit/s** (~16x) |
| Download, 1 stream | ~50 Mbit/s | **~325 Mbit/s** (~6x) | **~335 Mbit/s** (~7x) | **~390 Mbit/s** (~8x) |
| Upload, 4 streams | ~70 Mbit/s | **~165 Mbit/s** (~2.4x) | **~390 Mbit/s** (~6x) | **~420 Mbit/s** (~6x) |
| Ping during an upload | ~430 to 470 ms | **~27 ms** | **~37 ms** | **~48 ms** |
| Idle ping | ~21 ms | ~25 ms | ~25 ms | ~25 ms |
| CPU time per GB downloaded | ~225 s | **~19 s** | **~20 s** | **~20 s** |

The official app ran with its default settings (padding off); with padding on it gave the same
speeds. On 2 of its 6 connects it chose UDP port 53 and fell to about 5 Mbit/s; the medians include
these runs. The WireGuard app with the Obscura config gave about 290 Mbit/s down (4 streams) and
225 Mbit/s up. Raw numbers and method: [docs/research/device-test.md](docs/research/device-test.md).

Ombra 0.2.12 against 0.2.11 on the same phone and another Wi-Fi network, Stealth with padding (estimates,
the median of three interleaved runs): upload with 4 streams about 170 -> 355 Mbit/s, upload with 1
stream about 100 -> 175 Mbit/s, download with 4 streams about 320 -> 680 Mbit/s, download with 1 stream
about 325 -> 480 Mbit/s. The ping during a transfer with 4 streams went up by about 5 ms (upload) and
9 ms (download).

## Build

Requirements: JDK 21, Android SDK 37, NDK 28.0.13004108, Rust 1.89.0 with the
`aarch64-linux-android` target, cargo-ndk 4.

```sh
JAVA_HOME=/opt/homebrew/opt/openjdk@21 ./gradlew :app:assembleDebug :app:testDebugUnitTest
```

Gradle builds the Rust core with `scripts/build-rust.zsh` (offline, 16 KB pages, stripped). Release
builds are signed with the key that `scripts/make-release-key.sh` makes; without it,
`assembleRelease` makes an unsigned APK. The release APK is about 12.7 MB (estimate); the Rust core is
about 9.2 MB of it (with LTO).

Before each release, run `scripts/update-hosting.zsh`. It writes the table of hosting providers in the
Rust core again, from the public Mullvad server list (`api.mullvad.net`) and the address ranges of the
relay networks (`stat.ripe.net`). It stops when a provider name changes; read the changes, then run
it with `--accept`. The app itself never contacts these hosts.

Before each release tag, run `scripts/audit-rust.zsh`. It checks the Rust crates of the Android build
against the RustSec advisory database (needs `cargo-deny`). `rust/quinn-proto` is a copy of quinn-proto
with three patches (`rust/UPSTREAM.md`); the script checks the version of that copy in a second step.

## Licence

GPL-3.0-only ([LICENSE](LICENSE)). The Rust core comes from
[obscuravpn-client](https://github.com/Sovereign-Engineering/obscuravpn-client) by Sovereign
Engineering (GPL-3.0-only with a linking exception). Fonts: Manrope and JetBrains Mono (OFL-1.1).
The list of the Rust crates and their licence texts are in
[app/src/main/assets/licenses](app/src/main/assets/licenses) and on the Licences screen of the app.
"Obscura" is a trademark of its owner; Ombra uses its own name and icon.
