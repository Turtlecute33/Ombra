# Ombra: design

Ombra is a native Android client for the Obscura VPN service (obscura.net). It uses the upstream
Obscura Rust core (`rustlib`, GPL-3.0) through JNI, with our own patches, and a new Jetpack Compose UI.
There is no WebView.

Goals, in this order:
1. VPN speed, privacy and security.
2. A fast, responsive app with a clean, minimal UI. Colours take inspiration from the official client.
3. All main Obscura features, plus the choice of entry relay and exit.

The official Android app is slow next to plain WireGuard on the same phone and network.

Research notes (read the ones your task needs; they have file:line citations into upstream code):
`docs/research/*.md`. The most important: `critic.md` (fact-checked summary, feature parity matrix,
patch designs, risks), `rust-ffi.md` (JNI + JSON protocol), `perf-plan.md` (speed plan, when present),
`perf-udp-mode.md`, `perf-datapath.md`, `perf-bench.md`, `android-platform.md`, `ui-features.md`,
`build.md`.

Upstream source (read-only reference): `/tmp/obscura-research/obscuravpn-client` at commit
`85ef7e2692dc811a023360f08865bfb90815649c`. The API crate at the pinned rev:
`/tmp/obscura-research/obscuravpn-api`.

---

## 1. Identity and versions

| Item | Value |
|---|---|
| App name | Ombra |
| applicationId / namespace | `app.ombra` (debug: suffix `.debug`) |
| Licence | GPL-3.0-only (the Rust core is GPL-3.0; the APK is a combined work) |
| compileSdk / targetSdk / minSdk | 37 / 37 / 36 |
| JDK | 21 (`/opt/homebrew/opt/openjdk@21`) |
| Gradle / AGP / Kotlin | 9.8.2 (9.8.1 is ok) / 9.4.1 / 2.4.21 (AGP 9 built-in Kotlin; apply only the compose and serialization plugins) |
| Compose BOM / material3 | 2026.09.00 / 1.5.0-beta01 (Expressive) |
| navigation3 / lifecycle / activity / core-ktx | 1.2.0 / 2.11.0 / 1.13.0 / 1.19.1 |
| kotlinx-serialization-json / coroutines | 1.12.0 / 1.11.0 |
| profileinstaller | 1.4.1 |
| Rust toolchain | 1.89.0 (pinned by `rust/obscura-core/rust-toolchain.toml`) |
| NDK for Rust | 28.0.13004108, `cargo ndk -P 35` |
| ABI | arm64-v8a only (release and emulator). x86_64 is not built. |

Conventions are the same as the sibling project `~/Documents/Github/Varco` (read its
`app/build.gradle.kts`, `gradle.properties`, `settings.gradle.kts`, `scripts/make-release-key.sh`):
release signing from `keystore.properties` + macOS Keychain, unsigned release without a key,
`dependenciesInfo` off, `vcsInfo` off, R8 + resource shrinking on release, `.debug` suffix.

No third-party SDKs. Only AndroidX, Kotlin and kotlinx libraries. No analytics, no crash reporting,
no Google Play Services, no Firebase, no billing. The app makes no network call from Kotlin. Only
the Rust core uses the network.

## 2. Repository layout

```
Ombra/
  app/                         Android app module (Compose UI + VPN process)
    src/main/java/app/ombra/
      core/ffi/                JNI bridge. Class names here are a contract with Rust (section 4).
      core/model/              @Serializable models of the Rust JSON (commands, Status, exits, relays ...)
      core/                    AccountNumber (format, Verhoeff, generate), shared helpers
      ipc/                     AppState and other models that go over AIDL
      vpn/                     Runs ONLY in the :vpn process: CoreHost, CoreService, OmbraVpnService,
                               NetworkMonitor, TunConfigurator, VpnNotifications, QuickTileService,
                               WgKeyVault, SettingsStore
      data/                    Runs in the main process: CoreClient (binds CoreService), UiPrefs
      ui/                      Compose: theme/, components/, screens (connect, locations, settings,
                               account, onboarding, about), navigation, MainActivity
    src/main/aidl/app/ombra/ipc/   IOmbraCore.aidl, IStateListener.aidl, IResultCallback.aidl
  rust/obscura-core/           Upstream rustlib, vendored, plus our patches (one git commit per patch)
  rust/quinn-proto/            quinn-proto 0.11.19 from crates.io with the patches Q1 to Q7 (rust/UPSTREAM.md)
  rust/lab-relay/              The far end of the LAN lab: the relay and the exit of the test relay as one program,
                               with its Dockerfile and compose.yaml (docs/research/measure.md)
  rust/UPSTREAM.md             Upstream commit, how to update, list of our patches
  scripts/build-rust.zsh       Builds libobscuravpn_client.so into app/src/main/jniLibs/arm64-v8a
  scripts/make-release-key.sh  Same pattern as Varco
  scripts/rust-notices.zsh     Writes the licence texts of the Rust crates into app/src/main/assets/licenses
  scripts/audit-rust.zsh       Checks the Rust crates against RustSec (cargo-deny), before each release tag
                               (the version of the copy in rust/quinn-proto in a second step)
  scripts/lab.zsh              Runs the labs of the core on this Mac or on a phone, and compares two builds
  scripts/bench.zsh            Measures the installed app on a real link against a far end on a server
  scripts/udpcost.c, udpcost-linux.c, threads.c   Small C tools for the cost of a UDP send (macOS, Android) and the
                               counters of the threads of a process (macOS)
  scripts/probe/               The load program and the far end of scripts/bench.zsh (Go, standard library only)
  docs/DESIGN.md, docs/research/
  LICENSE (GPL-3.0 text), README.md
```

