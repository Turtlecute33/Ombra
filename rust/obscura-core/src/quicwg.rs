use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use bytes::Bytes;
use futures::{FutureExt, Stream, StreamExt, stream::unfold};
use obscuravpn_api::relay_protocol::{MessageCode, MessageContext, MessageHeader, PROTOCOL_IDENTIFIER, RelayOpCode, RelayResponseCode};
use obscuravpn_api::wg_fragment::WgFragmentHeaderData;
use obscuravpn_api::wg_fragment::merge::{ReassembleResult, WgFragmentBuffer};
use obscuravpn_api::wg_fragment::split::WgMessageFragmenter;
use quinn::crypto::rustls::QuicClientConfig;
use quinn::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use quinn::rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use quinn::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use quinn::rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use quinn::{ClientConfig, rustls};
use rand::random;
use serde::{Deserialize, Serialize};
use smallvec::SmallVec;
use std::any::Any;
use std::collections::VecDeque;
use std::iter::once;
use std::mem;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::num::{NonZeroU32, Saturating};
#[cfg(any(target_os = "android", target_os = "linux"))]
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use strum::Display;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{Notify, watch};
use tokio::time::{Duration, Instant, sleep, sleep_until, timeout};
use tokio::{io, select, spawn};
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use uuid::Uuid;

use crate::bytes_arena::BytesArena;
use crate::datagram_coalescer::DatagramCoalescer;
use crate::int_helper::usize_into_u64;
use crate::liveness::LivenessChecker;
use crate::logging::DATAPATH_STATS_TARGET;
use crate::net::{NetworkInterface, RelayEndpoint};
use crate::net::{new_nonblocking_tcp, new_udp};
use crate::quic_tuning::{MtuChoices, MtuPolicy, QuicTuning, RelayConnection};
use crate::rate_limited_log;
use crate::tokio::AbortOnDrop;
use crate::wake_instant::WakeInstant;
use crate::wg_control_message_header::{WgControlMessageHeader, WgMessageDirection};

/// QUIC and TCP/TLS mode: 25 sends (2.5 s), as upstream, but a new initiation each second, as in Speed mode. Upstream
/// sends one initiation 25 times, and the exit answers only the first copy that it gets: after a lost response the
/// other copies stayed unanswered and the connect failed (Ombra patch P44, review 2026-11-30 F4).
const WG_FIRST_HANDSHAKE: FirstHandshake = FirstHandshake { sends: 25, sends_per_initiation: 10 };
const WG_FIRST_HANDSHAKE_TIMEOUT: Duration = Duration::from_millis(100);
/// How long the same initiation goes out again after a wake, before a new one (Ombra patch P55).
const WG_INITIATION_COPIES: Duration = Duration::from_secs(1);
/// Speed mode (Ombra patch P5): 5 s without an answer from the exit, then the connect fails with `udpHandshakeFailed`.
/// The exit drops copies of an initiation that it already answered (replay protection), so after a lost response only
/// a new initiation helps: one each second. The copies in between cover what the relay drops while it sets up the port
/// of a new tunnel; a response to the initiation before the last one still counts.
const WG_UDP_FIRST_HANDSHAKE: FirstHandshake = FirstHandshake { sends: 50, sends_per_initiation: 10 };

/// Room for one datagram from the relay in Speed mode. The WireGuard message of a 1500-byte packet is 1532 bytes.
const UDP_RECEIVE_SPACE: usize = 2048;

/// Ideally we would have a shorter QUIC idle timeout at the beginning and no timeout once the connection starts but this is not supported by quinn.
/// In theory this doesn't matter at all because we have setup timeouts and the keepalive checker once connected. But it serves as a failsafe.
pub const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(600);

const QUIC_STEP_TIMEOUT: Duration = Duration::from_secs(30);

const CONTROL_STREAM_WINDOW: u32 = 4 * 1024;

/// How fast to call `update_timers` while traffic is active.
///
/// In the boringtun repo they call it at 4Hz, however we have traditionally called it at 1Hz and doesn't seem to have any problems.
const WG_TIMER_TICK: Duration = Duration::from_secs(1);
/// The WireGuard timers run before the next packet when their last run is this long ago on the clock that counts
/// sleep (Ombra patch P47). More than one tick, so that a tick that is a little late does not run two times.
const WG_TIMERS_OVERDUE: Duration = Duration::from_secs(2);
/// The most datagrams that one receive batch reads and decrypts.
const RX_BATCH_SIZE: usize = 64;
/// The most datagrams that one `recvmmsg` call reads: 32 * 2048 bytes fill one `BytesArena` chunk of 64 KiB.
#[cfg(any(target_os = "android", target_os = "linux"))]
const UDP_RECVMMSG_BATCH: usize = 32;
pub const TUNNEL_MTU: u16 = 1280;

/// Max UDP payload size used by default if network MTU allows for it
pub const DEFAULT_UDP_PAYLOAD_SIZE: u16 = 1350;

/// TCP/TLS: the most OK responses that wait for the writer, 4 MiB (Ombra patch P34). The relay sends an op for each
/// packet, and only the writer takes the OKs away. That is about 12 s of a 1 Gbit/s download while the writer is
/// blocked, for example by a relay that stops reading.
const MAX_QUEUED_OKS: usize = 1 << 20;

pub const IPV4_UDP_OVERHEAD: u16 = 20 + 8;

const LIVENESS_MTU: u16 = 100;

/// neptun's `encapsulate` needs room for the packet plus 32 bytes, and at least 148 bytes (a handshake initiation).
const WG_DATA_MESSAGE_OVERHEAD: usize = 32;
const WG_ENCAPSULATE_MIN_SPACE: usize = 148;

/// The time between two log lines for a WireGuard error of one place in the code.
const WG_ERROR_LOG_SILENCE: Duration = Duration::from_secs(5);

/// Maximum number of fragments in the WireGuard fragment buffer.
///
/// 1Gb/s (not counting tunnel overhead) at 1350B per message results in a message frequency below 100k/s.
/// To cover 100ms of jitter (on top of regular latency) at this speed, the fragment buffer needs to span 10k consecutively sent messages.
/// At 1kB per fragment (half of a message, including a generous margin for allocation and tunnel overhead), this results in a peak memory consumption of 10MB.
///
/// The time span covered (max jitter without packet loss) is inversely proportional to the bandwidth (e.g. at 100Mb/s the 100ms max jitter grows to 1s).
const WG_FRAGMENT_BUFFER_LEN: NonZeroU32 = NonZeroU32::new(10_000).unwrap();

/// Maximum WireGuard fragment size, to prevent fragment buffer bloat due to malicious large packets.
///
/// A 1540B fragment, can hold a 1532B WireGuard message.
/// With 32B overhead per WireGuard message, this allows a single fragment to hold a 1500B IP packet without requiring the second fragment to carry any data.
const WG_FRAGMENT_MAX_SIZE: u16 = 1540;

#[derive(Debug, Error)]
pub enum QuicWgReceiveError {
    #[error("tunnel is dead")]
    TunnelDead,
    /// Large liveness probes were lost while small ones returned (Ombra patch P4, MTU floor guard 2).
    #[error("the path drops full-size packets")]
    LargePacketsLost,
    #[error("quic receive error: {0}")]
    QuicReceiveError(io::Error),
}

#[derive(Debug, Error)]
pub enum QuicWgConnectError {
    #[error("crypto config: {0}")]
    CryptoConfig(anyhow::Error),
    #[error("quic config: {0}")]
    QuicConfig(quinn::ConnectError),
    #[error("quic connect: {0}")]
    TransportConnect(io::Error),
    #[error("timeout {0}")]
    Timeout(&'static str),
    #[error("relay handshake: {0}")]
    RelayHandshake(#[from] QuicWgRelayHandshakeError),
    #[error("wireguard handshake: {0}")]
    WireguardHandshake(QuicWgWireguardHandshakeError),
    #[error("first pong: {0}")]
    FirstPong(QuicWgReceiveError),
}

#[derive(Debug, Error)]
pub enum QuicWgRelayHandshakeError {
    #[error("could not open control stream: {0}")]
    ControlStreamInitError(quinn::ConnectionError),
    #[error("could not receive message from control stream: {0}")]
    ControlStreamMessageReceiveError(io::Error),
    #[error("could not read protocol identifier from control stream: {0}")]
    ProtocolIdentifierReceiveFailed(io::Error),
    #[error("timeout {0}")]
    Timeout(&'static str),
    #[error("relay sent unexpected protocol indentifier: {0:#034x}")]
    UnexpectedProtocolIdentifierReceived(u128),
    #[error("could not write to control stream: {0}")]
    ControlStreamWriteError(io::Error),
    #[error("received {0}")]
    ReceivedErrorResponse(RelayErrorResponse),
}

#[derive(Debug, Error)]
#[error("relay error response code {error_code}: {message}")]
pub struct RelayErrorResponse {
    error_code: NonZeroU32,
    message: String,
}

#[derive(Debug, Error)]
#[error("unexpected relay op code {0:?}")]
pub struct UnexpectedOpCode(RelayOpCode);

impl RelayErrorResponse {
    pub fn new(error_code: NonZeroU32, message: &[u8]) -> Self {
        Self { error_code, message: String::from_utf8_lossy(message).into() }
    }
}

#[derive(Debug, Error)]
pub enum QuicWgWireguardHandshakeError {
    #[error("could not construct inititialization message")]
    InitMessageConstructError,
    #[error("could not send inititialization message: {0}")]
    InitMessageSendError(io::Error),
    #[error("could not receive response message: {0}")]
    RespMessageReceiveError(io::Error),
    #[error("response timeout")]
    RespMessageTimeout,
}

/// The traffic counters without a lock: `traffic_stats` does not wait for `wg_state` while packets flow.
struct AtomicTrafficStats {
    /// On the clock that goes on while the system sleeps: the time of the session in the app is the time since the connect.
    connected_at: WakeInstant,
    tx_bytes: AtomicU64,
    rx_bytes: AtomicU64,
    latest_latency_ms: AtomicU16,
}

impl AtomicTrafficStats {
    fn new(connected_at: WakeInstant) -> Self {
        Self {
            connected_at,
            tx_bytes: AtomicU64::new(0),
            rx_bytes: AtomicU64::new(0),
            latest_latency_ms: AtomicU16::new(0),
        }
    }

    fn snapshot(&self) -> QuicWgTrafficStats {
        QuicWgTrafficStats {
            connected_at: self.connected_at,
            tx_bytes: self.tx_bytes.load(Ordering::Relaxed),
            rx_bytes: self.rx_bytes.load(Ordering::Relaxed),
            latest_latency_ms: self.latest_latency_ms.load(Ordering::Relaxed),
        }
    }
}

pub struct QuicWgConn {
    wg_state: Mutex<WgState>,
    wg_sender: WgSender,
    wg_receiver: WgReceiver,
    traffic_stats: AtomicTrafficStats,
    client_public_key: PublicKey,
    exit_public_key: PublicKey,
    /// A wake or a move sent a probe: `forward_to` polls the liveness check at once, for the time of the next probe.
    liveness_restarted: Notify,
    _tcp_tls_sender_abort: Option<AbortOnDrop>,
    _quic_control_stream: Option<(quinn::SendStream, quinn::RecvStream)>,
    /// Keep this field last: fields drop in order, so it drops after the data path stopped (Ombra patch P5).
    _close_guard: Option<Box<dyn Any + Send + Sync>>,
}

#[derive(Clone, Copy, Debug)]
pub struct QuicWgTrafficStats {
    pub connected_at: WakeInstant,
    pub tx_bytes: u64,
    pub rx_bytes: u64,
    pub latest_latency_ms: u16,
}

struct WgState {
    buffer: Vec<u8>,
    tx_arena: BytesArena,
    rx_arena: BytesArena,
    next_wg_timers_tick: Instant,
    /// When the WireGuard timers are overdue: [`WG_TIMERS_OVERDUE`] after their last run (Ombra patch P47).
    wg_timers_overdue_at: WakeInstant,
    next_liveness_poll: WakeInstant,
    tick_stats: TickStats,
    wg: Tunn,
    /// The last handshake initiation and when it was made, for the copies after a wake (Ombra patch P55).
    last_initiation: Option<(WakeInstant, Bytes)>,
    liveness_checker: LivenessChecker,
    fragmenter: WgMessageFragmenter,
    /// `None` in Speed mode: plain WireGuard over UDP has no fragments (Ombra patch P5). There a received datagram is
    /// a slice of a 64 KiB arena chunk, which a buffered fragment would keep alive.
    fragment_buffer: Option<WgFragmentBuffer>,
}

impl WgState {
    /// While the first probes after a wake or a move have no answer, and WireGuard has no session: the handshake
    /// initiation again (Ombra patch P55). After a sleep of more than 3 minutes the first initiation goes out at the wake,
    /// when the Wi-Fi of a Mac does not work yet, and WireGuard sends the next one only after 5 s. The liveness check ended
    /// the tunnel before that. On a phone the same loss of one initiation or of its response, after a sleep of more than
    /// 3 minutes, ended a tunnel that worked (Ombra patch P67).
    ///
    /// As in the first handshake (P44), copies go out for 1 s and then a new initiation. WireGuard takes a response only to
    /// its last two initiations, so with a new one each time no response came in time on a path of more than 500 ms. An
    /// exit that has answered ignores a copy.
    fn repeat_handshake_after_wake(&mut self, wg_messages: &mut WgMessages) {
        if !self.liveness_checker.is_waking() || self.wg.time_since_last_handshake().is_some() {
            return;
        }
        if let Some((made_at, initiation)) = &self.last_initiation
            && WakeInstant::now().saturating_duration_since(*made_at) < WG_INITIATION_COPIES
        {
            wg_messages.push(initiation.clone());
            return;
        }
        if let TunnResult::WriteToNetwork(wg_message) = self.wg.format_handshake_initiation(&mut self.buffer, true) {
            if let Some(header) = WgControlMessageHeader::parse(wg_message) {
                header.log(WgMessageDirection::Sent);
            }
            let wg_message = Bytes::copy_from_slice(wg_message);
            self.keep_initiation(&wg_message);
            wg_messages.push(wg_message);
        }
    }

    fn keep_initiation(&mut self, wg_message: &[u8]) {
        if let Some(WgControlMessageHeader::HandshakeInitiation { .. }) = WgControlMessageHeader::parse(wg_message) {
            // A copy: the message can be a slice of an arena chunk, which it would keep alive.
            self.last_initiation = Some((WakeInstant::now(), Bytes::copy_from_slice(wg_message)));
        }
    }

    /// Runs the WireGuard timers now when they are overdue, and adds their messages to `wg_messages` (Ombra patch
    /// P47). The 1 Hz tick is a tokio timer, which stops while the phone sleeps, and WireGuard removes an expired
    /// session only in its timers. So after a sleep of more than 3 minutes, the packets and the wake probe that were
    /// sent before the next tick (up to 1 s) used a session that the exit rejects, and were lost. With the timers
    /// first, WireGuard keeps these packets and starts the handshake at once. A session that the exit makes after a
    /// sleep also gets the correct time, so the next tick does not remove it.
    fn run_overdue_wg_timers(&mut self, wg_messages: &mut WgMessages) {
        let now = WakeInstant::now();
        if now < self.wg_timers_overdue_at {
            return;
        }
        self.wg_timers_overdue_at = now + WG_TIMERS_OVERDUE;
        loop {
            match self.wg.update_timers(&mut self.buffer) {
                // A handshake initiation or a keepalive: both fit each datagram.
                TunnResult::WriteToNetwork(wg_message) => {
                    if let Some(header) = WgControlMessageHeader::parse(wg_message) {
                        header.log(WgMessageDirection::Sent);
                    }
                    let wg_message = Bytes::copy_from_slice(wg_message);
                    self.keep_initiation(&wg_message);
                    wg_messages.push(wg_message);
                    self.liveness_checker.sent_wg_message(now);
                }
                // Also `ConnectionExpired` after 9 minutes without a handshake: the next packet starts one.
                TunnResult::Err(error) => {
                    rate_limited_log!(
                        WG_ERROR_LOG_SILENCE,
                        tracing::warn!(message_id = "Rw5tKc2N", ?error, "wireguard timer error")
                    );
                    return;
                }
                _ => return,
            }
        }
    }

    /// Encrypts `packet` for the exit and adds the WireGuard message to `wg_messages`, as two fragments when it does
    /// not fit one QUIC datagram. The message is written into the arena, so it needs no copy (C3).
    fn encapsulate(&mut self, packet: &[u8], max_wg_message_size: Option<u16>, wg_messages: &mut WgMessages) {
        let space = packet.len().saturating_add(WG_DATA_MESSAGE_OVERHEAD).max(WG_ENCAPSULATE_MIN_SPACE);
        let wg_message_len = match self.wg.encapsulate(packet, self.tx_arena.space(space)) {
            TunnResult::WriteToNetwork(wg_message) => {
                if let Some(header) = WgControlMessageHeader::parse(wg_message) {
                    header.log(WgMessageDirection::Sent);
                }
                wg_message.len()
            }
            // WireGuard has no session and keeps the packet for the one that the handshake in progress gives.
            TunnResult::Done => return,
            TunnResult::Err(error) => {
                rate_limited_log!(WG_ERROR_LOG_SILENCE, tracing::warn!(message_id = "MAvGA9tf", ?error, "wireguard error"));
                return;
            }
            TunnResult::WriteToTunnelV4(_, _) | TunnResult::WriteToTunnelV6(_, _) => {
                tracing::error!(message_id = "mOwsH8Eu", "WG encapsulate yielded a received ip packet");
                return;
            }
        };
        let wg_message = self.tx_arena.take(wg_message_len);
        self.keep_initiation(&wg_message);
        self.tick_stats.wg_tx_count += 1;
        let (first, second) = match max_wg_message_size {
            Some(max_size) => self.fragmenter.fragment(wg_message, max_size),
            None => (wg_message, None),
        };
        self.tick_stats.wg_tx_fragmented_count += u64::from(second.is_some());
        wg_messages.extend(once(first).chain(second));
    }
}

/// What a WireGuard call produced, after `QuicWgConn::handle_result` sent messages for the network.
enum WgOutput {
    Done,
    MessageSent,
    /// An IP packet for the TUN, of this length, at the start of the destination buffer.
    Packet(usize),
}

/// The WireGuard messages of one send call, without a heap allocation for up to 64 of them.
type WgMessages = SmallVec<[Bytes; 64]>;

#[derive(Clone, Copy, Debug, Default)]
struct TickStats {
    ip_tx_count: Saturating<u64>,
    wg_tx_count: Saturating<u64>,
    wg_tx_fragmented_count: Saturating<u64>,
    ip_rx_count: Saturating<u64>,
    wg_rx_count: Saturating<u64>,
    wg_rx_fragment_buffered_count: Saturating<u64>,
    wg_rx_fragment_reassembled_count: Saturating<u64>,
    wg_rx_fragment_max_message_size: Option<u16>,
    min_ip_tx_size: Option<usize>,
    max_ip_tx_size: Option<usize>,
    min_ip_rx_size: Option<usize>,
    max_ip_rx_size: Option<usize>,
}

#[derive(Debug, Display, Eq, PartialEq, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum TransportKind {
    Quic,
    TcpTls,
    /// Ombra patch P5.
    WireguardUdp,
}

enum Received {
    Packet(Bytes),
    Pong,
}

#[derive(Clone)]
pub struct QuicWgConnPacketSender(Weak<QuicWgConn>);

impl QuicWgConnPacketSender {
    pub fn new(conn: Option<&Arc<QuicWgConn>>) -> Self {
        Self(conn.map(Arc::downgrade).unwrap_or_default())
    }

    pub fn send<'a>(&self, packets: impl Iterator<Item = &'a [u8]>) {
        if let Some(conn) = self.0.upgrade() {
            conn.send(packets)
        }
    }

    /// How many bytes of packets the tunnel takes now without a long queue of its own (Ombra patch P60). 0: the queue
    /// is full. A caller that can leave its packets where they are, as in the kernel queue of a macOS `utun`, asks this
    /// before it reads them. There each flow has its own queue, a quiet flow goes first, and TCP slows down. In the queue of
    /// quinn, all packets wait in one line, and the oldest ones are dropped when it is full.
    ///
    /// It never waits, so the caller can look again with another tunnel. `usize::MAX` without a tunnel (`send` then
    /// drops the packets) and in the modes that have no limit here.
    pub fn room(&self) -> usize {
        match self.0.upgrade().as_deref().map(|conn| &conn.wg_sender) {
            Some(WgSender::Quic { conn, .. }) => conn.send_room(),
            Some(WgSender::TcpTls { .. } | WgSender::Udp { .. }) | None => usize::MAX,
        }
    }
}

impl QuicWgConn {
    pub async fn connect(
        relay_handshaking: QuicWgConnHandshaking,
        client_secret_key: StaticSecret,
        exit_public_key: PublicKey,
        client_ip_v4: Ipv4Addr,
        ping_target_ip_v4: Ipv4Addr,
        token: Uuid,
    ) -> Result<Self, QuicWgConnectError> {
        // With padding every packet has the size of the floor, so a small probe tests the same size as a large one, and
        // large probes can only add losses to the count of guard 2 (Ombra patch P46). A path that drops full-size
        // packets then loses all packets, and the liveness check ends the tunnel.
        let large_probes = relay_handshaking.mtu_floor() && !relay_handshaking.pads_to_mtu();
        let transport = relay_handshaking.authenticate(token).await?.into_wg_transport();
        tracing::info!(message_id = "UROUZerU", "completed handshake with relay");
        Self::connect_over(
            transport,
            client_secret_key,
            exit_public_key,
            client_ip_v4,
            ping_target_ip_v4,
            large_probes.then_some(TUNNEL_MTU),
            WG_FIRST_HANDSHAKE,
        )
        .await
    }