`app/src/main/jniLibs/` is build output: it is in `.gitignore`. A Gradle task (or a documented manual
step) runs `scripts/build-rust.zsh` before `preBuild` when the `.so` is missing or older than the Rust
sources. Keep `CARGO_TARGET_DIR` outside `rust/obscura-core` (use `build/rust-target`).

## 3. Process model

Two processes in one APK:

- **Main process** (`app.ombra`): Compose UI only. It never loads the native library.
- **`:vpn` process**: loads `libobscuravpn_client.so` and owns all state. Components in this process:
  - `CoreHost` (singleton object): makes the Kotlin part on the calling thread and initializes Rust
    once per process off the main thread (Keystore and `loadLibrary`, so that `startForeground` comes
    in time at a cold boot). An IPC call waits for the first init attempt, a start of
    `OmbraVpnService` waits for Rust and keeps the order of the starts, and a connect after a cold
    start waits for the first settings push. It runs the ONE
    status long-poll loop, the ONE exit-list loop and the ONE relay-list loop, refreshes account info
    (at start, after login, every 12 h while the process lives, and when a connect error is
    `accountExpired`), owns `SettingsStore` and re-applies settings to Rust after every login and at
    init. Exposes `StateFlow`s.
  - `CoreService` (plain bound `Service`, not exported): returns the `IOmbraCore` AIDL binder.
  - `OmbraVpnService` (`VpnService`, foreground, type `systemExempted`): started only to connect, by
    the UI (`startForegroundService` with action CONNECT), by the Quick Settings tile, by a shortcut,
    or by the system for always-on (`VpnService.SERVICE_INTERFACE`). It holds the static instance used
    by the Rust callback `ffiSetNetworkConfig`, runs `NetworkMonitor`, owns the notification, and stops
    itself when the tunnel is disconnected and not wanted.
  - `QuickTileService` (`TileService`).
- A process-name guard in `core/ffi` throws if the native library is loaded outside `:vpn`.
  Two cores in two processes would corrupt `config.json` (no file lock).

`OmbraVpnService` rules (from research, see `critic.md` sections 4.2 and 7):
- Return `START_STICKY`. Persist a "VPN wanted" flag in `noBackupFilesDir`. On a null-intent restart
  with the flag set, send `{"setTunnelArgs":{"args":null,"active":true}}`.
- System always-on start (`SERVICE_INTERFACE` action): same command.
- `onRevoke()`: disconnect, clear the wanted flag, stop.
- A connect of the user (`ACTION_CONNECT`: tile, shortcut, app) while Rust reports no account starts no
  tunnel: it could only block all traffic, and onboarding has no control that stops it. The service posts
  the alert "You are logged out. Tap to log in" and stops; the tile opens the app when it knows this. A
  tunnel that is wanted already (always-on before a login, P12) stays up and waits for the login.
- After a refused connect the wanted flag goes off. After a timeout of the connect command it stays on,
  because Rust can still connect later and then needs the running service for the TUN.
- Call `startForeground` at once in `onStartCommand`, before Rust starts.
- Never call `VpnService.prepare()` in the service. The UI asks for consent.
- Unregister every callback in `onDestroy`.

## 4. JNI contract (our fork renames the Java side)

Our Rust fork binds to our own package. Patch `rust/obscura-core/src/android/class_cache.rs` and the
export names in `src/android/ffi.rs`. The exact Java side:

```java
// app/src/main/java/app/ombra/core/ffi/Native.java
package app.ombra.core.ffi;
public final class Native {
    @androidx.annotation.Keep public static final class FfiHandle { private FfiHandle() {} }
    static native FfiHandle initialize(String configDir, String userAgent, byte[] wgSecretKey, byte[] configKey, boolean persistLogs);
    static native void jsonFfi(FfiHandle handle, String json, java.util.concurrent.CompletableFuture<String> future);
    // index >= 1; networkHandle = Network.getNetworkHandle() (0 = do not bind); mtuHint = CLAT-aware MTU (0 = unknown)
    static native void setNetworkInterface(FfiHandle handle, String name, int index, long networkHandle, int mtuHint);
    static native void unsetNetworkInterface(FfiHandle handle);
    static native void wake(FfiHandle handle);
    static native void forwardLog(int level, String tag, String message, String messageId, String throwableString);
    static native void flushAndStopPersistedLog();
}
// app/src/main/java/app/ombra/core/ffi/ErrorCodeException.kt
// @Keep class ErrorCodeException(val errorCode: String) : Exception(errorCode)   ctor (Ljava/lang/String;)V
// app/src/main/java/app/ombra/core/ffi/Callbacks.kt   (object with @JvmStatic @Keep members)
//   fun ffiSetNetworkConfig(json: String): Int          "(Ljava/lang/String;)I"  detached fd or -1, never throws
//   fun ffiGetProcessExitReasons(): String?             "()Ljava/lang/String;"
//   fun ffiStoreWgSecretKey(secret: ByteArray): Boolean "([B)Z"  encrypt + store, never throws
```

JNI symbols become `Java_app_ombra_core_ffi_Native_<method>`. Class cache names:
`app/ombra/core/ffi/Native$FfiHandle`, `app/ombra/core/ffi/ErrorCodeException`,
`app/ombra/core/ffi/Callbacks`. R8 keep rules for all of these are mandatory (AGP 9 full mode).

Kotlin wrapper: `suspend fun call(json: String): String` that awaits the `CompletableFuture` with
`kotlinx.coroutines.future.await()` and resumes on `Dispatchers.Default`. Never block in a
`CompletableFuture` callback (it runs on a tokio worker). Catch the synchronous `RuntimeException`
for bad JSON. Use a timeout for commands that are not long-polls.

`initialize` arguments:
- `configDir` = `context.noBackupFilesDir/core` (create it first). Never in backups.
- `userAgent` = `Ombra-Android/<versionName>`; no user or device data (see
  `obscuravpn-api/doc/user-agent.md`).
- `wgSecretKey` = the WireGuard secret key decrypted by `WgKeyVault` (Android Keystore AES-256-GCM key,
  StrongBox when available, no user-auth requirement), or `null` when none is stored yet.
- `persistLogs` = false by default (Diagnostics setting). When false, Rust writes no log files.
- Before `initialize`, set `RUST_LOG` with `android.system.Os.setenv` to
  `obscuravpn_client=warn,obscuravpn_api=warn,quinn=warn,quinn_proto=warn,neptun=warn` unless
  diagnostics are on.

## 5. Rust fork: patches (in `rust/obscura-core`, one commit each)

JSON stays upstream-compatible: every new field has a serde default.

P0. Vendor upstream `rustlib/` at `85ef7e2` unchanged (first commit), plus upstream `LICENSE` and
    `rustlib/../LICENSE` path expected by about.toml. Then the JNI rename (section 4), the new
    `initialize` arguments (`wgSecretKey`, `persistLogs`), `wake`, and `WgKeyStore::Keychain` for
    Android with the `ffiStoreWgSecretKey` callback.

P1. Tunnel arguments:
```
TunnelArgs {
  exit: ExitSelector,                      // upstream
  #[serde(default)] relay: RelaySelector,  // {"any":{}} | {"relay":{"id":..}} | {"country":{"country_code":..}} | {"city":{"country_code":..,"city_code":..}}
  #[serde(default)] mode: TunnelMode,      // "quic" (default) | "tcpTls" | "wireguardUdp"
  #[serde(default)] udp_mtu: Option<u16>,  // JSON "udpMtu"; only for wireguardUdp; default 1280; clamp 1280..=1420
  #[serde(default)] hosting: HostingRules, // P53: {"different":bool,"excludedEntry":[..],"excludedExit":[..]}; default: no rule
}
```
    - `relay` filters the relay candidates before the race (empty -> `noRelay`).
    - `mode: tcpTls` has the same effect as the `tcpTlsTunnel` feature flag (the flag still works).
    - `TunnelArgs` is part of the target state, so a change while connected reconnects at once.
    - Also make the feature flags `quicFramePadding`, `forceSmallMtu` and the SNI relay part of the
      target state (critic.md 5.6), so changes apply at once.
P2. New commands:
    - `{"getRelayList":{"knownVersion":null|"<b64>"}}` long-poll -> `{"version","last_updated","value":[OneRelay...]}`
    - `{"refreshRelayList":{"freshness":<ms>}}` -> `null`
    - `{"refreshOsNetworkConfig":{}}` -> `null`: Rust calls `ffiSetNetworkConfig` again with the current
      config while connected or connecting (no reconnect). Kotlin uses it after split-tunnel or
      custom-DNS changes: DNS and split mode at once, app list 1.5 s after the last change, because a
      new app list replaces the VPN network (OMBRA-PERF-003). Since P0.1 the Android `set_os_network_config` keeps the TUN when the config
      is unchanged, so this command must clear the stored config first (`AndroidOsImpl.tun`).
    - `Status.vpnStatus.connected.transport` gains `"wireguardUdp"`.
P3. Privacy: no background system DNS lookup on an API DNS cache hit (`dns.rs`); clear
    `old_account_ids` on logout; never log account ids or tokens.
P4. Speed (QUIC path, shared data path, handover): see section 9 and `docs/research/perf-plan.md`.
P5. WireGuard-over-UDP mode (`mode: wireguardUdp`) with `CreateTunnel::UdpPort`, see
    `docs/research/perf-udp-mode.md` section 6.2. Same two-hop model (relay + Mullvad exit).
    Delete the API tunnel on disconnect (after the data path stops). Persist owned tunnel ids and
    delete leftovers at the next start. Never fall back from QUIC to UDP. Optional fallback from UDP
    to QUIC after a failed handshake is NOT automatic; show an error instead.
P53. Hosting rules (the later patches P6 to P52 are only in `rust/UPSTREAM.md`; this one changes the
    JSON contract and the UI). Each entry relay and each exit is at a hosting company. One company
    that hosts the two hops can see the two ends of a connection, so the user can demand different
    companies for the two hops and can exclude companies from each hop.
    - Data: `hosting_table.rs`, written by `scripts/update-hosting.zsh` before each release from the
      public Mullvad server list (exit: the block of the host name, `us-nyc-wg-3`) and from the IPv4
      prefixes that the relay networks announce (RIPEstat). No request at run time. The Obscura API
      gives no hosting field.
    - Predicate, the same in Rust and Kotlin: `hop_ok(company, excluded)` = `excluded` is empty, or the
      company is known and not in it. `allows(entry, exit)` = `hop_ok` for each hop, and with
      `different` the two companies are known and not equal. So a server with no known company is
      refused only on a hop that a rule touches (fail closed), and no rule changes nothing.
    - Rust enforces: relays without an allowed exit get no handshake, only allowed exits reach the
      exit selection, and a last check after `CreateTunnel` uses the address that carries the tunnel.
      No pair gives the connect error `noAllowedServer`. A live tunnel that obeys new rules stays up.
    - Rust adds `"hosting": "<company>"` to each exit and relay that it gives to Kotlin, when the
      company is known. Kotlin has no table.