    /// Speed mode (Ombra patch P5): plain WireGuard over UDP to `endpoint`, the relay port of an API tunnel. There is no
    /// relay handshake and no token: the relay knows the tunnel by its port. Messages that do not fit the socket's send
    /// buffer are dropped, as WireGuard does, and none is fragmented.
    pub async fn connect_udp(
        endpoint: SocketAddrV4,
        network_interface: Option<&NetworkInterface>,
        client_secret_key: StaticSecret,
        exit_public_key: PublicKey,
        client_ip_v4: Ipv4Addr,
        ping_target_ip_v4: Ipv4Addr,
    ) -> Result<Self, QuicWgConnectError> {
        let relay = RelayUdpSocket::connect(endpoint, network_interface)
            .await
            .map_err(QuicWgConnectError::TransportConnect)?;
        let relay = Arc::new(relay);
        tracing::info!(message_id = "Gm4tUq7c", %endpoint, "starting WireGuard handshake over UDP");
        let transport = WgTransport {
            sender: WgSender::Udp { relay: relay.clone(), dropped: AtomicU64::new(0) },
            receiver: WgReceiver::Udp { relay, arena: Default::default() },
            quic_control_stream: None,
            tcp_tls_sender_abort: None,
        };
        Self::connect_over(
            transport,
            client_secret_key,
            exit_public_key,
            client_ip_v4,
            ping_target_ip_v4,
            None,
            WG_UDP_FIRST_HANDSHAKE,
        )
        .await
    }

    /// The WireGuard handshake with the exit over `transport`, then the first liveness pong.
    async fn connect_over(
        transport: WgTransport,
        client_secret_key: StaticSecret,
        exit_public_key: PublicKey,
        client_ip_v4: Ipv4Addr,
        ping_target_ip_v4: Ipv4Addr,
        large_probe_mtu: Option<u16>,
        first_handshake: FirstHandshake,
    ) -> Result<Self, QuicWgConnectError> {
        let client_public_key = PublicKey::from(&client_secret_key);
        let WgTransport { sender: mut wg_sender, receiver: mut wg_receiver, quic_control_stream, tcp_tls_sender_abort } = transport;
        let index = random();
        let mut wg = Tunn::new(client_secret_key, exit_public_key, None, None, index, None).unwrap();
        Self::first_wg_handshake(&mut wg, &mut wg_sender, &mut wg_receiver, first_handshake)
            .await
            .map_err(QuicWgConnectError::WireguardHandshake)?;
        tracing::info!(message_id = "TJ4nH30h", "connected to exit");
        let now = Instant::now();
        let mut liveness_checker = LivenessChecker::new(LIVENESS_MTU, large_probe_mtu, client_ip_v4, ping_target_ip_v4);
        if matches!(wg_sender, WgSender::Quic { .. }) {
            liveness_checker = liveness_checker.with_relay_timeout(QUIC_IDLE_TIMEOUT);
        }
        let wg_state = Mutex::new(WgState {
            wg,
            last_initiation: None,
            buffer: vec![0u8; usize::from(u16::MAX)],
            tx_arena: BytesArena::default(),
            rx_arena: BytesArena::default(),
            next_wg_timers_tick: now + WG_TIMER_TICK,
            wg_timers_overdue_at: WakeInstant::now() + WG_TIMERS_OVERDUE,
            next_liveness_poll: WakeInstant::now(),
            liveness_checker,
            tick_stats: Default::default(),
            fragmenter: Default::default(),
            fragment_buffer: wg_receiver
                .has_fragments()
                .then(|| WgFragmentBuffer::new(WG_FRAGMENT_BUFFER_LEN, WG_FRAGMENT_MAX_SIZE)),
        });
        let conn = Self {
            wg_receiver,
            wg_sender,
            wg_state,
            traffic_stats: AtomicTrafficStats::new(WakeInstant::now()),
            client_public_key,
            exit_public_key,
            liveness_restarted: Notify::new(),
            _tcp_tls_sender_abort: tcp_tls_sender_abort,
            _quic_control_stream: quic_control_stream,
            _close_guard: None,
        };
        conn.wait_for_first_pong().await.map_err(QuicWgConnectError::FirstPong)?;
        Ok(conn)
    }

    /// `guard` is dropped with the connection, after its data path stopped: after the socket of the Speed mode closed,
    /// so that nothing is sent to a deleted API tunnel (Ombra patch P5).
    pub fn with_close_guard(mut self, guard: impl Any + Send + Sync) -> Self {
        self._close_guard = Some(Box::new(guard));
        self
    }

    async fn wait_for_first_pong(&self) -> Result<(), QuicWgReceiveError> {
        loop {
            match self.receive_packet_or_pong().await? {
                Received::Pong => return Ok(()),
                Received::Packet(packet) => {
                    tracing::warn!(message_id = "fP3mWq8Z", len = packet.len(), "dropping packet received before first pong")
                }
            }
        }
    }

    fn build_first_wg_handshake_init(wg: &mut Tunn) -> Result<Bytes, QuicWgWireguardHandshakeError> {
        let mut buf = vec![0u8; usize::from(u16::MAX)];
        let data = match wg.format_handshake_initiation(&mut buf, true) {
            TunnResult::WriteToNetwork(data) => Bytes::copy_from_slice(data),
            _ => return Err(QuicWgWireguardHandshakeError::InitMessageConstructError),
        };
        Ok(data)
    }

    async fn wait_for_first_handshake_response(
        wg: &mut Tunn,
        wg_receiver: &mut WgReceiver,
        wg_sender: &WgSender,
    ) -> Result<(), QuicWgWireguardHandshakeError> {
        let mut buf = vec![0u8; usize::from(u16::MAX)];
        timeout(WG_FIRST_HANDSHAKE_TIMEOUT, async {
            while wg.time_since_last_handshake().is_none() {
                let mut datagram = wg_receiver
                    .receive_wg_message()
                    .await
                    .map_err(QuicWgWireguardHandshakeError::RespMessageReceiveError)?;
                if let Some(header) = WgControlMessageHeader::parse(&datagram) {
                    header.log(WgMessageDirection::Received);
                }
                loop {
                    let res = wg.decapsulate(None, &datagram, &mut buf);
                    match Self::handle_result(wg_sender, res) {
                        WgOutput::MessageSent => {
                            datagram.truncate(0);
                            continue;
                        }
                        WgOutput::Packet(_) => tracing::warn!(message_id = "d8pzbt5Z", "unexpected packet during first WG handshake"),
                        WgOutput::Done => break,
                    }
                }
            }
            Ok(())
        })
        .await
        .map_err(|_| QuicWgWireguardHandshakeError::RespMessageTimeout)?
    }

    async fn first_wg_handshake(
        wg: &mut Tunn,
        wg_sender: &mut WgSender,
        wg_receiver: &mut WgReceiver,
        first_handshake: FirstHandshake,
    ) -> Result<(), QuicWgWireguardHandshakeError> {
        let mut handshake_init = Self::build_first_wg_handshake_init(wg)?;
        let mut resends = first_handshake.sends;
        let mut sends_of_initiation = 0;
        loop {
            resends -= 1;
            if sends_of_initiation == first_handshake.sends_per_initiation {
                handshake_init = Self::build_first_wg_handshake_init(wg)?;
                sends_of_initiation = 0;
            }
            sends_of_initiation += 1;
            if let Some(header) = WgControlMessageHeader::parse(&handshake_init) {
                header.log(WgMessageDirection::Sent);
            }
            wg_sender.send_wg_message(handshake_init.clone());
            match Self::wait_for_first_handshake_response(wg, wg_receiver, wg_sender).await {
                Ok(()) => return Ok(()),
                Err(err) => match err {
                    QuicWgWireguardHandshakeError::RespMessageTimeout => {
                        tracing::info!(message_id = "dHFvpzvl", "exit handshake timeout, packet may have gotten lost");
                        if resends == 0 {
                            tracing::info!(
                                message_id = "ZvQp8VQQ",
                                "too many exit handshake resend attempts, exit may not be configured"
                            );
                            break;
                        }
                    }
                    err => return Err(err),
                },
            }
        }
        Err(QuicWgWireguardHandshakeError::RespMessageTimeout)
    }

    /// Sends a message that WireGuard wrote for the network.
    fn handle_result(wg_sender: &WgSender, res: TunnResult<'_>) -> WgOutput {
        match res {
            TunnResult::Done => WgOutput::Done,
            TunnResult::WriteToNetwork(wg_message) => {
                if let Some(header) = WgControlMessageHeader::parse(wg_message) {
                    header.log(WgMessageDirection::Sent);
                }
                wg_sender.send_wg_message(Bytes::copy_from_slice(wg_message));
                WgOutput::MessageSent
            }
            TunnResult::WriteToTunnelV4(packet, ..) | TunnResult::WriteToTunnelV6(packet, ..) => WgOutput::Packet(packet.len()),
            // Also for each datagram that does not decrypt, which any host on the path can send (Ombra patch P23).
            TunnResult::Err(error) => {
                rate_limited_log!(WG_ERROR_LOG_SILENCE, tracing::warn!(message_id = "uQ0xQcPP", ?error, "wireguard error"));
                WgOutput::Done
            }
        }
    }

    /// Sends the packets that WireGuard queued while it had no session, after a handshake.
    fn send_queued_packets(wg: &mut Tunn, buffer: &mut [u8], wg_sender: &WgSender, tick_stats: &mut TickStats) {
        // Decapsulating nothing gives only messages for the network.
        while let WgOutput::MessageSent = Self::handle_result(wg_sender, wg.decapsulate(None, &[], buffer)) {
            tick_stats.wg_tx_count += 1;
        }
    }

    /// Ombra patch P4: `wg_state` is locked once per batch of packets (C1), and the messages go to quinn after it is
    /// unlocked (C2), so that the receive path does not wait for quinn's connection lock.
    fn send<'a>(&self, packets: impl Iterator<Item = &'a [u8]>) {
        let max_wg_message_size = self.wg_sender.max_wg_message_size();
        let mut wg_messages = WgMessages::new();
        let mut batch_tx_bytes = 0u64;
        {
            let mut wg_state = self.wg_state.lock().unwrap();
            wg_state.run_overdue_wg_timers(&mut wg_messages);
            if let Some(probe) = wg_state.liveness_checker.sent_traffic() {
                wg_state.encapsulate(&probe, max_wg_message_size, &mut wg_messages);
            }
            // The first packet after a long sleep: the tunnel ends at the next poll, so that poll comes now (P67).
            if wg_state.liveness_checker.relay_forgot() {
                self.liveness_restarted.notify_one();
            }
            for packet in packets {
                batch_tx_bytes += usize_into_u64(packet.len());
                wg_state.tick_stats.ip_tx_count += 1;
                wg_state.tick_stats.min_ip_tx_size = Some(wg_state.tick_stats.min_ip_tx_size.unwrap_or(usize::MAX).min(packet.len()));
                wg_state.tick_stats.max_ip_tx_size = Some(wg_state.tick_stats.max_ip_tx_size.unwrap_or(0).max(packet.len()));
                wg_state.encapsulate(packet, max_wg_message_size, &mut wg_messages);
            }
        }
        self.traffic_stats.tx_bytes.fetch_add(batch_tx_bytes, Ordering::Relaxed);
        self.wg_sender.send_wg_messages(wg_messages, max_wg_message_size);
    }

    pub fn wake(&self) {
        self.send_wake_probe(false)
    }

    /// Sends a liveness probe at once; for a wake, only when no packet came from the exit in the last 3 s. Until a probe
    /// is answered, the tunnel counts as dead after 2 lost probes, as after a sleep. With `rebind` the liveness check
    /// also follows the new socket; in Speed mode a WireGuard keepalive goes first.
    fn send_wake_probe(&self, rebind: bool) {
        let max_wg_message_size = self.wg_sender.max_wg_message_size();
        let speed_mode = self.transport() == TransportKind::WireguardUdp;
        let mut wg_messages = WgMessages::new();
        {
            let mut wg_state = self.wg_state.lock().unwrap();
            wg_state.run_overdue_wg_timers(&mut wg_messages);
            // quinn reads the old socket until a packet comes on the new one; Speed mode closes it.
            let probe = match rebind {
                true => Some(wg_state.liveness_checker.rebind(!speed_mode)),
                false => wg_state.liveness_checker.maybe_wake(),
            };
            if let Some(probe) = probe {
                if rebind && speed_mode {
                    wg_state.encapsulate(&[], max_wg_message_size, &mut wg_messages);
                }
                wg_state.encapsulate(&probe, max_wg_message_size, &mut wg_messages);
                self.liveness_restarted.notify_one();
            }
        }
        self.wg_sender.send_wg_messages(wg_messages, max_wg_message_size);
    }