Each patch needs Rust unit tests for new serde shapes and selection logic; `cargo test` on the host
must pass, and `cargo clippy` must have no new warnings.

## 6. IPC (AIDL, main <-> :vpn)

```aidl
// app/src/main/aidl/app/ombra/ipc/IOmbraCore.aidl
interface IOmbraCore {
    oneway void call(String requestJson, IResultCallback cb);   // app-level request, see below
    oneway void addListener(IStateListener l);                  // pushes current values at once
    oneway void removeListener(IStateListener l);
}
interface IStateListener {                                      // kind: STATUS, EXITS, RELAYS, SETTINGS, SYSTEM
    oneway void onState(int kind, String json);
    oneway void onStateGz(int kind, in byte[] gzJson);          // the same JSON, gzip-compressed
}
interface IResultCallback { oneway void onResult(String okJson, String errorCode); }
```

- `call` takes app-level requests (a `@Serializable sealed interface Request` in `ipc/`), not raw
  Rust JSON: `Login(accountNumber)`, `CreateAccount(referral)`, `Logout`, `DeleteAccount`, `RefreshAccount`,
  `ServiceStatus`, `EndNewAccountFlow`, `RevealAccountNumber`, `UpdateSettings(patch)`, `TrafficStats`, `RotateWgKey`,
  `RefreshLists`, `CreateDebugBundle(feedback)`. Connect and disconnect go through
  `OmbraVpnService` intents (so the foreground service exists). In debug builds only, `RawCommand(json)`.
- `STATUS` pushes a sanitized Status: `accountId` replaced by `null` and a boolean `loggedIn`;
  `account.account_info.id` removed. The full account number is returned only by
  `RevealAccountNumber`.
- Exit and relay lists are pushed only when their version changes. Traffic stats are pulled by the UI
  at 1 Hz only while the connect screen is visible.
- Size of a push (`ipc/StatePush.kt`). All oneway calls into the UI process share its async binder
  buffer (about 512 KiB), and a String takes 2 bytes per char in a Parcel. The exit list budget is
  2000 exits (Mullvad exits): about 560 K chars of JSON, 1.1 MB as a String. Binder refuses that
  with `TransactionTooLargeException` (measured on the emulator). So:
  - JSON of up to 16 Ki chars (32 KiB in the Parcel) goes as a String through `onState`.
  - Longer JSON goes gzip-compressed through `onStateGz`. 2000 exits compress to about 41 KiB, 300
    relays (without certificates) to about 7 KiB.
  - Compressed JSON above 128 KiB (about 6000 exits) is not sent: `:vpn` logs the kind and the JSON
    size and drops the push, and the UI keeps its previous value. If the lists grow near that size,
    send them in parts or through `SharedMemory`.
  - `:vpn` encodes each push once, on the `ombra-ipc` thread. The UI decompresses and decodes on the
    binder thread that delivers the push, never on the main thread. Binder delivers the oneway calls
    to one object one at a time and in order, so a compressed push cannot overtake a plain one.
  - Each bind sends a full snapshot (settings and system facts first, then the status, the large lists
    last), and the UI binds again at each return to the app. `:vpn` keeps
    the last compressed push of each kind with its JSON String and uses it again for the same String
    (`CoreService.encode`). The UI skips a compressed push whose bytes are equal to the last one of
    that kind (`StateListener`), so an unchanged list is not decompressed and decoded again. If code
    ever resets the decoded lists in `CoreClient`, it must also reset the bytes that the listener keeps.
  - A failed push does not unregister the listener: binder also reports a full async buffer of a
    live process as `DeadObjectException`, and `RemoteCallbackList` drops a dead listener by itself.
  - Debug builds only: `StatePushProbe` (process `:probe`) sends 2000 exits and 300 relays to
    `StatePushProbeTest` across processes. Release builds do not contain it.
- `SYSTEM` pushes `ipc/SystemState.kt` (always-on, lockdown, Private DNS server in strict mode,
  background restriction). Only the :vpn process can read these.
- New connect error code `udpHandshakeFailed` (P5): Speed mode got no WireGuard handshake in about
  5 s. The UI offers "Switch to Stealth".
- New connect error code `noAllowedServer` (P53): the hosting rules leave no entry relay and exit
  pair, or the API answered with a server that breaks them. The UI shows it at once and offers "Use
  an allowed location" when another location fits the rules, else the page "Hosting providers". The
  notification shows it as a problem, because Rust's retries cannot fix it.
- Every binder entry point checks `Binder.getCallingUid() == Process.myUid()`.

## 7. Settings (owned by `:vpn`)

`SettingsStore`: a JSON file in `noBackupFilesDir` (atomic write), `StateFlow<Settings>`.
App-level settings are the source of truth. Rust config is reset by login and logout, so
`CoreHost.applySettings()` pushes everything after each successful login and at init.

```
Settings(
  exit: ExitSelector = any, relay: RelaySelector = any,
  mode: TunnelMode = quic, udpMtu: Int = 1280,
  hosting: HostingRules = no rule,       // {different, excludedEntry, excludedExit} -> TunnelArgs.hosting (P53)
  padding: Boolean = true, forceSmallMtu: Boolean = false,  // Stealth with padding is the main mode
  dnsBlock: DnsContentBlock = all false,
  customDns: List<String> = [],          // when not empty, Kotlin replaces the tunnel DNS in ffiSetNetworkConfig
  useSystemDns: Boolean = false,         // expert option with a leak warning
  lanAccess: Boolean = false,            // upstream default is true; we default to false
  splitMode: SplitMode = off,            // off | exclude | include
  splitApps: Set<String> = [],
  pinnedExits: List<PinnedLocation> = [], pinnedRelays: List<String> = [],
  autoConnectOnLaunch: Boolean = false,
  sniRelay: String? = null, apiHostAlternate: String? = null,
  keyRotation: KeyRotation = days30,     // days30 | day1 | eachConnect -> setWgKeyMaxAge (P14)
  diagnostics: Boolean = false,          // persisted Rust logs + verbose RUST_LOG
  hideNotificationDetails: Boolean = true
)
```

`TunConfigurator` (inside `ffiSetNetworkConfig`) builds the `VpnService.Builder` from Rust's
`OsNetworkConfig` (`{"dns":[..],"ipv4":"..","ipv6":"addr/prefix","routes":[..],"mtu":..,"useSystemDns":..}`):
addresses, routes, MTU, DNS (custom DNS overrides; skip when `useSystemDns`), `allowFamily` for both
families, `setMetered(false)`, `setUnderlyingNetworks(current)`, `setBlocking(false)` unless Rust needs
blocking (check upstream), split tunnel (`addDisallowedApplication(ownPackage)` always in off/exclude
mode; allow-list mode never contains our package), `setConfigureIntent` to open the app.
It must handle the dummy config that Rust uses while connecting. It catches `Throwable` and returns -1.

## 8. UI

Compose, Material 3 Expressive, Navigation3, edge-to-edge, predictive back. Dark theme first, light
theme too, follow system by default. Optional dynamic colour (off by default). Brand palette from
`docs/research/ui-features.md` 8.2 and `product.md` 3.1: brand orange `#FF6025` (gradient
`#FF7A49 -> #FF6025` on the main action only), dark surfaces `#222528` / `#303030` / `#353535`, light
surface `#F6F8F7`, success green `#2FA73B`, error red `#F4352F`, peach containers `#FFC7B2` /
`#FFEDE6`. Use the brand colours as inspiration; do not copy Obscura mascots, wordmark or icons.
Ombra has its own simple icon (an abstract shadow/half-moon shape on brand orange; adaptive icon
with monochrome layer).

Fonts: bundled, OFL (no downloads at runtime): a clean sans for UI (Manrope variable or the system
font) and a mono for account numbers, keys and IPs (JetBrains Mono). Tabular numbers for stats.

Screens (bottom navigation with 3 destinations: Connect, Locations, Settings):
1. **Onboarding / login**: enter account number (20 digits, grouped by 4, local Verhoeff check
   before any network call), or create a new account (show free-trial availability from
   `apiServiceStatus`; then show the new number with a clear "write it down" step). `FLAG_SECURE`.
2. **Connect**: one large connect control with shape morph and state colour (idle / connecting /
   connected / error). State text ("Not protected", "Connecting", "Protected"). Route card that shows
   the path: This device -> Entry relay (city, flag) -> Exit (city, flag, provider) -> Internet. Tap
   entry or exit to choose. A rotate button on the exit row makes the next server of the same city
   (by id) the exit choice; it shows when the exit is one known server (in use or chosen) and its
   city has another one. It does not change the city. The choice is stored, so the exit stays after
   a reconnect. The first tap shows a dialog that explains the button (once, `UiPrefs`). With hosting
   rules, it uses only servers that the rules allow together with the entry relay in use.
   Hosting rules (P53): only while a rule is on, the card has one more row under "Internet" with the
   rules in one line ("Different hosting providers", "2 hosting providers excluded"); a tap opens the
   page. The text comes from the tunnel arguments that the core reports while it connects or is
   connected, else from the settings. While connected with a rule on, the two hops show their hosting
   company after the country (nothing when it is not known), not the exit operator. Without a rule
   the screen is the same as before P53.
   Live row: download and upload rate, latency, protocol, session time.
   Transient errors (`other` during retries, `noInternet` during a reconnect) show only if they last
   more than about 5 s. Clear actionable text for every `connectError`.
   Layout: the content is at least as high as the screen. The brand row is at the top, the status and
   the control are in the centre of the free space, and the notices, the route card and the live row
   are at the bottom, 12 dp apart. A higher content scrolls.
   "Protected" and "Not protected" have no second line; the other states and lockdown keep theirs.
   With no status from the core for 8 s, the screen says what to do, as at the start of the app.
3. **Locations**: tabs or a switch for Exit / Entry. Search, pinned on top, "Fastest" (any), countries
   that expand to cities, and cities that expand to single servers (show `datacenter_id`, provider).
   Pin by long press or a trailing icon. Flags from regional-indicator emoji.
   A server row shows its hosting company when it is known. With hosting rules (P53), a country,
   city or server that no route can use is dimmed, says "Excluded by your hosting rules" and does not
   react to a tap; "Fastest" always reacts. A choice that fits the rules only with a different choice
   on the other side asks first ("Change the entry relay too?") and then stores the two sides together.