    /// Moves the tunnel to a new socket on `network_interface` after a network change (Ombra patch P4, D1 and D2). The
    /// relay, the exit and the tunnel addresses stay. A liveness probe goes out at once with the strictness after a
    /// wake, so when the relay does not follow the new address, the tunnel is dead in about 2 s and the tunnel loop
    /// connects again.
    pub async fn rebind(&self, network_interface: &NetworkInterface) -> io::Result<()> {
        match &self.wg_sender {
            // quinn sends a PING from the new address, with a new connection ID of the relay.
            WgSender::Quic { conn, .. } => conn.rebind(new_udp(Some(network_interface))?)?,
            WgSender::Udp { relay, .. } => relay.rebind(network_interface).await?,
            WgSender::TcpTls { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "a TCP connection cannot move to another network",
                ));
            }
        }
        // In Speed mode a WireGuard keepalive tells the relay the new address at once (D2).
        self.send_wake_probe(true);
        Ok(())
    }

    /// The MTU choices of a QUIC connection, `None` in the other modes.
    pub fn mtu_choices(&self) -> Option<MtuChoices> {
        match &self.wg_sender {
            WgSender::Quic { conn, .. } => Some(conn.mtu_choices()),
            WgSender::TcpTls { .. } | WgSender::Udp { .. } => None,
        }
    }

    /// Gives the decrypted IP packets to `on_packets` in batches until the tunnel fails. `wg_state` is locked one time
    /// for each batch, and the two timers stay pinned between the batches.
    pub async fn forward_to(&self, mut on_packets: impl FnMut(&mut Vec<Bytes>)) -> QuicWgReceiveError {
        let (first_wg_tick, first_liveness_poll) = {
            let wg_state = self.wg_state.lock().unwrap();
            (wg_state.next_wg_timers_tick, wg_state.next_liveness_poll)
        };
        let wg_timer = sleep_until(first_wg_tick);
        let liveness_timer = sleep(first_liveness_poll.remaining());
        tokio::pin!(wg_timer, liveness_timer);
        let liveness_restarted = self.liveness_restarted.notified();
        tokio::pin!(liveness_restarted);
        let mut raw_batch = Vec::with_capacity(RX_BATCH_SIZE);
        let mut out_batch = Vec::with_capacity(RX_BATCH_SIZE);
        loop {
            // The WireGuard timers come first, as in `receive_packet_or_pong`: a socket that always has data must not
            // stop a rekey.
            let poll_liveness = select! {
                biased;
                _ = &mut wg_timer => {
                    wg_timer.as_mut().reset(self.run_wg_timers_tick());
                    false
                }
                result = self.wg_receiver.receive_wg_messages(&mut raw_batch) => {
                    if let Err(error) = result {
                        return QuicWgReceiveError::QuicReceiveError(error);
                    }
                    let got_pong = self.decapsulate_batch(&mut raw_batch, &mut out_batch);
                    if !out_batch.is_empty() {
                        on_packets(&mut out_batch);
                        out_batch.clear();
                    }
                    // A pong can end the last open probe: the next poll can come later.
                    got_pong
                }
                _ = &mut liveness_timer => true,
                () = &mut liveness_restarted => {
                    liveness_restarted.set(self.liveness_restarted.notified());
                    true
                }
            };
            if poll_liveness {
                match self.poll_liveness() {
                    Ok(next_poll) => liveness_timer.as_mut().reset(Instant::now() + next_poll.remaining()),
                    Err(error) => return error,
                }
            }
        }
    }

    /// Runs boringtun's timers and logs the data path stats. Returns the time of the next tick. The tick stays at 1 Hz:
    /// boringtun stamps each packet with the time of the last tick, so a longer period gives wrong timer decisions.
    fn run_wg_timers_tick(&self) -> Instant {
        let (tick_stats, next_tick) = {
            let wg_state = &mut *self.wg_state.lock().unwrap();
            loop {
                let timer_result = wg_state.wg.update_timers(&mut wg_state.buffer);
                match Self::handle_result(&self.wg_sender, timer_result) {
                    WgOutput::MessageSent => wg_state.liveness_checker.sent_wg_message(WakeInstant::now()),
                    WgOutput::Packet(_) => tracing::warn!(message_id = "nmuKdNnr", "unexpected packet during update_timers"),
                    WgOutput::Done => break,
                }
            }
            wg_state.next_wg_timers_tick = Instant::now() + WG_TIMER_TICK;
            wg_state.wg_timers_overdue_at = WakeInstant::now() + WG_TIMERS_OVERDUE;
            (mem::take(&mut wg_state.tick_stats), wg_state.next_wg_timers_tick)
        };
        if let WgSender::Quic { conn, .. } = &self.wg_sender {
            conn.adapt_send_buffer();
            if conn.follow_source_address() {
                tracing::info!(message_id = "Hn4dQs7V", "the QUIC socket moved to the source address of now");
                self.send_wake_probe(true);
            }
        }
        self.log_datapath_stats(tick_stats);
        next_tick
    }

    /// Polls the liveness checker and sends its probes. Returns the time of the next poll.
    fn poll_liveness(&self) -> Result<WakeInstant, QuicWgReceiveError> {
        let max_wg_message_size = self.wg_sender.max_wg_message_size();
        let mut wg_messages = WgMessages::new();
        let poll = {
            let wg_state = &mut *self.wg_state.lock().unwrap();
            wg_state.run_overdue_wg_timers(&mut wg_messages);
            let poll = loop {
                match wg_state.liveness_checker.poll() {
                    crate::liveness::LivenessCheckerPoll::Dead => break Err(QuicWgReceiveError::TunnelDead),
                    crate::liveness::LivenessCheckerPoll::LargeProbesLost => break Err(QuicWgReceiveError::LargePacketsLost),
                    crate::liveness::LivenessCheckerPoll::AliveUntil(pending_until) => break Ok(pending_until),
                    crate::liveness::LivenessCheckerPoll::SendPacket(probe) => {
                        wg_state.repeat_handshake_after_wake(&mut wg_messages);
                        wg_state.encapsulate(&probe, max_wg_message_size, &mut wg_messages);
                    }
                }
            };
            if let Ok(pending_until) = poll {
                wg_state.next_liveness_poll = pending_until;
                // The other case of P75: an exchange of an app that ends with a packet from the exit, and a probe whose
                // answer came while the app still sent. The poll comes each second at least.
                if wg_state.liveness_checker.keepalive_is_due() {
                    wg_state.encapsulate(&[], None, &mut wg_messages);
                    wg_state.liveness_checker.paid_keepalive();
                }
            }
            poll
        };
        self.wg_sender.send_wg_messages(wg_messages, max_wg_message_size);
        poll
    }

    /// Decrypts all WireGuard messages of `raw_batch` with one `wg_state` lock, and puts the IP packets in `out_batch`.
    /// Returns true when a liveness pong was in the batch.
    fn decapsulate_batch(&self, raw_batch: &mut Vec<Bytes>, out_batch: &mut Vec<Bytes>) -> bool {
        let mut batch_rx_bytes = 0u64;
        let mut got_pong = false;
        let mut got_handshake = false;
        let mut latest_latency = None;
        let mut timer_messages = WgMessages::new();
        {
            let mut wg_state = self.wg_state.lock().unwrap();
            wg_state.run_overdue_wg_timers(&mut timer_messages);
            let WgState { buffer, rx_arena, wg, tick_stats, liveness_checker, fragment_buffer, .. } = &mut *wg_state;
            for wg_message in raw_batch.drain(..) {
                let wg_message = match reassemble(fragment_buffer.as_mut(), wg_message) {
                    ReassembleResult::NotFragmented(msg) => msg,
                    ReassembleResult::Reassembled(msg) => {
                        tick_stats.wg_rx_fragment_reassembled_count += 1;
                        msg
                    }
                    ReassembleResult::UnmatchedFragment { max_message_size } => {
                        tick_stats.wg_rx_fragment_buffered_count += 1;
                        tick_stats.wg_rx_fragment_max_message_size = Some(max_message_size);
                        continue;
                    }
                };
                // WireGuard has no empty message. neptun reads one as "send a packet that waits for a session", with the
                // space of a handshake answer as its buffer, and panics when the packet does not fit: an empty
                // datagram from the relay, or in Speed mode from a host that forges the relay's address, could end
                // the process (Ombra patch P48).
                if wg_message.is_empty() {
                    continue;
                }
                tick_stats.wg_rx_count += 1;
                if let Some(header) = WgControlMessageHeader::parse(&wg_message) {
                    header.log(WgMessageDirection::Received);
                }
                let res = wg.decapsulate(None, &wg_message, rx_arena.space(wg_message.len().max(WG_ENCAPSULATE_MIN_SPACE)));
                if let TunnResult::WriteToNetwork(..) = &res {
                    tick_stats.wg_tx_count += 1;
                }
                match Self::handle_result(&self.wg_sender, res) {
                    WgOutput::Packet(len) => {
                        let packet = rx_arena.take(len);
                        tick_stats.ip_rx_count += 1;
                        tick_stats.min_ip_rx_size = Some(tick_stats.min_ip_rx_size.unwrap_or(usize::MAX).min(packet.len()));
                        tick_stats.max_ip_rx_size = Some(tick_stats.max_ip_rx_size.unwrap_or(0).max(packet.len()));
                        batch_rx_bytes += usize_into_u64(packet.len());
                        if let Some(latency) = liveness_checker.process_potential_probe_response(&packet) {
                            latest_latency = Some(u16::try_from(latency.as_millis()).unwrap_or(u16::MAX));
                            got_pong = true;
                        } else {
                            out_batch.push(packet);
                        }
                    }
                    WgOutput::MessageSent => {
                        liveness_checker.sent_wg_message(WakeInstant::now());
                        Self::send_queued_packets(wg, buffer, &self.wg_sender, tick_stats);
                        // A handshake message of the exit that WireGuard accepted and answered: the exit is there, as
                        // a packet from it shows. Without a session the first probe answer needs two round trips, and
                        // on a very slow path the check after a wake ended before it (P67).
                        got_handshake = true;
                    }
                    WgOutput::Done => {}
                }
            }
            if batch_rx_bytes > 0 || got_handshake {
                liveness_checker.received_traffic();
            }
            if batch_rx_bytes > 0 {
                liveness_checker.received_data();
            }
            // Ombra patch P75, Android only. The answer of a probe is a data packet from the exit, and WireGuard
            // must answer such a packet within 10 s, with a keepalive when nothing else goes out. So each probe of a
            // tunnel without traffic, and the last probe of each exchange of an app, made the radio of the phone work
            // a second time, 10 s later. The keepalive goes now: the radio is on, and quinn puts its ACK of the answer
            // into the same packet, in place of a packet of its own. When this one is lost, WireGuard does not send it
            // again, as before.
            if !crate::MAC_CLIENT && got_pong && out_batch.is_empty() && liveness_checker.is_quiet() {
                wg_state.encapsulate(&[], None, &mut timer_messages);
                wg_state.liveness_checker.paid_keepalive();
            }
        }
        if !timer_messages.is_empty() {
            self.wg_sender.send_wg_messages(timer_messages, None);
        }
        if batch_rx_bytes > 0 {
            self.traffic_stats.rx_bytes.fetch_add(batch_rx_bytes, Ordering::Relaxed);
        }
        if let Some(ms) = latest_latency {
            self.traffic_stats.latest_latency_ms.store(ms, Ordering::Relaxed);
        }
        got_pong
    }

    pub async fn receive(&self) -> Result<Bytes, QuicWgReceiveError> {
        loop {
            match self.receive_packet_or_pong().await? {
                Received::Packet(packet) => return Ok(packet),
                Received::Pong => {}
            }
        }
    }

    async fn receive_packet_or_pong(&self) -> Result<Received, QuicWgReceiveError> {
        loop {
            let next_liveness_poll;
            let next_wg_timers_tick;
            {
                let wg_state = &mut *self.wg_state.lock().unwrap();
                next_liveness_poll = wg_state.next_liveness_poll;
                next_wg_timers_tick = wg_state.next_wg_timers_tick;
            }

            select! {
                biased;
                _ = sleep_until(next_wg_timers_tick) => {
                    self.run_wg_timers_tick();
                }
                result = self.wg_receiver.receive_wg_message() => {
                    let wg_message = result.map_err(QuicWgReceiveError::QuicReceiveError)?;
                    let mut raw = Vec::with_capacity(1);
                    raw.push(wg_message);
                    let mut out = Vec::with_capacity(1);
                    let got_pong = self.decapsulate_batch(&mut raw, &mut out);
                    if let Some(packet) = out.pop() {
                        return Ok(Received::Packet(packet));
                    }
                    if got_pong {
                        return Ok(Received::Pong);
                    }
                }
                _ = sleep(next_liveness_poll.remaining()) => {
                    self.poll_liveness()?;
                }
            }
        }
    }

    /// The 1 Hz data path stats, with quinn's path stats counted since the connection started (Ombra patch P4, A2).
    /// DEBUG, and never in the log files (C5). No addresses.
    fn log_datapath_stats(&self, tick_stats: TickStats) {
        if !tracing::enabled!(target: DATAPATH_STATS_TARGET, tracing::Level::DEBUG) {
            return;
        }
        let max_wg_message = self.wg_sender.max_wg_message_size();
        match &self.wg_sender {
            WgSender::Quic { conn, .. } => {
                let stats = conn.stats();
                tracing::debug!(
                    target: DATAPATH_STATS_TARGET,
                    message_id = "WKqFjXMA",
                    max_udp_payload = stats.path.current_mtu,
                    max_wg_message,
                    ?tick_stats,
                    rtt_ms = stats.path.rtt.as_millis(),
                    cwnd = stats.path.cwnd,
                    lost_packets = stats.path.lost_packets,
                    congestion_events = stats.path.congestion_events,
                    black_holes = stats.path.black_holes_detected,
                    mtu_probes_sent = stats.path.sent_plpmtud_probes,
                    mtu_probes_lost = stats.path.lost_plpmtud_probes,
                    udp_tx_datagrams = stats.udp_tx.datagrams,
                    udp_tx_ios = stats.udp_tx.ios,
                    udp_rx_datagrams = stats.udp_rx.datagrams,
                    udp_rx_ios = stats.udp_rx.ios,
                    acks_tx = stats.frame_tx.acks,
                    acks_rx = stats.frame_rx.acks,
                    datagram_send_buffer_space = conn.datagram_send_buffer_space(),
                    dropped_tx_datagrams = stats.dropped_tx_datagrams,
                    dropped_rx_datagrams = stats.dropped_rx_datagrams,
                );
            }
            WgSender::TcpTls { .. } => tracing::debug!(target: DATAPATH_STATS_TARGET, message_id = "WKqFjXMA", ?tick_stats),
            WgSender::Udp { dropped, .. } => tracing::debug!(
                target: DATAPATH_STATS_TARGET,
                message_id = "WKqFjXMA",
                ?tick_stats,
                udp_tx_dropped = dropped.load(Ordering::Relaxed),
            ),
        }
    }

    pub fn traffic_stats(&self) -> QuicWgTrafficStats {
        self.traffic_stats.snapshot()
    }

    pub fn exit_public_key(&self) -> PublicKey {
        self.exit_public_key
    }

    pub fn client_public_key(&self) -> PublicKey {
        self.client_public_key
    }

    /// The stats of the QUIC connection, for the speed lab (`lab.rs`).
    #[cfg(test)]
    pub(crate) fn quic_stats(&self) -> Option<quinn::ConnectionStats> {
        match &self.wg_sender {
            WgSender::Quic { conn, .. } => Some(conn.stats()),
            WgSender::TcpTls { .. } | WgSender::Udp { .. } => None,
        }
    }

    pub fn transport(&self) -> TransportKind {
        match self.wg_sender {
            WgSender::Quic { .. } => TransportKind::Quic,
            WgSender::TcpTls { .. } => TransportKind::TcpTls,
            WgSender::Udp { .. } => TransportKind::WireguardUdp,
        }
    }
}

/// Speed mode (Ombra patch P5): the socket to the relay port of the API tunnel. A network change replaces it (P4, D2).
struct RelayUdpSocket {
    endpoint: SocketAddrV4,
    socket: watch::Sender<Arc<UdpSocket>>,
}

impl RelayUdpSocket {
    async fn connect(endpoint: SocketAddrV4, network_interface: Option<&NetworkInterface>) -> io::Result<Self> {
        let socket = connected_udp_socket(endpoint, network_interface).await?;
        Ok(Self { endpoint, socket: watch::channel(socket).0 })
    }

    fn current(&self) -> Arc<UdpSocket> {
        self.socket.borrow().clone()
    }

    /// Sends from a new socket on `network_interface`. The relay answers the address that sent last.
    async fn rebind(&self, network_interface: &NetworkInterface) -> io::Result<()> {
        let socket = connected_udp_socket(self.endpoint, Some(network_interface)).await?;
        self.socket.send_replace(socket);
        Ok(())
    }

    /// The next datagram from the relay, from the current socket. The arena is never locked across an await.
    async fn receive(&self, arena: &Mutex<BytesArena>) -> io::Result<Bytes> {
        let mut batch = Vec::with_capacity(1);
        self.receive_batch(arena, &mut batch, 1).await?;
        Ok(batch.pop().expect("receive_batch returns at least one datagram"))
    }

    /// Reads 1 to `max_batch` datagrams from the current socket into `out`. Waits for the first one.
    async fn receive_batch(&self, arena: &Mutex<BytesArena>, out: &mut Vec<Bytes>, max_batch: usize) -> io::Result<()> {
        loop {
            let socket = self.current();
            if try_receive_udp_batch(&socket, arena, out, max_batch)? > 0 {
                return Ok(());
            }
            // A rebind ends the wait: the old socket gets nothing more.
            let mut rebinds = self.socket.subscribe();
            if Arc::ptr_eq(&rebinds.borrow_and_update(), &socket) {
                select! {
                    readable = socket.readable() => readable?,
                    _ = rebinds.changed() => {}
                }
            }
        }
    }
}

/// A UDP socket with the buffers of P4 B6, connected to `endpoint`, so that it receives only the relay's datagrams.
async fn connected_udp_socket(endpoint: SocketAddrV4, network_interface: Option<&NetworkInterface>) -> io::Result<Arc<UdpSocket>> {
    let socket = new_udp(network_interface)?;
    socket.set_nonblocking(true)?;
    let socket = UdpSocket::from_std(socket)?;
    socket.connect(endpoint).await?;
    // tokio sends only after its driver saw the socket writable. Before that, `try_send` would drop the first message.
    socket.writable().await?;
    Ok(Arc::new(socket))
}

/// An ICMP error that the kernel reported for an earlier datagram of a connected UDP socket, such as port unreachable
/// while the relay is not ready for a new tunnel yet. WireGuard ignores these: only the liveness check ends a tunnel.
/// The errnos are the other ICMP errors that Linux reports on a connected UDP socket (`icmp_err_convert`), such as
/// EMSGSIZE for "fragmentation needed"; std has no `ErrorKind` for them.
fn is_udp_path_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused | io::ErrorKind::ConnectionReset | io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable
    ) || error.raw_os_error().is_some_and(|errno| ICMP_ERRNOS.contains(&errno))
}

#[cfg(any(target_os = "android", target_os = "linux"))]
const ICMP_ERRNOS: &[i32] = &[
    libc::EMSGSIZE,
    libc::EHOSTDOWN,
    libc::ENONET,
    libc::ENOPROTOOPT,
    libc::EOPNOTSUPP,
    libc::EPROTO,
];
#[cfg(not(any(target_os = "android", target_os = "linux")))]
const ICMP_ERRNOS: &[i32] = &[];

/// The first WireGuard handshake: `sends` initiations, 100 ms apart. A new initiation replaces the old one after each
/// `sends_per_initiation` sends; the sends in between are copies.
#[derive(Clone, Copy, Debug)]
struct FirstHandshake {
    sends: usize,
    sends_per_initiation: usize,
}

pub struct QuicWgConnHandshaking {
    relay_id: String,
    port: u16,
    transport: Transport,
    mtu_floor: bool,
}

impl QuicWgConnHandshaking {
    pub async fn start_quic(
        relay_id: String,
        quic_endpoint: &RelayEndpoint,
        relay_addr: SocketAddr,
        relay_cert: CertificateDer<'static>,
        relay_sni: &str,
        quic_tuning: QuicTuning,
    ) -> Result<Self, QuicWgConnectError> {
        let port = relay_addr.port();
        tracing::info!(
            message_id = "AYsfThUG",
            port = port,
            relay.id = relay_id,
            ?quic_tuning,
            "starting quic wg relay handshake",
        );
        let quic_config = Self::quic_config(relay_cert, &quic_tuning).map_err(QuicWgConnectError::CryptoConfig)?;
        let connecting = quic_endpoint
            .endpoint
            .connect_with(quic_config.clone(), relay_addr, relay_sni)
            .map_err(QuicWgConnectError::QuicConfig)?;
        let connection = timeout(QUIC_STEP_TIMEOUT, connecting)
            .await
            .map_err(|_| QuicWgConnectError::Timeout("quic connect"))?
            .map_err(io::Error::other)
            .map_err(QuicWgConnectError::TransportConnect)?;
        let connection = RelayConnection::new(connection, quic_tuning, quic_endpoint.clone());
        let (send, recv) = timeout(QUIC_STEP_TIMEOUT, connection.open_bi())
            .await
            .map_err(|_| QuicWgRelayHandshakeError::Timeout("opening control stream"))?
            .map_err(QuicWgRelayHandshakeError::ControlStreamInitError)?;
        let mut this = Self {
            relay_id,
            port,
            transport: Transport::Quic { conn: connection, send, recv },
            mtu_floor: quic_tuning.mtu == MtuPolicy::Floor,
        };
        this.exchange_protocol_identifiers().await?;
        Ok(this)
    }

    pub async fn start_tcp_tls(
        relay_id: String,
        network_interface: Option<&NetworkInterface>,
        relay_addr: SocketAddr,
        relay_cert: CertificateDer<'static>,
        relay_sni: &str,
    ) -> Result<Self, QuicWgConnectError> {
        let tcp_socket = new_nonblocking_tcp(network_interface).map_err(QuicWgConnectError::TransportConnect)?;
        let tcp_stream = timeout(QUIC_STEP_TIMEOUT, tcp_socket.connect(relay_addr))
            .await
            .map_err(|_| QuicWgConnectError::Timeout("tcp connect"))?
            .map_err(QuicWgConnectError::TransportConnect)?;
        if let Err(error) = tcp_stream.set_nodelay(true) {
            tracing::warn!(message_id = "k9KRCm3G", ?error, "failed to set tcp nodelay");
        }
        let tls_connector = Self::tcp_tls_config(relay_cert).map_err(QuicWgConnectError::CryptoConfig)?;
        let server_name = relay_sni
            .to_string()
            .try_into()
            .map_err(Into::into)
            .map_err(QuicWgConnectError::CryptoConfig)?;
        let tls_stream = timeout(QUIC_STEP_TIMEOUT, tls_connector.connect(server_name, tcp_stream))
            .await
            .map_err(|_| QuicWgConnectError::Timeout("tls handshake"))?
            .map_err(QuicWgConnectError::TransportConnect)?;
        let mut this = Self { relay_id, port: relay_addr.port(), transport: Transport::TcpTls(tls_stream), mtu_floor: false };
        this.exchange_protocol_identifiers().await?;
        Ok(this)
    }

    async fn exchange_protocol_identifiers(&mut self) -> Result<(), QuicWgRelayHandshakeError> {
        let inner = self.exchange_protocol_identifiers_no_timeout();
        timeout(QUIC_STEP_TIMEOUT, inner)
            .await
            .map_err(|_| QuicWgRelayHandshakeError::Timeout("exchanging protocol identifiers"))
            .flatten()
    }

    async fn exchange_protocol_identifiers_no_timeout(&mut self) -> Result<(), QuicWgRelayHandshakeError> {
        let mut buffer = PROTOCOL_IDENTIFIER.to_be_bytes();
        match &mut self.transport {
            Transport::Quic { send, recv, .. } => {
                send.write_all(&buffer)
                    .await
                    .map_err(io::Error::other)
                    .map_err(QuicWgRelayHandshakeError::ControlStreamWriteError)?;
                recv.read_exact(&mut buffer)
                    .await
                    .map_err(io::Error::other)
                    .map_err(QuicWgRelayHandshakeError::ProtocolIdentifierReceiveFailed)?;
            }
            Transport::TcpTls(tls_stream) => {
                tls_stream
                    .write_all(&buffer)
                    .await
                    .map_err(QuicWgRelayHandshakeError::ControlStreamWriteError)?;
                tls_stream.flush().await.map_err(QuicWgRelayHandshakeError::ControlStreamWriteError)?;
                tls_stream
                    .read_exact(&mut buffer)
                    .await
                    .map_err(QuicWgRelayHandshakeError::ProtocolIdentifierReceiveFailed)?;
            }
        }
        let relay_protocol_identifier = u128::from_be_bytes(buffer);
        if relay_protocol_identifier != PROTOCOL_IDENTIFIER {
            return Err(QuicWgRelayHandshakeError::UnexpectedProtocolIdentifierReceived(relay_protocol_identifier));
        }
        Ok(())
    }

    /// Whether the QUIC connection keeps a UDP payload size of at least 1350 bytes (Ombra patch P4, B1).
    pub fn mtu_floor(&self) -> bool {
        self.mtu_floor
    }

    /// Whether quinn pads every packet to the MTU (`quicFramePadding`).
    fn pads_to_mtu(&self) -> bool {
        matches!(&self.transport, Transport::Quic { conn, .. } if conn.quic_tuning().frame_padding)
    }

    pub async fn measure_rtt(&mut self) -> Result<Duration, QuicWgConnectError> {
        let mut start_time = Instant::now();
        let mut min_rtt = Duration::MAX;
        for _ in 0..3 {
            self.send_op(RelayOpCode::Ping, &[]).await?;
            self.recv_ok_resp().await?;
            let end_time = Instant::now();
            if let Some(last_rtt) = end_time.checked_duration_since(start_time) {
                min_rtt = min_rtt.min(last_rtt);
            }
            start_time = end_time;
        }
        tracing::info!(
            message_id = "CyF9avyp",
            "relay {} port {} min rtt is {}ms",
            &self.relay_id,
            self.port,
            min_rtt.as_millis()
        );
        Ok(min_rtt)
    }

    async fn authenticate(mut self, token: Uuid) -> Result<Transport, QuicWgConnectError> {
        self.send_op(RelayOpCode::Token, token.as_bytes()).await?;
        self.recv_ok_resp().await?;
        tracing::info!(message_id = "3rOUXFti", "relay confirmed token");
        let Self { transport, .. } = self;
        Ok(transport)
    }

    async fn stop(&mut self) -> Result<(), QuicWgRelayHandshakeError> {
        tracing::info!(message_id = "eTR2QPCB", "sending stop op to relay {} port {}", &self.relay_id, &self.port,);
        self.send_op(RelayOpCode::Stop, &[]).await?;
        self.recv_ok_resp().await?;
        tracing::info!(message_id = "3BwlgMb7", "relay {} port {} confirmed stop", &self.relay_id, self.port);
        Ok(())
    }

    pub async fn abandon(mut self) {
        if let Err(error) = self.stop().await {
            tracing::warn!(message_id = "b0UeytEt", ?error, "error while abandoning handshake")
        } else {
            // Each wait has the step timeout (Ombra patch P35). `stopped` waits until the relay acknowledges, which on a
            // lossy path took up to the 600 s idle timeout and kept the connection and its socket.
            match &mut self.transport {
                Transport::Quic { send, .. } => {
                    _ = send.finish();
                    _ = timeout(QUIC_STEP_TIMEOUT, send.stopped()).await;
                }
                Transport::TcpTls(tls_stream) => {
                    _ = timeout(QUIC_STEP_TIMEOUT, tls_stream.shutdown()).await;
                }
            }
            drop(self);
        }
    }

    /// The ciphers and key exchange groups of the relay link, with QUIC and with TCP/TLS. With the feature `relay-pq`
    /// (Ombra patch P61), the provider of the official client: it offers `X25519MLKEM768` first, and then X25519 for a
    /// relay without it. A recorded handshake can then not be opened later with a quantum computer. Both providers have
    /// the same cipher suites in the same order.
    fn crypto_provider() -> CryptoProvider {
        match cfg!(feature = "relay-pq") {
            true => rustls::crypto::aws_lc_rs::default_provider(),
            false => rustls::crypto::ring::default_provider(),
        }
    }

    fn rustls_config(relay_cert: CertificateDer<'static>) -> Result<rustls::ClientConfig, anyhow::Error> {
        let default_provider = Arc::new(Self::crypto_provider());
        let crypto = rustls::ClientConfig::builder_with_provider(default_provider.clone())
            .with_safe_default_protocol_versions()?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(VerifyVpnServerCert { cert: relay_cert, provider: default_provider }))
            .with_no_client_auth();
        Ok(crypto)
    }

    fn tcp_tls_config(relay_cert: CertificateDer<'static>) -> Result<TlsConnector, anyhow::Error> {
        let mut crypto = Self::rustls_config(relay_cert)?;
        crypto.alpn_protocols = vec![b"h2".to_vec()];
        Ok(TlsConnector::from(Arc::new(crypto)))
    }

    fn quic_config(relay_cert: CertificateDer<'static>, quic_tuning: &QuicTuning) -> Result<ClientConfig, anyhow::Error> {
        let mut crypto = Self::rustls_config(relay_cert)?;
        crypto.alpn_protocols = vec![b"h3".to_vec()];
        let crypto = QuicClientConfig::try_from(crypto)?;
        let mut client_cfg = ClientConfig::new(Arc::new(crypto));
        let mut transport_config = quinn::TransportConfig::default();
        transport_config.max_concurrent_uni_streams(0u8.into());
        transport_config.max_concurrent_bidi_streams(0u8.into());
        transport_config.stream_receive_window(CONTROL_STREAM_WINDOW.into());
        transport_config.receive_window(CONTROL_STREAM_WINDOW.into());
        transport_config.send_window(CONTROL_STREAM_WINDOW.into());
        transport_config.max_idle_timeout(Some(QUIC_IDLE_TIMEOUT.try_into()?));
        // No spin bit: it shows the round-trip time of the tunnel to each observer on the path, for its whole life,
        // and the client has no use for it (Ombra patch P49).
        transport_config.allow_spin(false);
        // Keep BBR. On a slow uplink it keeps the queue in front of the radio short: on mobile data (about 20 Mbit/s up)
        // the ping during an upload was 0.2 to 0.3 s with it and 1.2 to 2.2 s without a congestion controller (device
        // test 2026-11-10). It is quinn's BBR without ProbeRTT (Ombra patch P27, `bbr/mod.rs`). Cubic as the outer
        // controller adds queueing delay and collapses under random loss (docs/research/perf-plan.md 1.7, B4).
        transport_config.congestion_controller_factory(Arc::new(crate::bbr::BbrConfig::default()));
        quic_tuning.apply_to(&mut transport_config);
        client_cfg.transport_config(Arc::new(transport_config));
        Ok(client_cfg)
    }

    async fn recv_ok_resp(&mut self) -> Result<(), QuicWgRelayHandshakeError> {
        let inner = self.recv_ok_resp_no_timeout();
        timeout(QUIC_STEP_TIMEOUT, inner)
            .await
            .map_err(|_| QuicWgRelayHandshakeError::Timeout("awaiting op response"))
            .flatten()
    }

    async fn recv_ok_resp_no_timeout(&mut self) -> Result<(), QuicWgRelayHandshakeError> {
        loop {
            let (message_code, context_id, arg) = match &mut self.transport {
                Transport::Quic { recv, .. } => recv_message(recv).await,
                Transport::TcpTls(tls_stream) => recv_message(tls_stream).await,
            }
            .map_err(QuicWgRelayHandshakeError::ControlStreamMessageReceiveError)?;
            let MessageCode::Response(response_code) = message_code else {
                tracing::warn!(
                    message_id = "xfums1F8",
                    ?message_code,
                    "ignoring unexpected relay initiated message during handshake"
                );
                continue;
            };
            if context_id != MessageContext::MIN_CLIENT_INITIATED {
                tracing::warn!(message_id = "EfCIJy4z", ?context_id, "ignoring response with non-zero context id",);
                continue;
            }
            match response_code {
                RelayResponseCode::Ok => {
                    if !arg.is_empty() {
                        tracing::warn!(message_id = "xd0PY4bH", "ignoring {} additional payload bytes on ok response", arg.len());
                    }
                }
                RelayResponseCode::Error(error_code) => {
                    return Err(QuicWgRelayHandshakeError::ReceivedErrorResponse(RelayErrorResponse::new(
                        error_code, &arg,
                    )));
                }
            }
            break Ok(());
        }
    }

    async fn send_op(&mut self, op: RelayOpCode, arg: &[u8]) -> Result<(), QuicWgRelayHandshakeError> {
        let inner = self.send_op_no_timeout(op, arg);
        timeout(QUIC_STEP_TIMEOUT, inner)
            .await
            .map_err(|_| QuicWgRelayHandshakeError::Timeout("sending op"))
            .flatten()
    }

    async fn send_op_no_timeout(&mut self, op: RelayOpCode, arg: &[u8]) -> Result<(), QuicWgRelayHandshakeError> {
        let op = MessageCode::Op(op);
        let context_id = MessageContext::MIN_CLIENT_INITIATED;
        match &mut self.transport {
            Transport::Quic { send, .. } => send_message(send, op, context_id, arg).await,
            Transport::TcpTls(tls_stream) => send_message(tls_stream, op, context_id, arg).await,
        }
        .map_err(QuicWgRelayHandshakeError::ControlStreamWriteError)
    }

    pub fn transport_kind(self) -> TransportKind {
        match self.transport {
            Transport::Quic { .. } => TransportKind::Quic,
            Transport::TcpTls(..) => TransportKind::TcpTls,
        }
    }
}