4. **Settings** (grouped, short descriptions under each item):
   - Account card (status, days left, add time -> link in the default browser only, never a chooser, account number reveal/copy with
     `ClipDescription.EXTRA_IS_SENSITIVE`, log out, delete account with strong confirmation).
     While the tunnel cannot connect (connecting with a connect error) it blocks all traffic, also of the
     browser. So "Add time" (here and in onboarding) then asks first; after a yes it disconnects, waits up
     to 5 s for that and opens the page, or says that the page did not open when the user left meanwhile.
     A connect without an error is short, so the page opens at once. With "Block connections without VPN"
     on, the dialog says that this setting must be off too.
     After the payment page the app asks for the account info up to 5 times, 3 s apart, until the
     account is active; it stops when the user leaves and starts again on the next return.
   - Connection: protocol (Stealth QUIC / Speed WireGuard UDP / TCP-TLS for restrictive networks),
     packet padding (state the real cost), small-MTU compatibility, UDP MTU, auto-connect on launch.
   - Hosting providers (P53): one switch "Different providers for entry and exit", then for the entry
     relay and for the exit one switch for each hosting company of the loaded lists, with its number
     of servers (on = the hop can use it). One function (`ui/settings/Hosting.kt` `withRoute`) keeps
     the rules and the location choice free of clashes: a stricter rule is stored only when an entry
     relay and exit pair stays possible. When it stays possible only with another location, a dialog
     asks first and the rule and the location change together (a chosen server changes to its city,
     else to Fastest). A switch that would take the last pair away is disabled ("Needed: no route is
     left without it"), so the user cannot exclude all providers. A looser rule always applies. A note
     gives the number of servers with no known company. If new server lists leave no pair, the page
     shows a notice with "Allow all providers".
   - Kill switch: show `isAlwaysOn` / `isLockdownEnabled` state; button to system VPN settings.
   - DNS: content blocking (6 categories, only on Mullvad exits), custom DNS servers, use system DNS
     (expert, with warning), Private DNS warning when strict mode is active.
   - Split tunnelling: off / exclude apps / only selected apps; app list with search (needs
     `QUERY_ALL_PACKAGES` or a `<queries>` intent filter for launcher apps; prefer `<queries>`).
   - Local network access.
   - Advanced: WireGuard key (rotate, show public key), SNI relay host, API alternate host,
     diagnostics (logs, debug bundle with consent screen), connection details (relay IP, exit key
     check link to the provider URL).
   - About: version, upstream credit, licences (GPL-3.0 + third-party), source link.
   - Support: links to donate (BTCPay) and to the developer on X and Nostr; they open in the browser.
   - Donation card (`DonatePrompt`): a dialog when the user opens the app from the launcher, on the main
     shell, not in demo mode. First 7 days after the install, then at most once each 90 days (365 days
     after Donate). The next time is set when the card shows. No notification, no request.
5. Quick Settings tile, static app shortcuts (Connect / Disconnect), notification with a Disconnect
   action. Notification text shows the exit city only when `hideNotificationDetails` is false.

Motion: short, physics-based (Expressive motion scheme). No heavy animations at idle. Respect
"remove animations". Haptic feedback on connect and disconnect.

Performance: baseline profile is optional (later); keep the composition stable (immutable models,
`@Immutable`/`@Stable`), lazy lists with keys, no work on the main thread, cold start target < 300 ms
to first frame on a mid-range phone.

## 9. Speed plan (authoritative source: `docs/research/perf-plan.md`; item ids below refer to it)

Rust P4 (Stealth/QUIC path and shared data path), in this order:
- A2: 1 Hz quinn path stats (rtt, cwnd, current_mtu, lost, black holes, probes, ack counts,
  datagram send buffer space) at DEBUG level, logcat only, only with Diagnostics on. The debug
  bundle reads logcat with `ObscuraNative:I`, so it does not get them. When Diagnostics goes off,
  logcat gets only warnings and errors from that moment (P70), not only after the next process start.
- B1: MTU floor 1350 (`initial_mtu` + `min_mtu`) when the interface MTU (CLAT-aware) is >= 1378 and
  `forceSmallMtu` is off, with guard 1 (second relay race without the floor after 2 s) and guard 2
  (large liveness probe every 10th busy probe; 3 large lost while small ones return -> reconnect
  without the floor). Without the floor: `initial_mtu(1350)` if allowed, black-hole cooldown 2 s,
  MTU discovery interval 60 s.
- B2: ACK frequency request to the relay (threshold 3, max ack delay 5 ms). On by default; if a connection
  with it closes with a QUIC protocol/transport error, turn it off for the rest of the process life.
  The client's own ACKs for the relay's packets are P52: threshold 10 (`rust/UPSTREAM.md`).
- B3: `datagram_send_buffer_size(256 KiB)`. B4: keep BBR (do NOT switch to Cubic, and do not remove
  the congestion control: on mobile data the ping during an upload was 1.2 to 2.2 s without it,
  `docs/research/device-test.md` 2026-11-10). It is a copy of quinn's BBR without the ProbeRTT state
  (`rust/UPSTREAM.md` P27); `quinn-proto` is a direct dependency only for one type of the
  `Controller` trait. B5: padding stays
  opt-in. B6: UDP sockets only: SO_RCVBUF 8 MiB (P28), SO_SNDBUF 2 MiB, log the effective values.
  On Android the send buffer of the QUIC socket follows the rate (P68): 1/8 s of what the tunnel sent
  in the last second, from 128 KiB to the 2 MiB, so that an upload on a slow first hop does not put
  seconds of data into the queue of the phone. The packets to the relay have no ECN mark (P66).
- C1: batch TUN reads (until EAGAIN or 100 packets). C2: do not hold `wg_state` across quinn calls.
  C3: no per-packet heap copy (buffer pool). C4: a decrypted packet from the exit counts as proof
  of life for the liveness checker. C5: the 1 Hz tick log goes to DEBUG and is never persisted.
- The radio of the phone (P75, `docs/research/lab-2027-01-android.md`): on Android the WireGuard keepalive that
  answers the last data packet of the exit goes in the same use of the radio (with the answer of a probe of a quiet
  tunnel, or 1 s after the last packet of an exchange), not 10 s later as WireGuard sends it. The liveness probes are
  those of upstream.
- D1: on a network change, rebind the QUIC endpoint to a new UDP socket bound to the new Android
  Network (`android_setsocknetwork`), keep the TUN fd and the tunnel, send a liveness probe at once.
  When the network is lost with no new one, a live tunnel first waits 5 s for the next network (P50),
  and the move sends its first packet at once (quinn-proto patch Q3). Then, as before:
  (after-sleep strictness); fall back to a full reconnect if liveness is dead within about 3 s or
  the MTU floor decision changed. The check after a wake or a move (P67): a probe each 250 ms, with
  a copy of the WireGuard initiation while there is no session, and the tunnel is dead after 3 s
  without an answer, or at once after 20 minutes without a packet (the relay closed the connection).
  A relay answer with the MTU floor wins the race against one without it (P71), so that the tunnel
  can move later. D2: same for Speed mode (new bound socket + WG keepalive; new
  tunnel if no reply in 3 s).
- E1: with padding on, coalesce WG messages < 600 B for at most 2 ms or until about 1250 B. E2:
  TCP/TLS mode: one buffer per message batch, one flush.
- JNI change for D1/E3: `setNetworkInterface(FfiHandle h, String name, int index, long networkHandle,
  int mtuHint)`. `networkHandle` = `Network.getNetworkHandle()`; `mtuHint` = CLAT-aware MTU computed
  in Kotlin (`min(base MTU, MTU of "v4-" + iface)` when the CLAT interface exists; 0 = unknown, Rust
  reads the MTU itself).

Rust P5 (Speed mode, perf-plan section 3.2): `CreateTunnel::UdpPort` with the relay won by the race
and the chosen exit; neptun over a connected, network-bound UDP socket with B6 buffers; `try_send`,
drop on WouldBlock; no fragmentation; TUN MTU = `udpMtu` (default 1280, max 1420); no keepalive by
default; owned tunnel ids persisted and deleted on disconnect and at start; `label` null. Speed may
NOT silently fall back to Stealth; it reports an error after about 5 s without a handshake and the UI
offers "Switch to Stealth".

Android side:
- `setMetered(false)`, `setUnderlyingNetworks` on each change, keep the fd non-blocking, never call
  `establish()` again when the config did not change.
- `NetworkMonitor`: `registerBestMatchingNetworkCallback(INTERNET + NOT_VPN)` with `onAvailable`,
  `onLost`, `onLinkPropertiesChanged`; pass name, index, network handle and CLAT-aware MTU to Rust.
- No `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`. If `ActivityManager.isBackgroundRestricted()` is true,
  show a one-time hint to set battery use to "Unrestricted".
- No logging on hot paths; RUST_LOG at warn unless Diagnostics is on.
- A user-facing "Speed test tips" text in About or Diagnostics with the A/B protocol summary from
  perf-plan section 5 (short).

## 10. Security and privacy checklist

- `android:allowBackup="false"`, `dataExtractionRules` that exclude everything, `fullBackupContent`
  false. Secrets only in `noBackupFilesDir`.
- WireGuard secret key encrypted with an Android Keystore key (P0). Rust `config.json` (account number,
  token) is encrypted with a key that Android Keystore keeps (`ConfigKeyVault`, P13), in
  `noBackupFilesDir` (credential-encrypted storage). When the Keystore cannot store a new key,
  `config.json` stays plain text, so that the VPN keeps working; Kotlin and Rust log it
  (OMBRA-SEC-006).
- `FLAG_SECURE` on onboarding and account screens, and an option for all screens.
  `setHideOverlayWindows(true)` (permission `HIDE_OVERLAY_WINDOWS`) on the activity.
- No exported components except: the launcher activity, `OmbraVpnService` (protected by
  `BIND_VPN_SERVICE`), `QuickTileService` (protected by `BIND_QUICK_SETTINGS_TILE`). The manifest
  removes the exported `ProfileInstallReceiver` of `profileinstaller` (for adb, guarded by `DUMP`);
  the profile still installs through the startup initializer.
- Network security config: cleartext off, system CAs only (Kotlin makes no network calls anyway).
- API requests go outside the tunnel: Rust never calls `protect()`, so our package stays outside the
  TUN (section 7). Each request uses the physical network, with the API name in the TLS SNI and in
  a DNS lookup when the cached address is old (P3), also in Stealth mode. The README and the Stealth
  text tell the user (OMBRA-PRIV-003).
- R8: strip `android.util.Log` calls below WARN in release (`-assumenosideeffects`); never log
  Status, AccountInfo, account numbers, tokens, keys or the `login` command.
- Rust crates: `scripts/audit-rust.zsh` checks them against RustSec before each release tag. For the
  patched copy in `rust/quinn-proto` it checks the same version from crates.io in a second step. The API
  TLS of the core trusts only the roots in `webpki-roots`, so an old root list stays in the app until
  a crate update (OMBRA-SEC-001, OMBRA-SEC-005).
- Clipboard: sensitive flag; clear after 60 s when possible.
- Hosting rules (P53): the table of hosting companies is part of the Rust core. The app makes no
  request for it, and no new host is in the list of the README. Only `scripts/update-hosting.zsh` on the
  build computer contacts `api.mullvad.net` and `stat.ripe.net`, with no parameter that identifies the
  sender. The rules fail closed: an unknown company does not pass a rule, and Rust enforces the rules
  also for a start from the tile, always-on or a restart. The texts say "different providers" and
  "excluded" and state that the names can be out of date: an address prefix names the network, which
  is not always the owner of the machine, and the table is as old as the release.
- Referral (owner decision 2026-10-28): the Create screen has a switch, on by default, "Use the
  referral of the Ombra developer". With it on, `:vpn` sends `apiUseReferralCode` (P16) with
  `CoreController.REFERRAL_CODE` after the new account logs in, in the background. A failure only goes
  to the log, and the account creation does not wait for it. Obscura gives the new account and the
  developer one free month each at the first payment, and deletes the link one month after that. The
  UI sends only the switch value over IPC, never a code. The README tells the user.
- Account screen: the platform `BiometricPrompt` (`BIOMETRIC_STRONG or DEVICE_CREDENTIAL`) before
  the first Show, Copy, Add time, Log out or final Delete of a visit. One prompt per visit; the visit ends when
  the screen stops. No prompt when the phone has no screen lock (`KeyguardManager.isDeviceSecure`).
  Onboarding shows the number of a new account with no prompt, so that the user can save it at once.
  The login field and the shown number have `isSensitiveData`: only an accessibility tool (TalkBack)
  reads them. A logout also clears the undo history of the login field.
- The debug bundle makes network probes and includes logcat: consent screen; delete old zips. The
  consent text names the probe targets, and the README lists each host that Ombra contacts
  (OMBRA-PRIV-007). On Android the probes are those of Rust `get_debug_info`: DNS lookups through the
  resolver of the network, and HTTPS requests; no pings. A `:vpn` start with diagnostics off deletes
  the bundle only together with old log files, because only then the bundle can hold a copy of them.
- A custom DNS server always gets its queries through the tunnel (a host route when local network
  access is on), so a resolver on the local network cannot answer. The note on the DNS page says so.
- Permissions: `INTERNET`, `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_SYSTEM_EXEMPTED`,
  `POST_NOTIFICATIONS`, `ACCESS_NETWORK_STATE`, `HIDE_OVERLAY_WINDOWS`, `USE_BIOMETRIC` (the
  account screen prompt). Nothing else unless a task justifies it in its report.

## 11. Testing

- Rust: `cargo test` on the host for all patches (serde shapes, relay filter, UDP mode config).
  The Android and Linux syscall paths (`recvmmsg`, `sendmmsg`, the TUN) compile only for the device
  target: `cargo ndk -t arm64-v8a -P 35 clippy --lib --frozen` checks them, no test runs them.
- Speed lab (`rust/obscura-core/src/lab.rs`, ignored by a normal `cargo test`): the Stealth client code,
  the test relay and a link emulator (rate, delay, drop-tail buffer, loss, jitter, a size limit, a
  change during a run for a handover or an outage) in one process on the host, with Reno flows over
  ICMP echo (uploads or downloads) as the apps. Method and findings: `docs/research/speed-lab.md`. The same link
  for each run, so congestion control changes compare without network noise:
  `cargo test --release --locked --offline --lib lab:: -- --ignored --nocapture --test-threads=1`.
  It does not measure the phone's radio or a real relay: a phone A/B checks the result.
- CPU lab (`rust/obscura-core/src/lab/bench.rs`): the same client code on the loopback interface with the
  client on one worker thread, for the CPU time of each GB and the delay of a small packet. With
  `scripts/lab.zsh run -d` it runs on a phone through adb, with the real TUN reader and writer on a socket
  pair; `scripts/lab.zsh ab` runs two builds in turn and compares them. Method and results:
  `docs/research/lab-2026-12.md`.
  `lab::bench::sparse_padding` counts the packets and the uses of the radio of small exchanges with pauses and of a
  tunnel without traffic: the numbers that matter for the battery of a phone (`docs/research/lab-2027-01-android.md`).
- LAN lab: the CPU lab with its relay and exit on another machine of the LAN (`rust/lab-relay`, a Docker
  container), so that the packets go through a real interface: `scripts/lab.zsh run -r` and `ab -r`. It has
  no real relay, no TUN of the VPN service and no utun.
- Real link: `scripts/bench.zsh` measures the installed app through the real relay against a far end on a
  server of the owner (`scripts/probe`), with two states of the app in turn. Only the owner runs it. It is
  the last check, for large effects.
- Which of the three tools to use, and the rules of a comparison: `docs/research/measure.md`.
- A slow first hop (a queue in the phone itself) is a model on an Android emulator with `tc`, and one lab
  program runs the old and the new behaviour with an option (`LAB_ECN`, `LAB_SNDBUF`). Method, and the
  results of the changes of 0.2.24: `docs/research/lab-2026-12-27.md`.
- Kotlin JVM unit tests: JSON models against the sample JSON in `docs/research/rust-ffi.md`,
  `AccountNumber` (Verhoeff), settings serialization, sanitizer, state reducers.
- Contract: the Rust test `kotlin_contract_test.rs` writes `app/src/test/resources/core-contract.json`
  from Rust values; `CoreContractTest` checks that Kotlin encodes the same commands and decodes every
  result without losing a field. A change of a shape on either side fails one of the two tests.
  The fixture also holds the truth table of the hosting predicate (P53): Rust writes the result for
  each rule and pair of companies, and Kotlin must give the same result.
- Instrumented smoke test on the emulator AVD (API 37, 16 KB pages): the `:vpn` process loads the
  `.so`, `initialize` works, `getStatus` returns a not-logged-in status.
- Instrumented IPC test: `StatePushProbeTest` receives 2000 exits and 300 relays from another
  process (section 6).
- UI review by screenshots (`adb exec-out screencap -p`).
- NEVER create a real Obscura account or log in with a real or random account number in automated
  tests. Network calls to the Obscura API only through user action. The user does the live test.