enum Transport {
    Quic {
        conn: RelayConnection,
        send: quinn::SendStream,
        recv: quinn::RecvStream,
    },
    TcpTls(TlsStream<TcpStream>),
}

/// How WireGuard messages reach the relay, with what must live as long as the connection.
struct WgTransport {
    sender: WgSender,
    receiver: WgReceiver,
    quic_control_stream: Option<(quinn::SendStream, quinn::RecvStream)>,
    tcp_tls_sender_abort: Option<AbortOnDrop>,
}

impl Transport {
    fn into_wg_transport(self) -> WgTransport {
        let tls_stream = match self {
            Transport::Quic { conn, send, recv } => {
                // Ombra patch P7: also without padding.
                let coalescer = DatagramCoalescer::spawn(quinn::Connection::clone(&conn));
                return WgTransport {
                    sender: WgSender::Quic { conn: conn.clone(), coalescer, _socket_task: conn.connect_socket() },
                    receiver: WgReceiver::Quic(conn),
                    quic_control_stream: Some((send, recv)),
                    tcp_tls_sender_abort: None,
                };
            }
            Transport::TcpTls(tls_stream) => tls_stream,
        };
        let (relay_read, relay_write) = io::split(tls_stream);

        let (traffic_state, traffic_state_watch) = watch::channel(WgTrafficState::default());
        let sender = WgSender::TcpTls { traffic_state: traffic_state.clone() };
        let receiver = WgReceiver::new_tcp_tls(traffic_state.clone(), relay_read);

        let abort_handle = spawn(async move {
            if let Err(error) = write_queued_messages(traffic_state, traffic_state_watch, relay_write).await {
                tracing::error!(message_id = "xKBeN0Jb", ?error, "ending tcp tls relay send loop due to send error");
            }
        })
        .abort_handle()
        .into();

        WgTransport { sender, receiver, quic_control_stream: None, tcp_tls_sender_abort: Some(abort_handle) }
    }
}

enum WgSender {
    Quic {
        conn: RelayConnection,
        /// Small messages share a packet (Ombra patch P4, E1; without padding P7).
        coalescer: DatagramCoalescer,
        /// Connects the UDP socket to the relay (Ombra patch P62).
        _socket_task: Option<AbortOnDrop>,
    },
    TcpTls {
        traffic_state: watch::Sender<WgTrafficState>,
    },
    /// Speed mode (Ombra patch P5).
    Udp {
        relay: Arc<RelayUdpSocket>,
        /// Messages that the socket did not take, since the connection started.
        dropped: AtomicU64,
    },
}

impl WgSender {
    fn max_wg_message_size(&self) -> Option<u16> {
        match self {
            WgSender::Quic { conn, .. } => conn.max_datagram_size().and_then(|s| u16::try_from(s).ok()),
            WgSender::TcpTls { .. } | WgSender::Udp { .. } => None,
        }
    }

    fn send_wg_message(&self, wg_message: Bytes) {
        self.send_wg_messages(once(wg_message), None);
    }

    fn send_wg_messages(&self, wg_messages: impl IntoIterator<Item = Bytes>, max_wg_message_size: Option<u16>) {
        match self {
            WgSender::Quic { coalescer, .. } => coalescer.send(wg_messages, max_wg_message_size),
            WgSender::TcpTls { traffic_state } => {
                traffic_state.send_modify(|traffic_state| {
                    for wg_message in wg_messages {
                        if traffic_state.queued_packets.len() < 1000 {
                            traffic_state.queued_packets.push_back(wg_message);
                        }
                    }
                });
            }
            // Never waits: when the send buffer is full, the message is dropped, as WireGuard does, and the inner TCP
            // sees a loss. An ICMP error of an earlier datagram also drops one message.
            WgSender::Udp { relay, dropped } => {
                let socket = relay.current();
                send_udp_batch(&socket, wg_messages, dropped);
            }
        }
    }
}

enum WgReceiver {
    Quic(RelayConnection),
    TcpTls {
        traffic_state: watch::Sender<WgTrafficState>,
        #[allow(clippy::type_complexity)]
        recv_message_stream: tokio::sync::Mutex<Pin<Box<dyn Stream<Item = Result<(MessageCode, MessageContext, Vec<u8>), io::Error>> + Send>>>,
    },
    /// Speed mode (Ombra patch P5). The datagrams go into the arena, so there is no allocation per message.
    Udp {
        relay: Arc<RelayUdpSocket>,
        arena: Mutex<BytesArena>,
    },
}

impl WgReceiver {
    /// Whether the relay can send a WireGuard message in two fragments.
    fn has_fragments(&self) -> bool {
        match self {
            WgReceiver::Quic(_) | WgReceiver::TcpTls { .. } => true,
            WgReceiver::Udp { .. } => false,
        }
    }

    fn new_tcp_tls(traffic_state: watch::Sender<WgTrafficState>, relay_read: ReadHalf<TlsStream<TcpStream>>) -> Self {
        let recv_message_stream = Box::pin(unfold(relay_read, |mut relay_read| async move {
            let item = recv_message(&mut relay_read).await;
            Some((item, relay_read))
        }));
        Self::TcpTls { traffic_state, recv_message_stream: tokio::sync::Mutex::new(recv_message_stream) }
    }

    async fn receive_wg_message(&self) -> io::Result<Bytes> {
        loop {
            return match self {
                WgReceiver::Quic(conn) => conn.read_datagram().await.map_err(io::Error::other),
                WgReceiver::TcpTls { traffic_state, recv_message_stream } => {
                    let (code, context_id, arg) = recv_message_stream.lock().await.next().await.unwrap()?;
                    let op_code = match code {
                        MessageCode::Op(op_code) => {
                            let queued = traffic_state.send_if_modified(|traffic_state| {
                                let room = traffic_state.queued_oks.len() < MAX_QUEUED_OKS;
                                if room {
                                    traffic_state.queued_oks.push_back(context_id);
                                }
                                room
                            });
                            if !queued {
                                return Err(io::Error::other("the relay does not take the OK responses"));
                            }
                            op_code
                        }
                        MessageCode::Response(RelayResponseCode::Ok) => continue,
                        MessageCode::Response(RelayResponseCode::Error(error_code)) => {
                            return Err(io::Error::other(RelayErrorResponse::new(error_code, &arg)));
                        }
                    };
                    match op_code {
                        RelayOpCode::WireGuard => Ok(arg.into()),
                        op_code => Err(io::Error::other(UnexpectedOpCode(op_code))),
                    }
                }
                WgReceiver::Udp { relay, arena } => relay.receive(arena).await,
            };
        }
    }
    /// Reads 1 to `RX_BATCH_SIZE` WireGuard messages into `out`. Waits for the first one; the others are the messages
    /// that are already there.
    async fn receive_wg_messages(&self, out: &mut Vec<Bytes>) -> io::Result<()> {
        match self {
            WgReceiver::Quic(conn) => {
                let first = conn.read_datagram().await.map_err(io::Error::other)?;
                out.push(first);
                while out.len() < RX_BATCH_SIZE {
                    match conn.read_datagram().now_or_never() {
                        Some(Ok(datagram)) => out.push(datagram),
                        Some(Err(_)) | None => break,
                    }
                }
                Ok(())
            }
            WgReceiver::TcpTls { .. } => {
                out.push(self.receive_wg_message().await?);
                Ok(())
            }
            WgReceiver::Udp { relay, arena } => relay.receive_batch(arena, out, RX_BATCH_SIZE).await,
        }
    }
}

/// Without a fragment buffer every message is whole: a message in the fragment format then fails to decrypt.
///
/// The buffer keeps a fragment until its other half comes, which can be never. A datagram from quinn is a slice of the
/// allocation of its whole receive batch (up to 64 KiB), so a fragment goes into the buffer as a copy (Ombra patch P21).
fn reassemble(fragment_buffer: Option<&mut WgFragmentBuffer>, wg_message: Bytes) -> ReassembleResult {
    match fragment_buffer {
        Some(fragment_buffer) if WgFragmentHeaderData::from_message(&wg_message).is_some() => {
            fragment_buffer.reassemble(Bytes::copy_from_slice(&wg_message))
        }
        _ => ReassembleResult::NotFragmented(wg_message),
    }
}

/// Sends the messages with `sendmmsg`: one syscall for each batch. The send goes to the fd and not through tokio's
/// `try_send`. tokio clears its write readiness after a full send buffer and sets it again only when its I/O driver
/// runs, and until then each `try_send` fails without a syscall.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn send_udp_batch(socket: &UdpSocket, wg_messages: impl IntoIterator<Item = Bytes>, dropped: &AtomicU64) {
    let batch: SmallVec<[Bytes; 64]> = wg_messages.into_iter().collect();
    let mut iovs: SmallVec<[libc::iovec; 64]> = batch
        .iter()
        .map(|message| libc::iovec { iov_base: message.as_ptr().cast_mut().cast(), iov_len: message.len() })
        .collect();
    let mut headers: SmallVec<[libc::mmsghdr; 64]> = iovs
        .iter_mut()
        .map(|iov| {
            // SAFETY: an all-zero `mmsghdr` is valid: no address, no control data.
            let mut header: libc::mmsghdr = unsafe { mem::zeroed() };
            header.msg_hdr.msg_iov = std::ptr::from_mut(iov);
            header.msg_hdr.msg_iovlen = 1;
            header
        })
        .collect();
    let fd = socket.as_raw_fd();
    let mut offset = 0;
    while offset < headers.len() {
        let remaining = headers.len() - offset;
        let count = libc::c_uint::try_from(remaining).unwrap_or(libc::c_uint::MAX);
        // SAFETY: `fd` is an open, connected socket. Each header points to one iovec of `iovs`, and each iovec to one
        // message of `batch`. All three stay alive and do not move until the call returns.
        let sent = unsafe { libc::sendmmsg(fd, headers[offset..].as_mut_ptr(), count, libc::MSG_DONTWAIT) };
        match usize::try_from(sent) {
            Ok(sent) if sent > 0 => offset += sent,
            _ => {
                let error = io::Error::last_os_error();
                if is_udp_path_error(&error) {
                    // The error of an earlier datagram: this message is dropped, the next ones can go.
                    dropped.fetch_add(1, Ordering::Relaxed);
                    offset += 1;
                } else {
                    dropped.fetch_add(usize_into_u64(remaining), Ordering::Relaxed);
                    return;
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn send_udp_batch(socket: &UdpSocket, wg_messages: impl IntoIterator<Item = Bytes>, dropped: &AtomicU64) {
    for wg_message in wg_messages {
        if socket.try_send(&wg_message).is_err() {
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Reads up to `max_batch` datagrams that the socket already has into `out`, with `recvmmsg`. Returns how many.
#[cfg(any(target_os = "android", target_os = "linux"))]
fn try_receive_udp_batch(socket: &UdpSocket, arena: &Mutex<BytesArena>, out: &mut Vec<Bytes>, max_batch: usize) -> io::Result<usize> {
    let fd = socket.as_raw_fd();
    let mut total = 0;
    let mut arena = arena.lock().unwrap();
    while total < max_batch {
        // Only the slots that the chunk still has. A larger request makes a new 64 KiB chunk at each call, also for a
        // call that gets one datagram.
        let slots = match arena.remaining() / UDP_RECEIVE_SPACE {
            0 => UDP_RECVMMSG_BATCH,
            slots => slots,
        };
        let want = (max_batch - total).min(UDP_RECVMMSG_BATCH).min(slots);
        let result = if want == 1 {
            socket.try_recv(arena.space(UDP_RECEIVE_SPACE)).map(|len| {
                out.push(arena.take(len));
                1
            })
        } else {
            let buffer = arena.space(want * UDP_RECEIVE_SPACE).as_mut_ptr();
            let mut iovs = [libc::iovec { iov_base: std::ptr::null_mut(), iov_len: 0 }; UDP_RECVMMSG_BATCH];
            // SAFETY: an all-zero `mmsghdr` is valid: no address, no control data.
            let mut headers = [unsafe { mem::zeroed::<libc::mmsghdr>() }; UDP_RECVMMSG_BATCH];
            for (i, (iov, header)) in iovs.iter_mut().zip(&mut headers).take(want).enumerate() {
                // SAFETY: the space has `want * UDP_RECEIVE_SPACE` bytes, so slot `i` is in it.
                *iov = libc::iovec { iov_base: unsafe { buffer.add(i * UDP_RECEIVE_SPACE) }.cast(), iov_len: UDP_RECEIVE_SPACE };
                header.msg_hdr.msg_iov = std::ptr::from_mut(iov);
                header.msg_hdr.msg_iovlen = 1;
            }
            let count = libc::c_uint::try_from(want).unwrap_or(libc::c_uint::MAX);
            // In `try_io`, so that tokio clears its read readiness when the socket has nothing more.
            socket
                .try_io(tokio::io::Interest::READABLE, || {
                    // SAFETY: `fd` is open. The first `want` headers point to their iovecs, and those to the space, which
                    // does not change until `take` below.
                    let received = unsafe { libc::recvmmsg(fd, headers.as_mut_ptr(), count, libc::MSG_DONTWAIT, std::ptr::null_mut()) };
                    usize::try_from(received).map_err(|_| io::Error::last_os_error())
                })
                .inspect(|&received| {
                    for header in &headers[..received] {
                        let mut datagram = arena.take(UDP_RECEIVE_SPACE);
                        datagram.truncate(usize::try_from(header.msg_len).unwrap_or(0));
                        out.push(datagram);
                    }
                })
        };
        match result {
            Ok(received) => {
                total += received;
                if received < want {
                    break;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if is_udp_path_error(&error) => {
                rate_limited_log!(
                    Duration::from_secs(5),
                    tracing::info!(message_id = "Vr8cKw2N", ?error, "ignoring an ICMP error from the path to the relay")
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

/// Reads up to `max_batch` datagrams that the socket already has into `out`. Returns how many.
#[cfg(not(any(target_os = "android", target_os = "linux")))]
fn try_receive_udp_batch(socket: &UdpSocket, arena: &Mutex<BytesArena>, out: &mut Vec<Bytes>, max_batch: usize) -> io::Result<usize> {
    let mut total = 0usize;
    let mut arena = arena.lock().unwrap();
    while total < max_batch {
        match socket.try_recv(arena.space(UDP_RECEIVE_SPACE)) {
            Ok(len) => {
                out.push(arena.take(len));
                total += 1;
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) if is_udp_path_error(&error) => {
                rate_limited_log!(
                    Duration::from_secs(5),
                    tracing::info!(message_id = "Vr8cKw2N", ?error, "ignoring an ICMP error from the path to the relay")
                );
            }
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

#[derive(Default)]
struct WgTrafficState {
    queued_oks: VecDeque<MessageContext>,
    queued_packets: VecDeque<Bytes>,
}

impl WgTrafficState {
    fn is_empty(&self) -> bool {
        self.queued_oks.is_empty() && self.queued_packets.is_empty()
    }
}

/// Writes the queued OKs and WireGuard messages to the relay, each batch in one buffer with one flush, so that TLS
/// makes few records and TCP few segments (Ombra patch P4, E2). The plaintext byte stream is the same as with one write
/// and flush per message. OKs go first, as upstream.
async fn write_queued_messages(
    traffic_state: watch::Sender<WgTrafficState>,
    mut traffic_state_watch: watch::Receiver<WgTrafficState>,
    mut relay_write: WriteHalf<TlsStream<TcpStream>>,
) -> io::Result<()> {
    let mut queued = WgTrafficState::default();
    let mut buffer = Vec::new();
    loop {
        // Taking the queue is no news for the watch. The emptied queues go back, with their capacity.
        traffic_state.send_if_modified(|traffic_state| {
            mem::swap(traffic_state, &mut queued);
            false
        });
        if queued.is_empty() {
            _ = traffic_state_watch.changed().await;
            continue;
        }
        buffer.clear();
        for context_id in queued.queued_oks.drain(..) {
            encode_message(&mut buffer, MessageCode::Response(RelayResponseCode::Ok), context_id, &[])?;
        }
        for packet in queued.queued_packets.drain(..) {
            encode_message(
                &mut buffer,
                MessageCode::Op(RelayOpCode::WireGuard),
                MessageContext::MIN_CLIENT_INITIATED,
                &packet,
            )?;
        }
        write_and_flush(&mut relay_write, &buffer).await?;
    }
}

#[derive(Debug, Error)]
#[error("message payload length {0} does not fit u32")]
struct PayloadTooLong(usize);

pub(crate) async fn send_message<T: AsyncWrite + Unpin>(
    transport: &mut T,
    code: MessageCode,
    context_id: MessageContext,
    arg: &[u8],
) -> Result<(), io::Error> {
    let mut buffer = Vec::with_capacity(12 + arg.len());
    encode_message(&mut buffer, code, context_id, arg)?;
    write_and_flush(transport, &buffer).await
}

fn encode_message(buffer: &mut Vec<u8>, code: MessageCode, context_id: MessageContext, arg: &[u8]) -> io::Result<()> {
    let payload_length = u32::try_from(4 + arg.len()).map_err(|_| io::Error::other(PayloadTooLong(arg.len())))?;
    buffer.extend_from_slice(&<[u8; 8]>::from(MessageHeader { context_id, payload_length }));
    buffer.extend_from_slice(&code.to_bytes());
    buffer.extend_from_slice(arg);
    Ok(())
}

async fn write_and_flush<T: AsyncWrite + Unpin>(transport: &mut T, bytes: &[u8]) -> io::Result<()> {
    transport.write_all(bytes).await?;
    transport.flush().await
}

async fn recv_skip<T: AsyncRead + Unpin>(transport: &mut T, mut n: usize) -> Result<(), io::Error> {
    let mut buffer = vec![0u8; u16::MAX.into()];
    while n >= buffer.len() {
        transport.read_exact(&mut buffer).await?;
        n -= buffer.len();
    }
    if n > 0 {
        transport.read_exact(&mut buffer[0..n]).await?;
    }
    Ok(())
}

pub(crate) async fn recv_message<T: AsyncRead + Unpin>(transport: &mut T) -> Result<(MessageCode, MessageContext, Vec<u8>), io::Error> {
    loop {
        let header = MessageHeader::from(recv_fixed::<8, _>(transport).await?);
        let len = header.payload_length_usize();
        if len < 4 || len > usize::from(u16::MAX) + 4 {
            tracing::warn!(message_id = "1gPHoHdA", len, "ignoring relay message with payload too small or large");
            recv_skip(transport, len).await?;
            continue;
        }
        let code = recv_fixed::<4, _>(transport).await?;
        let mut arg = vec![0u8; len - 4];
        transport.read_exact(&mut arg).await?;
        let Some(code) = MessageCode::from_bytes(code, header.context_id, true) else {
            // Forward compatibility with future relay protocol changes
            tracing::warn!(message_id = "OK8fVfBL", "ignoring relay message with unknown op code");
            continue;
        };
        return Ok((code, header.context_id, arg));
    }
}

async fn recv_fixed<const N: usize, T: AsyncRead + Unpin>(transport: &mut T) -> Result<[u8; N], io::Error> {
    let mut buf = [0u8; N];
    transport.read_exact(&mut buf[..]).await?;
    Ok(buf)
}

#[derive(Debug)]
struct VerifyVpnServerCert {
    cert: CertificateDer<'static>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for VerifyVpnServerCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match self.cert == *end_entity {
            true => Ok(ServerCertVerified::assertion()),
            false => Err(rustls::Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)),
        }
    }
    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::DEFAULT_RELAY_SNI;
    use crate::net::{new_quic, new_udp};
    use crate::test_relay::{CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP, LossyPath, TestRelay, echo_reply, echo_request};
    use std::collections::BTreeSet;

    async fn start_quic(relay: &TestRelay, addr: SocketAddr, tuning: QuicTuning) -> QuicWgConnHandshaking {
        let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap();
        QuicWgConnHandshaking::start_quic("test".into(), &endpoint, addr, relay.cert.clone(), DEFAULT_RELAY_SNI, tuning)
            .await
            .unwrap()
    }

    /// Ombra patch P34: when the OKs that wait for a blocked writer reach the cap, the receive fails, so the tunnel
    /// connects again.
    #[tokio::test]
    async fn tcp_tls_receive_fails_when_the_ok_queue_is_full() {
        let (traffic_state, _watch) = watch::channel(WgTrafficState::default());
        let op = || Ok((MessageCode::Op(RelayOpCode::WireGuard), MessageContext::MIN_CLIENT_INITIATED, vec![1]));
        let stream = futures::stream::iter(std::iter::repeat_with(op));
        let receiver = WgReceiver::TcpTls { traffic_state, recv_message_stream: tokio::sync::Mutex::new(Box::pin(stream)) };
        for _ in 0..MAX_QUEUED_OKS {
            receiver.receive_wg_message().await.unwrap();
        }
        assert!(receiver.receive_wg_message().await.is_err());
    }

    /// A congestion controller with a fixed window. It keeps the number of bytes that quinn tells it (patch Q4).
    #[derive(Clone, Debug)]
    struct FixedWindow {
        window: u64,
        received: Arc<AtomicU64>,
    }

    impl quinn::congestion::Controller for FixedWindow {
        fn on_received(&mut self, total_bytes: u64) {
            self.received.store(total_bytes, Ordering::Relaxed);
        }

        fn on_congestion_event(&mut self, _now: std::time::Instant, _sent: std::time::Instant, _is_persistent_congestion: bool, _lost_bytes: u64) {}

        fn on_mtu_update(&mut self, _new_mtu: u16) {}

        fn window(&self) -> u64 {
            self.window
        }

        fn clone_box(&self) -> Box<dyn quinn::congestion::Controller> {
            Box::new(self.clone())
        }

        fn initial_window(&self) -> u64 {
            self.window
        }

        fn into_any(self: Box<Self>) -> Box<dyn Any> {
            self
        }
    }

    impl quinn::congestion::ControllerFactory for FixedWindow {
        fn build(self: Arc<Self>, _now: std::time::Instant, _current_mtu: u16) -> Box<dyn quinn::congestion::Controller> {
            Box::new((*self).clone())
        }
    }

    /// A QUIC connection with padding to `addr`, with a congestion window fixed at `window_packets` full-size packets:
    /// quinn alone, without the relay protocol and WireGuard.
    async fn connect_with_fixed_window(
        server: &crate::test_relay::BurstServer,
        addr: SocketAddr,
        window_packets: u64,
    ) -> (quinn::Endpoint, quinn::Connection, Arc<AtomicU64>) {
        let mut transport_config = quinn::TransportConfig::default();
        QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false }.apply_to(&mut transport_config);
        let window = window_packets * u64::from(DEFAULT_UDP_PAYLOAD_SIZE);
        let received = Arc::new(AtomicU64::new(0));
        transport_config.congestion_controller_factory(Arc::new(FixedWindow { window, received: received.clone() }));
        let mut crypto = QuicWgConnHandshaking::rustls_config(server.cert.clone()).unwrap();
        crypto.alpn_protocols = vec![b"h3".to_vec()];
        let mut config = ClientConfig::new(Arc::new(QuicClientConfig::try_from(crypto).unwrap()));
        config.transport_config(Arc::new(transport_config));
        let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap().endpoint;
        let conn = endpoint.connect_with(config, addr, DEFAULT_RELAY_SNI).unwrap().await.unwrap();
        (endpoint, conn, received)
    }

    /// quinn-proto patch Q1 (`rust/quinn-proto`). With padding, quinn pads the packets that hold only an ACK. It counted
    /// them against the congestion window, but such a packet does not cause an ACK: the peer covers it only in the next
    /// ACK that it sends for another reason. After a download, the last of these packets stayed in the window. When
    /// they filled it, quinn sent nothing more, and with no ack-eliciting packet in flight no timer ended the wait:
    /// the tunnel was dead until the liveness check ended it. The window of two packets shows this with the one ACK
    /// that follows each download; a larger window fills in the same way when the ACKs of one round trip of a fast
    /// download do not fit it (seen in `lab/bench.rs`). The test failed before the patch.
    #[tokio::test]
    async fn with_padding_the_acks_of_a_download_do_not_fill_the_congestion_window() {
        let server = crate::test_relay::BurstServer::spawn();
        let (_endpoint, conn, _) = connect_with_fixed_window(&server, server.addr, 2).await;

        // One request, 100 full-size answers: the download of an app that sends nothing in that time.
        conn.send_datagram(Bytes::from_static(&[b'B', 0, 100])).unwrap();
        for _ in 0..100 {
            timeout(Duration::from_secs(5), conn.read_datagram()).await.unwrap().unwrap();
        }
        // The ACK of the last answers is out when quinn's longest ACK delay (25 ms) is over.
        sleep(Duration::from_millis(100)).await;
        conn.send_datagram(Bytes::from_static(b"echo")).unwrap();
        let echo = timeout(Duration::from_secs(5), conn.read_datagram()).await;
        assert_eq!(&echo.expect("the connection sends nothing after the download").unwrap()[..], b"echo");
    }

    /// quinn-proto patch Q3. After some seconds on a dead path, the packets that were sent are still in flight and
    /// fill the congestion window, and the probe timeout doubled for each of them. The PING of a move to a new socket
    /// then waited for the next timeout, some seconds away, so the new path looked dead to the liveness check and the
    /// tunnel connected again. With the patch the PING goes at once. Before the patch the test failed in most runs
    /// (it passed when a timeout was due just after the move).
    #[tokio::test]
    async fn after_a_dead_path_a_move_to_a_new_socket_sends_at_once() {
        let server = crate::test_relay::BurstServer::spawn();
        let (path, open) = LossyPath::with_switch(server.addr);
        let (endpoint, conn, _) = connect_with_fixed_window(&server, path.addr, 4).await;
        conn.send_datagram(Bytes::from_static(b"first")).unwrap();
        timeout(Duration::from_secs(5), conn.read_datagram()).await.unwrap().unwrap();

        // The path dies, as a network that is gone. The packets of the next 4 s fill the window.
        open.store(false, Ordering::Relaxed);
        for _ in 0..8 {
            let _ = conn.send_datagram(Bytes::from_static(b"lost"));
        }
        sleep(Duration::from_secs(4)).await;

        // The path is back, and the client moves to a new socket, as on a new network.
        open.store(true, Ordering::Relaxed);
        endpoint.rebind(new_udp(None).unwrap()).unwrap();
        conn.send_datagram(Bytes::from_static(b"echo")).unwrap();
        let echo = async { while conn.read_datagram().await.unwrap()[..] != b"echo"[..] {} };
        timeout(Duration::from_millis(300), echo)
            .await
            .expect("the first packet on the new socket waited for a probe timeout");
    }

    /// The socket of a QUIC tunnel, after it got its peer.
    #[cfg(all(target_os = "macos", feature = "connected-udp"))]
    async fn connected_socket(conn: &QuicWgConn) -> Arc<crate::relay_socket::RelaySocket> {
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            panic!("no QUIC")
        };
        let connected = async {
            while quic.socket().peer() != Some(quic.remote_address()) {
                sleep(Duration::from_millis(5)).await;
            }
            quic.socket()
        };
        timeout(Duration::from_secs(5), connected).await.expect("the socket has no peer")
    }

    /// Ombra patch P62: the kernel says "queue full" for some of the packets, also in the middle of a transmit and for a
    /// long time, and never tells the end. Each packet arrives, and none arrives two times.
    #[cfg(all(target_os = "macos", feature = "connected-udp"))]
    #[tokio::test]
    async fn a_full_interface_queue_loses_no_packet() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = Arc::new(connect(&relay, relay.addr, tuning).await);
        let socket = connected_socket(&conn).await;
        let sender = QuicWgConnPacketSender::new(Some(&conn));
        let packet = echo_request(0, usize::from(TUNNEL_MTU));
        let before = relay.exit_rx_bytes.load(Ordering::Relaxed);
        let quic_before = conn.quic_stats().unwrap().path.lost_packets;
        for round in 0..100 {
            // 3 good sends, then a full queue: 1 time, or 20 times, which is about 40 ms.
            socket.add_faults([None, None, None]);
            socket.add_faults(vec![Some(libc::ENOBUFS); if round % 50 == 0 { 20 } else { 1 }]);
            for _ in 0..5 {
                wait_for_room(&sender).await;
                sender.send(once(packet.as_slice()));
            }
        }
        let expected = before + 500 * usize_into_u64(packet.len());
        let all = async {
            while relay.exit_rx_bytes.load(Ordering::Relaxed) < expected {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(Duration::from_secs(5), all).await.expect("a packet was lost");
        sleep(Duration::from_millis(50)).await;
        assert_eq!(relay.exit_rx_bytes.load(Ordering::Relaxed), expected);
        assert_eq!(conn.quic_stats().unwrap().path.lost_packets, quic_before);
    }

    /// Ombra patch P62: an error of an ICMP answer, or of a local address that is gone, does not end the connection.
    #[cfg(all(target_os = "macos", feature = "connected-udp"))]
    #[tokio::test]
    async fn socket_errors_do_not_end_the_tunnel() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        let socket = connected_socket(&conn).await;
        // One error for each packet: the second try of the packet works.
        socket.add_faults([Some(libc::ECONNREFUSED), None, Some(libc::EHOSTUNREACH), None]);
        let packets: Vec<Vec<u8>> = (0..10).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..10).collect());
        // The address is gone for some packets.
        socket.add_faults(vec![Some(libc::EADDRNOTAVAIL); 8]);
        conn.send(packets.iter().take(4).map(Vec::as_slice));
        sleep(Duration::from_millis(100)).await;
        let _ = timeout(Duration::from_millis(100), async { while conn.receive().await.is_ok() {} }).await;
        let packets: Vec<Vec<u8>> = (20..30).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (20..30).collect());
    }

    /// Ombra patch P62: the new socket of a move has its peer from the start.
    #[cfg(all(target_os = "macos", feature = "connected-udp"))]
    #[tokio::test]
    async fn the_socket_of_a_move_is_connected() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        let before = connected_socket(&conn).await;
        conn.rebind(&loopback()).await.unwrap();
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            panic!("no QUIC")
        };
        assert!(!Arc::ptr_eq(&before, &quic.socket()));
        assert_eq!(quic.socket().peer(), Some(relay.addr));
        let packets: Vec<Vec<u8>> = (0..10).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..10).collect());
        assert!(stays_alive(&conn).await);
    }

    /// Whether a client of this build connects to a server that knows only the key exchange group `group`.
    async fn connects_with_only(group: &'static dyn rustls::crypto::SupportedKxGroup) -> bool {
        let provider = CryptoProvider { kx_groups: vec![group], ..rustls::crypto::aws_lc_rs::default_provider() };
        let server = crate::test_relay::BurstServer::spawn_with(provider);
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false };
        let config = QuicWgConnHandshaking::quic_config(server.cert.clone(), &tuning).unwrap();
        let endpoint = new_quic(new_udp(None).unwrap(), None, false).unwrap().endpoint;
        let connecting = endpoint.connect_with(config, server.addr, DEFAULT_RELAY_SNI).unwrap();
        timeout(Duration::from_secs(5), connecting).await.expect("no answer").is_ok()
    }

    /// Ombra patch P61.
    #[tokio::test]
    async fn the_relay_handshake_is_post_quantum_only_with_the_feature() {
        use rustls::crypto::aws_lc_rs::kx_group::{X25519, X25519MLKEM768};
        assert_eq!(connects_with_only(X25519MLKEM768).await, cfg!(feature = "relay-pq"));
        assert!(connects_with_only(X25519).await, "a relay without the new group");
    }

    /// Ombra patch P61: another cipher order would make the client look different from the other clients of the relays.
    #[test]
    fn both_crypto_providers_offer_the_same_cipher_suites() {
        let suites = |provider: CryptoProvider| provider.cipher_suites.iter().map(|suite| suite.suite()).collect::<Vec<_>>();
        assert_eq!(
            suites(QuicWgConnHandshaking::crypto_provider()),
            suites(rustls::crypto::ring::default_provider())
        );
    }

    async fn wait_for_room(sender: &QuicWgConnPacketSender) {
        let room = async {
            while sender.room() == 0 {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(Duration::from_secs(5), room).await.expect("the send queue stayed full");
    }

    /// Ombra patch P60: 500 full-size packets are more than two times the send queue. Without the room, quinn dropped
    /// most of them.
    #[tokio::test]
    async fn a_sender_that_waits_for_room_loses_no_packet() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = Arc::new(connect(&relay, relay.addr, tuning).await);
        let sender = QuicWgConnPacketSender::new(Some(&conn));
        let packet = echo_request(0, usize::from(TUNNEL_MTU));
        let bytes = 500 * usize_into_u64(packet.len());
        let before = relay.exit_rx_bytes.load(Ordering::Relaxed);
        for _ in 0..500 {
            wait_for_room(&sender).await;
            sender.send(once(packet.as_slice()));
        }
        let all = async {
            while relay.exit_rx_bytes.load(Ordering::Relaxed) < before + bytes {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(Duration::from_secs(5), all).await.expect("a packet was lost");
    }

    /// Ombra patch P60: a dead path fills the window and then the queue, and the reader waits. The messages of the tunnel
    /// itself do not wait, and the end of the tunnel ends the wait.
    #[tokio::test]
    async fn a_full_send_queue_has_no_room_until_the_path_or_the_tunnel_changes() {
        let relay = TestRelay::spawn();
        let (path, open) = LossyPath::with_switch(relay.addr);
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = Arc::new(connect(&relay, path.addr, tuning).await);
        let sender = QuicWgConnPacketSender::new(Some(&conn));
        let packet = echo_request(0, usize::from(TUNNEL_MTU));
        let fill = async || {
            open.store(false, Ordering::Relaxed);
            let mut sent = 0;
            for _ in 0..50 {
                while sender.room() > 0 {
                    // Much more than the window and the queue: without a limit, the test must fail and not run on.
                    assert!(sent < 5000, "the queue has no limit");
                    sender.send(once(packet.as_slice()));
                    sent += 1;
                }
                sleep(Duration::from_millis(20)).await;
                if sender.room() == 0 {
                    return;
                }
            }
            panic!("the queue did not get full");
        };
        fill().await;
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            panic!("no QUIC")
        };
        let space = quic.datagram_send_buffer_space();
        conn.send_wake_probe(true);
        assert!(quic.datagram_send_buffer_space() < space, "the liveness probe waited");

        open.store(true, Ordering::Relaxed);
        wait_for_room(&sender).await;

        fill().await;
        quic.close(0u32.into(), &[]);
        assert_eq!(sender.room(), usize::MAX);
        drop(conn);
        assert_eq!(sender.room(), usize::MAX);
    }

    /// quinn-proto patch Q4: the limit of the window by delay needs to know that a download runs (Ombra patch P59).
    #[tokio::test]
    async fn the_congestion_controller_gets_the_number_of_received_bytes() {
        let server = crate::test_relay::BurstServer::spawn();
        let (_endpoint, conn, received) = connect_with_fixed_window(&server, server.addr, 100).await;
        conn.send_datagram(Bytes::from_static(&[b'B', 0, 100])).unwrap();
        for _ in 0..100 {
            timeout(Duration::from_secs(5), conn.read_datagram()).await.unwrap().unwrap();
        }
        // The echo comes with the ACK of its request.
        conn.send_datagram(Bytes::from_static(b"echo")).unwrap();
        timeout(Duration::from_secs(5), conn.read_datagram()).await.unwrap().unwrap();
        sleep(Duration::from_millis(100)).await;
        assert!(received.load(Ordering::Relaxed) > 100 * 1200);
    }

    /// Ombra patch P47: after a sleep the 1 Hz tick is late, so each path that uses the WireGuard session runs the
    /// timers first when they are overdue. (The test cannot make a session old: it checks that the timers ran.)
    #[tokio::test]
    async fn overdue_wireguard_timers_run_before_the_session_is_used() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        // As after a sleep: the timers are overdue now.
        let make_overdue = || conn.wg_state.lock().unwrap().wg_timers_overdue_at = WakeInstant::now();
        let ran = || conn.wg_state.lock().unwrap().wg_timers_overdue_at > WakeInstant::now() + Duration::from_secs(1);

        make_overdue();
        conn.send(once(echo_request(1, 100).as_slice()));
        assert!(ran(), "a packet from the TUN");
        make_overdue();
        conn.wake();
        assert!(ran(), "a wake probe");
        make_overdue();
        let _ = conn.poll_liveness();
        assert!(ran(), "a liveness poll");
        make_overdue();
        conn.decapsulate_batch(&mut vec![Bytes::from_static(&[4, 0, 0, 0])], &mut Vec::new());
        assert!(ran(), "a message from the exit");
        // Not overdue: the timers stay with the 1 Hz tick.
        let overdue_at = conn.wg_state.lock().unwrap().wg_timers_overdue_at;
        conn.send(once(echo_request(2, 100).as_slice()));
        assert_eq!(conn.wg_state.lock().unwrap().wg_timers_overdue_at, overdue_at);

        // The timers really run, and their message goes to the relay: with a keepalive period of 1 s, timers that
        // are overdue more than 1 s after the last packet write a keepalive, which is one more QUIC datagram.
        sleep(Duration::from_millis(1100)).await;
        let datagrams_before = conn.quic_stats().unwrap().frame_tx.datagram;
        let sent_before = {
            let mut wg_state = conn.wg_state.lock().unwrap();
            wg_state.wg.set_persistent_keepalive(1);
            wg_state.wg_timers_overdue_at = WakeInstant::now();
            wg_state.wg.stats().1
        };
        conn.decapsulate_batch(&mut vec![Bytes::from_static(&[4, 0, 0, 0])], &mut Vec::new());
        assert_eq!(
            conn.wg_state.lock().unwrap().wg.stats().1 - sent_before,
            32,
            "the timers wrote no keepalive"
        );
        sleep(Duration::from_millis(100)).await;
        assert_eq!(
            conn.quic_stats().unwrap().frame_tx.datagram - datagrams_before,
            1,
            "the keepalive did not go out"
        );
    }

    /// Ombra patch P75: on the phone, the answer of a probe of a tunnel without traffic gets its WireGuard keepalive at
    /// once. WireGuard alone sends it 10 s later, which is one more use of the radio for each probe.
    #[tokio::test]
    async fn the_answer_of_a_probe_of_a_quiet_tunnel_gets_its_keepalive_at_once() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = Arc::new(connect(&relay, relay.addr, tuning).await);
        let receiver = conn.clone();
        let tunnel = tokio::spawn(async move { receiver.forward_to(|batch| batch.clear()).await });
        sleep(Duration::from_millis(300)).await;
        let sent = || conn.wg_state.lock().unwrap().wg.stats().1;
        let probe = usize::from(LIVENESS_MTU) + WG_DATA_MESSAGE_OVERHEAD;
        let keepalive = if crate::MAC_CLIENT { 0 } else { WG_DATA_MESSAGE_OVERHEAD };

        let before = sent();
        conn.send_wake_probe(true);
        crate::test_relay::wait_until("the probe has its answer", || !conn.wg_state.lock().unwrap().liveness_checker.is_waking()).await;
        assert_eq!(sent() - before, probe + keepalive);

        // With user traffic since the probe, the packets of the apps are the answer for WireGuard: no keepalive.
        let before = sent();
        let request = echo_request(7, 100);
        let user_packet = request.len() + WG_DATA_MESSAGE_OVERHEAD;
        {
            let mut wg_state = conn.wg_state.lock().unwrap();
            let mut wg_messages = WgMessages::new();
            let probe = wg_state.liveness_checker.wake();
            wg_state.encapsulate(&probe, None, &mut wg_messages);
            // After the probe, so that the checker takes it as traffic since the probe.
            drop(wg_state);
            conn.send(once(request.as_slice()));
            conn.wg_sender.send_wg_messages(wg_messages, None);
        }
        crate::test_relay::wait_until("the probe has its answer", || !conn.wg_state.lock().unwrap().liveness_checker.is_waking()).await;
        assert_eq!(sent() - before, probe + user_packet);
        tunnel.abort();
    }

    /// Ombra patch P55: a sleep longer than the life of the WireGuard session, and Wi-Fi that comes back some hundred
    /// milliseconds after the wake. The first handshake initiation is lost, and WireGuard sends the next one only after
    /// 5 s, so the liveness check ended the tunnel after 2 s, also when the relay still had the connection.
    #[tokio::test]
    async fn a_tunnel_lives_when_the_network_comes_back_after_the_wake() {
        for dead_ms in [100, 900] {
            let relay = TestRelay::spawn();
            let (path, open) = LossyPath::with_switch(relay.addr);
            let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
            let conn = Arc::new(connect(&relay, path.addr, tuning).await);
            let (packets, mut received) = tokio::sync::mpsc::unbounded_channel();
            let receiver = conn.clone();
            let mut tunnel = tokio::spawn(async move { receiver.forward_to(|batch| batch.drain(..).for_each(|p| drop(packets.send(p)))).await });
            sleep(Duration::from_millis(300)).await;

            // As after the sleep: no session, and no packet from the exit for a long time.
            {
                let mut wg_state = conn.wg_state.lock().unwrap();
                wg_state.wg = Tunn::new(relay.client_secret_key(), relay.exit_public_key, None, None, random(), None).unwrap();
                wg_state.liveness_checker = LivenessChecker::new(LIVENESS_MTU, None, CLIENT_TUNNEL_IP, EXIT_TUNNEL_IP);
            }
            open.store(false, Ordering::Relaxed);
            conn.wake();
            // An app sends as soon as the system is awake.
            conn.send(once(echo_request(1, 100).as_slice()));
            sleep(Duration::from_millis(dead_ms)).await;
            open.store(true, Ordering::Relaxed);
            let opened = Instant::now();
            tokio::select! {
                error = &mut tunnel => panic!("the network came after {dead_ms} ms, and the tunnel ended {:?} later: {error:?}", opened.elapsed()),
                Some(_) = received.recv() => {}
            }
            let elapsed = opened.elapsed();
            assert!(elapsed < Duration::from_millis(600), "{dead_ms} ms: {elapsed:?}");
            tunnel.abort();
        }
    }

    /// The same after a move to a slow network: each answer needs longer than two probes.
    #[tokio::test]
    async fn a_tunnel_without_a_session_lives_after_a_move_to_a_slow_network() {
        let relay = TestRelay::spawn();
        let path = crate::lab::ShapedPath::with_rtt(relay.addr, 10);
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = Arc::new(connect(&relay, path.addr, tuning).await);
        let (packets, mut received) = tokio::sync::mpsc::unbounded_channel();
        let receiver = conn.clone();
        let mut tunnel = tokio::spawn(async move { receiver.forward_to(|batch| batch.drain(..).for_each(|p| drop(packets.send(p)))).await });
        {
            let mut wg_state = conn.wg_state.lock().unwrap();
            wg_state.wg = Tunn::new(relay.client_secret_key(), relay.exit_public_key, None, None, random(), None).unwrap();
            wg_state.last_initiation = None;
        }
        path.set_rtt(700);
        conn.send_wake_probe(true);
        conn.send(once(echo_request(1, 100).as_slice()));
        tokio::select! {
            error = &mut tunnel => panic!("the tunnel ended: {error:?}"),
            answer = timeout(Duration::from_secs(4), received.recv()) => assert!(matches!(answer, Ok(Some(_))), "no answer"),
        }
        tunnel.abort();
    }

    /// Ombra patch P68: after the first look, a tunnel that sends little has the smallest send buffer on Android, and
    /// a new socket gets it again. macOS keeps the buffer of `new_udp`.
    #[cfg(not(all(target_os = "macos", feature = "connected-udp")))]
    #[tokio::test]
    async fn the_send_buffer_of_a_quiet_tunnel_is_small_on_android() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else { unreachable!() };
        let at_start = quic.send_buffer();
        conn.run_wg_timers_tick();
        let quiet = quic.send_buffer();
        match crate::MAC_CLIENT {
            true => assert_eq!(quiet, at_start),
            false => assert!(quiet < at_start / 4, "{quiet} of {at_start}"),
        }
        conn.rebind(&loopback()).await.unwrap();
        assert_eq!(quic.send_buffer(), at_start);
        conn.run_wg_timers_tick();
        assert_eq!(quic.send_buffer(), quiet);
    }

    /// Ombra patch P48: WireGuard never sees an empty message. neptun would take it as the order to send a packet
    /// that waits for a session, into a buffer that can be too small for it, and then it panics.
    #[tokio::test]
    async fn an_empty_wireguard_message_is_dropped() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        let received_before = conn.wg_state.lock().unwrap().tick_stats.wg_rx_count;
        let mut packets = Vec::new();
        conn.decapsulate_batch(&mut vec![Bytes::new()], &mut packets);
        assert!(packets.is_empty());
        assert_eq!(conn.wg_state.lock().unwrap().tick_stats.wg_rx_count, received_before);
    }

    fn quic_connection(handshaking: &QuicWgConnHandshaking) -> &RelayConnection {
        let Transport::Quic { conn, .. } = &handshaking.transport else {
            unreachable!("started a QUIC handshake")
        };
        conn
    }

    /// The largest WireGuard message that the connection can send in one QUIC datagram.
    async fn max_wg_message_size(relay: &TestRelay, addr: SocketAddr, mtu: MtuPolicy) -> u16 {
        let handshaking = start_quic(relay, addr, QuicTuning { frame_padding: false, mtu, ack_frequency: false }).await;
        let conn = quic_connection(&handshaking);
        if mtu == MtuPolicy::Floor {
            assert_eq!(conn.stats().path.current_mtu, DEFAULT_UDP_PAYLOAD_SIZE);
        }
        u16::try_from(conn.max_datagram_size().unwrap()).unwrap()
    }

    #[tokio::test]
    async fn full_size_packet_fits_one_datagram_at_mtu_1350_with_an_8_byte_cid() {
        let relay = TestRelay::spawn();
        // A 1280-byte IP packet plus 32 bytes of WireGuard data message overhead.
        let full_size_message = Bytes::from(vec![0u8; usize::from(TUNNEL_MTU) + 32]);

        let floor = max_wg_message_size(&relay, relay.addr, MtuPolicy::Floor).await;
        assert_eq!(usize::from(floor), full_size_message.len(), "no slack at 1350 bytes with an 8-byte CID");
        let (_, second) = WgMessageFragmenter::default().fragment(full_size_message.clone(), floor);
        assert!(second.is_none());

        // Without the floor on a path below 1350 bytes, the same message is split in two.
        let small_path = LossyPath::small_mtu(relay.addr, 1300);
        let discovered = max_wg_message_size(&relay, small_path.addr, MtuPolicy::Discover).await;
        let (_, second) = WgMessageFragmenter::default().fragment(full_size_message, discovered);
        assert!(second.is_some());
    }

    #[tokio::test]
    async fn ack_frequency_request_reaches_a_quinn_relay() {
        let relay = TestRelay::spawn();
        for ack_frequency in [false, true] {
            let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency };
            let mut handshaking = start_quic(&relay, relay.addr, tuning).await;
            handshaking.measure_rtt().await.unwrap();
            let sent_requests = quic_connection(&handshaking).stats().frame_tx.ack_frequency;
            assert_eq!(sent_requests > 0, ack_frequency);
        }
    }

    async fn connect_over(relay: &TestRelay, handshaking: QuicWgConnHandshaking) -> QuicWgConn {
        let token = Uuid::new_v4();
        QuicWgConn::connect(
            handshaking,
            relay.client_secret_key(),
            relay.exit_public_key,
            CLIENT_TUNNEL_IP,
            EXIT_TUNNEL_IP,
            token,
        )
        .await
        .unwrap()
    }

    async fn connect(relay: &TestRelay, addr: SocketAddr, tuning: QuicTuning) -> QuicWgConn {
        connect_over(relay, start_quic(relay, addr, tuning).await).await
    }

    /// Sends the packets as one batch and returns the sequence numbers of the echo replies.
    async fn round_trip(conn: &QuicWgConn, packets: &[Vec<u8>]) -> BTreeSet<u16> {
        conn.send(packets.iter().map(Vec::as_slice));
        let mut replies = BTreeSet::new();
        while replies.len() < packets.len() {
            let reply = timeout(Duration::from_secs(5), conn.receive()).await.unwrap().unwrap();
            let request = packets.iter().find(|request| echo_reply(request).as_deref() == Some(&reply[..])).unwrap();
            replies.insert(u16::from_be_bytes([request[26], request[27]]));
        }
        replies
    }

    #[tokio::test]
    async fn a_batch_of_full_size_packets_round_trips_unfragmented_with_the_floor() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency: true };
        let conn = connect(&relay, relay.addr, tuning).await;
        let packets: Vec<Vec<u8>> = (0..100).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..100).collect());
        let wg_state = conn.wg_state.lock().unwrap();
        assert_eq!(wg_state.tick_stats.wg_tx_fragmented_count.0, 0);
        assert_eq!(wg_state.tick_stats.wg_rx_fragment_reassembled_count.0, 0);
        assert!(wg_state.fragment_buffer.is_some());
    }

    /// The exit drops copies of an initiation that it already answered, so a lost response needs a new initiation also
    /// in Stealth mode (review 2026-11-30, F4). Before, the 25 copies of one initiation all went unanswered.
    #[tokio::test]
    async fn quic_handshake_survives_a_lost_response() {
        let relay = TestRelay::spawn();
        relay.lose_quic_answers(1);
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false };
        let handshaking = start_quic(&relay, relay.addr, tuning).await;
        let started = Instant::now();
        let conn = connect_over(&relay, handshaking).await;
        assert!(started.elapsed() < Duration::from_millis(2500), "{:?}", started.elapsed());
        let packets = [echo_request(1, usize::from(TUNNEL_MTU))];
        assert_eq!(round_trip(&conn, &packets).await, [1].into());
    }

    /// Ombra patch P46: with padding, small probes have the size of large ones, so there are no large probes.
    #[tokio::test]
    async fn large_probes_only_with_the_floor_and_without_padding() {
        let relay = TestRelay::spawn();
        for (frame_padding, mtu, large_probes) in [
            (false, MtuPolicy::Floor, true),
            (true, MtuPolicy::Floor, false),
            (false, MtuPolicy::Discover, false),
        ] {
            let conn = connect(&relay, relay.addr, QuicTuning { frame_padding, mtu, ack_frequency: false }).await;
            assert_eq!(conn.wg_state.lock().unwrap().liveness_checker.checks_large_probes(), large_probes);
        }
    }

    #[tokio::test]
    async fn tcp_tls_round_trips_a_batch_and_answers_every_relay_op() {
        let relay = TestRelay::spawn();
        let handshaking = QuicWgConnHandshaking::start_tcp_tls("test".into(), None, relay.tcp_tls_addr, relay.cert.clone(), DEFAULT_RELAY_SNI)
            .await
            .unwrap();
        let conn = connect_over(&relay, handshaking).await;
        assert_eq!(conn.transport(), TransportKind::TcpTls);
        let packets: Vec<Vec<u8>> = (0..100).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..100).collect());
        // The exit's handshake response, the first pong and the 100 replies came as relay ops.
        assert!(relay.tcp_tls_oks_for_all_relay_ops().await >= 102);
    }

    #[test]
    fn a_batch_is_the_byte_stream_of_one_message_at_a_time() {
        let wg_message = [7u8; 100];
        let messages = [
            (MessageCode::Response(RelayResponseCode::Ok), MessageContext::MIN_RELAY_INITIATED, &[][..]),
            (
                MessageCode::Op(RelayOpCode::WireGuard),
                MessageContext::MIN_CLIENT_INITIATED,
                &wg_message[..],
            ),
            (
                MessageCode::Op(RelayOpCode::WireGuard),
                MessageContext::MIN_CLIENT_INITIATED,
                &wg_message[..10],
            ),
        ];
        let mut batch = Vec::new();
        let mut one_at_a_time = Vec::new();
        for (code, context_id, arg) in messages {
            encode_message(&mut batch, code, context_id, arg).unwrap();
            // Upstream wrote the header, the code and the argument, each with its own write.
            let payload_length = u32::try_from(4 + arg.len()).unwrap();
            one_at_a_time.extend_from_slice(&<[u8; 8]>::from(MessageHeader { context_id, payload_length }));
            one_at_a_time.extend_from_slice(&code.to_bytes());
            one_at_a_time.extend_from_slice(arg);
        }
        assert_eq!(batch, one_at_a_time);
    }

    #[test]
    fn without_a_fragment_buffer_no_fragment_is_kept() {
        let message = Bytes::from(vec![4u8; usize::from(TUNNEL_MTU) + 32]);
        let (first, second) = WgMessageFragmenter::default().fragment(message.clone(), 1200);
        let mut fragment_buffer = WgFragmentBuffer::new(WG_FRAGMENT_BUFFER_LEN, WG_FRAGMENT_MAX_SIZE);
        assert!(matches!(
            reassemble(Some(&mut fragment_buffer), first.clone()),
            ReassembleResult::UnmatchedFragment { .. }
        ));
        assert!(matches!(
            reassemble(Some(&mut fragment_buffer), second.unwrap()),
            ReassembleResult::Reassembled(whole) if whole == message
        ));
        assert!(matches!(reassemble(None, first.clone()), ReassembleResult::NotFragmented(kept) if kept == first));
    }

    #[test]
    fn a_buffered_fragment_does_not_keep_its_receive_batch() {
        let (first, _) = WgMessageFragmenter::default().fragment(Bytes::from(vec![4u8; usize::from(TUNNEL_MTU) + 32]), 1200);
        // As quinn gives it: a slice of the buffer that holds every datagram of one receive call.
        let batch = Bytes::from([first.as_ref(), &[0u8; 4096]].concat());
        let mut fragment_buffer = WgFragmentBuffer::new(WG_FRAGMENT_BUFFER_LEN, WG_FRAGMENT_MAX_SIZE);
        assert!(matches!(
            reassemble(Some(&mut fragment_buffer), batch.slice(..first.len())),
            ReassembleResult::UnmatchedFragment { .. }
        ));
        assert!(batch.is_unique());
    }

    /// A UDP packet from the client that the test exit drops, so that nothing comes back.
    fn udp_packet(len: usize) -> Vec<u8> {
        let builder = etherparse::PacketBuilder::ipv4(CLIENT_TUNNEL_IP.octets(), EXIT_TUNNEL_IP.octets(), 64).udp(40000, 9);
        let payload = vec![0u8; len - builder.size(0)];
        let mut packet = Vec::new();
        builder.write(&mut packet, &payload).unwrap();
        packet
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_padding_small_packets_that_follow_closely_share_a_full_size_packet() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, relay.addr, tuning).await;
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            unreachable!("connected over QUIC")
        };
        let packet = udp_packet(100);
        sleep(Duration::from_millis(20)).await;
        let before = quic.stats().udp_tx;
        // Separate TUN reads within 2 ms (macOS: 0.5 ms on this short path), like inner TCP ACKs during a download, while
        // the quinn driver runs on the other worker. No sleep between them: on a busy machine a sleep can take longer.
        for _ in 0..5 {
            conn.send(once(packet.as_slice()));
        }
        sleep(Duration::from_millis(20)).await;
        let after = quic.stats().udp_tx;
        // The first one goes at once after the quiet moment, the next four share a packet. On a busy machine the first
        // packet can be built late enough to carry all five.
        let datagrams = after.datagrams - before.datagrams;
        assert!((1..=2).contains(&datagrams), "{datagrams} datagrams");
        assert_eq!(after.bytes - before.bytes, datagrams * u64::from(DEFAULT_UDP_PAYLOAD_SIZE), "padded");
    }

    /// One thread, as on Android: quinn builds the packet after the whole call.
    #[tokio::test]
    async fn after_a_quiet_moment_the_small_packets_of_one_call_share_a_packet_at_once() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, relay.addr, tuning).await;
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            unreachable!("connected over QUIC")
        };
        let packet = udp_packet(100);
        sleep(Duration::from_millis(20)).await;
        let before = quic.stats().udp_tx;
        // One TUN read, like the first packet after a second of silence with its liveness probe.
        conn.send([packet.as_slice(); 3].into_iter());
        sleep(Duration::from_millis(20)).await;
        let after = quic.stats().udp_tx;
        // Before P26 the first one went at once and the next two 2 ms later, in a second packet.
        assert_eq!(after.datagrams - before.datagrams, 1);
        assert_eq!(after.bytes - before.bytes, u64::from(DEFAULT_UDP_PAYLOAD_SIZE), "padded");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_padding_small_packets_that_follow_closely_share_a_packet() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, relay.addr, tuning).await;
        let WgSender::Quic { conn: quic, .. } = &conn.wg_sender else {
            unreachable!("connected over QUIC")
        };
        let packet = udp_packet(100);
        sleep(Duration::from_millis(20)).await;
        let before = quic.stats().udp_tx;
        for _ in 0..5 {
            conn.send(once(packet.as_slice()));
        }
        sleep(Duration::from_millis(20)).await;
        let after = quic.stats().udp_tx;
        // The first one goes at once after the quiet moment, the next four share a packet. On a busy machine the first
        // packet can be built late enough to carry all five.
        let datagrams = after.datagrams - before.datagrams;
        assert!((1..=2).contains(&datagrams), "{datagrams} datagrams");
        assert!(after.bytes - before.bytes < 2 * u64::from(DEFAULT_UDP_PAYLOAD_SIZE), "not padded");
    }

    /// Collects the field names of the data path stats events.
    struct DatapathStatsFields(Arc<Mutex<Vec<&'static str>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for DatapathStatsFields {
        fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
            if event.metadata().target() == DATAPATH_STATS_TARGET {
                self.0.lock().unwrap().extend(event.metadata().fields().iter().map(|field| field.name()));
            }
        }
    }

    #[tokio::test]
    async fn datapath_stats_carry_quinn_path_stats_when_enabled() {
        use tracing_subscriber::layer::SubscriberExt;
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, relay.addr, tuning).await;
        let fields = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(DatapathStatsFields(fields.clone()));
        tracing::subscriber::with_default(subscriber, || conn.log_datapath_stats(TickStats::default()));
        let fields = fields.lock().unwrap();
        for field in [
            "tick_stats",
            "max_udp_payload",
            "rtt_ms",
            "cwnd",
            "black_holes",
            "acks_rx",
            "datagram_send_buffer_space",
        ] {
            assert!(fields.contains(&field), "{field} missing in {fields:?}");
        }
    }

    async fn connect_udp(relay: &TestRelay, endpoint: SocketAddr) -> Result<QuicWgConn, QuicWgConnectError> {
        let SocketAddr::V4(endpoint) = endpoint else {
            unreachable!("the test relay listens on IPv4")
        };
        QuicWgConn::connect_udp(
            endpoint,
            None,
            relay.client_secret_key(),
            relay.exit_public_key,
            CLIENT_TUNNEL_IP,
            EXIT_TUNNEL_IP,
        )
        .await
    }

    #[tokio::test]
    async fn udp_round_trips_a_batch_of_1420_byte_packets_unfragmented() {
        let relay = TestRelay::spawn();
        let conn = connect_udp(&relay, relay.udp_addr).await.unwrap();
        assert_eq!(conn.transport(), TransportKind::WireguardUdp);
        assert_eq!(conn.wg_sender.max_wg_message_size(), None);
        let packets: Vec<Vec<u8>> = (0..100).map(|seq| echo_request(seq, 1420)).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..100).collect());
        assert_eq!(conn.wg_state.lock().unwrap().tick_stats.wg_tx_fragmented_count.0, 0);
        assert!(conn.wg_state.lock().unwrap().fragment_buffer.is_none(), "Speed mode has no fragments");
        let WgSender::Udp { dropped, .. } = &conn.wg_sender else {
            unreachable!("connected over UDP")
        };
        assert_eq!(dropped.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn udp_handshake_without_an_answer_fails_after_about_5_s() {
        let relay = TestRelay::spawn();
        // A closed port: the kernel answers with ICMP port unreachable, which must not end the handshake early.
        let closed = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap().local_addr().unwrap();
        let started = Instant::now();
        let error = connect_udp(&relay, closed).await.err().unwrap();
        let elapsed = started.elapsed();
        assert!(
            matches!(
                error,
                QuicWgConnectError::WireguardHandshake(QuicWgWireguardHandshakeError::RespMessageTimeout)
            ),
            "{error:?}"
        );
        assert!(elapsed >= Duration::from_millis(4500) && elapsed < Duration::from_secs(8), "{elapsed:?}");
    }

    /// The exit drops copies of an initiation that it already answered, so a lost response needs a new initiation.
    #[tokio::test]
    async fn udp_handshake_survives_lost_responses() {
        let relay = TestRelay::spawn();
        let path = LossyPath::losing_first_answers(relay.udp_addr, 2);
        let started = Instant::now();
        let conn = connect_udp(&relay, path.addr).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(3500), "{:?}", started.elapsed());
        let packets = [echo_request(1, 1420)];
        assert_eq!(round_trip(&conn, &packets).await, [1].into());
    }

    /// The socket of a Speed mode connection.
    fn udp_socket(conn: &QuicWgConn) -> Arc<UdpSocket> {
        let WgSender::Udp { relay, .. } = &conn.wg_sender else {
            unreachable!("connected over UDP")
        };
        relay.current()
    }

    fn local_addr(conn: &QuicWgConn) -> SocketAddr {
        match &conn.wg_sender {
            WgSender::Quic { conn, .. } => conn.local_addr(),
            WgSender::Udp { .. } => udp_socket(conn).local_addr().unwrap(),
            WgSender::TcpTls { .. } => unreachable!("connected over UDP"),
        }
    }

    /// The network after a change: the loopback interface of macOS, where the sockets are bound to the interface.
    fn loopback() -> NetworkInterface {
        NetworkInterface {
            name: "lo0".into(),
            index: crate::positive_u31::PositiveU31::try_from(1).unwrap(),
            network_handle: 0,
            mtu_hint: None,
        }
    }

    /// Receives for the time of the check after a move. A tunnel whose probes got no answer would be dead by then.
    async fn stays_alive(conn: &QuicWgConn) -> bool {
        timeout(DEAD_AFTER_A_MOVE, conn.receive()).await.is_err()
    }

    /// The time of the check after a move, and the time until its first poll in `receive`, which can be 1 s.
    const DEAD_AFTER_A_MOVE: Duration = Duration::from_millis(if crate::MAC_CLIENT { 3500 } else { 4500 });

    /// Receives until the liveness check fails, and returns how long that took.
    async fn time_until_dead(conn: &QuicWgConn) -> Duration {
        let started = Instant::now();
        let error = timeout(Duration::from_secs(10), conn.receive()).await.unwrap().unwrap_err();
        assert!(matches!(error, QuicWgReceiveError::TunnelDead), "{error:?}");
        started.elapsed()
    }

    /// Ombra patch P4 (D1): after a network change the QUIC tunnel goes on from a new socket, on the same connection.
    #[tokio::test]
    async fn quic_tunnel_moves_to_a_new_socket() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, relay.addr, tuning).await;
        assert_eq!(conn.mtu_choices(), Some(MtuChoices { floor: true, small_udp_payload: false }));
        let before = local_addr(&conn);
        conn.rebind(&loopback()).await.unwrap();
        assert_ne!(local_addr(&conn), before);
        let packets: Vec<Vec<u8>> = (0..10).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..10).collect());
        assert!(stays_alive(&conn).await);
    }

    /// Ombra patch P74: a tunnel works from a socket with a fixed local address, as Ombra Mac has it, and it moves to a
    /// new socket. The loopback interface has no route to the internet, so its socket of a move has no fixed address.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_tunnel_works_from_a_socket_with_a_fixed_address_and_moves_to_a_new_one() {
        let relay = TestRelay::spawn();
        let tuning = QuicTuning { frame_padding: true, mtu: MtuPolicy::Floor, ack_frequency: false };
        let socket = crate::net::new_udp_at(Some(&loopback()), std::net::Ipv4Addr::LOCALHOST).unwrap();
        let endpoint = new_quic(socket, None, false).unwrap();
        let handshaking = QuicWgConnHandshaking::start_quic("test".into(), &endpoint, relay.addr, relay.cert.clone(), DEFAULT_RELAY_SNI, tuning)
            .await
            .unwrap();
        let conn = connect_over(&relay, handshaking).await;
        let before = local_addr(&conn);
        assert!(before.ip().is_loopback());
        let packets: Vec<Vec<u8>> = (0..10).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..10).collect());
        conn.rebind(&loopback()).await.unwrap();
        assert_ne!(local_addr(&conn), before);
        assert_eq!(round_trip(&conn, &packets).await, (0..10).collect());
        assert!(stays_alive(&conn).await);
    }

    /// Ombra patch P4 (D1): when the relay ignores the new address, the tunnel is dead in about 2 s (Android: 3 s, P67),
    /// so the tunnel loop connects again.
    #[tokio::test]
    async fn quic_tunnel_is_dead_soon_when_the_relay_ignores_the_new_socket() {
        let relay = TestRelay::spawn();
        let path = LossyPath::first_client_only(relay.addr);
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Floor, ack_frequency: false };
        let conn = connect(&relay, path.addr, tuning).await;
        conn.rebind(&loopback()).await.unwrap();
        let elapsed = time_until_dead(&conn).await;
        assert!(elapsed < DEAD_AFTER_A_MOVE, "{elapsed:?}");
    }

    /// Ombra patch P4 (D2): after a network change the Speed mode tunnel goes on from a new socket, with the same
    /// WireGuard session.
    #[tokio::test]
    async fn udp_tunnel_moves_to_a_new_socket() {
        let relay = TestRelay::spawn();
        let conn = connect_udp(&relay, relay.udp_addr).await.unwrap();
        assert_eq!(conn.mtu_choices(), None);
        let before = local_addr(&conn);
        conn.rebind(&loopback()).await.unwrap();
        assert_ne!(local_addr(&conn), before);
        let packets = [echo_request(1, 1420)];
        assert_eq!(round_trip(&conn, &packets).await, [1].into());
        assert!(stays_alive(&conn).await);
    }

    /// Ombra patch P4 (D2): when the relay ignores the new address, the tunnel is dead in about 2 s (Android: 3 s, P67),
    /// and the tunnel loop makes a new API tunnel.
    #[tokio::test]
    async fn udp_tunnel_is_dead_soon_when_the_relay_ignores_the_new_socket() {
        let relay = TestRelay::spawn();
        let path = LossyPath::client_from_wireguard_handshake(relay.udp_addr);
        let conn = connect_udp(&relay, path.addr).await.unwrap();
        conn.rebind(&loopback()).await.unwrap();
        let elapsed = time_until_dead(&conn).await;
        assert!(elapsed < DEAD_AFTER_A_MOVE, "{elapsed:?}");
    }

    /// Records whether the socket was already closed when it was dropped.
    struct SocketClosedCheck(std::sync::Weak<UdpSocket>, Arc<std::sync::atomic::AtomicBool>);

    impl Drop for SocketClosedCheck {
        fn drop(&mut self) {
            self.1.store(self.0.upgrade().is_none(), Ordering::Relaxed);
        }
    }

    #[tokio::test]
    async fn close_guard_drops_after_the_udp_socket_closed() {
        let relay = TestRelay::spawn();
        let conn = connect_udp(&relay, relay.udp_addr).await.unwrap();
        let socket = Arc::downgrade(&udp_socket(&conn));
        let socket_closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let conn = conn.with_close_guard(SocketClosedCheck(socket, socket_closed.clone()));
        drop(conn);
        assert!(socket_closed.load(Ordering::Relaxed));
    }

    #[tokio::test]
    async fn fragmented_packets_round_trip_on_a_small_path() {
        let relay = TestRelay::spawn();
        let small_path = LossyPath::small_mtu(relay.addr, 1300);
        let tuning = QuicTuning { frame_padding: false, mtu: MtuPolicy::Discover, ack_frequency: false };
        let conn = connect(&relay, small_path.addr, tuning).await;
        let packets: Vec<Vec<u8>> = (0..20).map(|seq| echo_request(seq, usize::from(TUNNEL_MTU))).collect();
        assert_eq!(round_trip(&conn, &packets).await, (0..20).collect());
        assert!(conn.wg_state.lock().unwrap().tick_stats.wg_tx_fragmented_count.0 > 0);
    }
}
