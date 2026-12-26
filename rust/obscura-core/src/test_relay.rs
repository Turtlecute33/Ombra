//! Test stand-ins for an entry relay on the loopback interface: a QUIC and a TCP/TLS server that speak the relay
//! control protocol (they echo the protocol identifier and answer every op with OK) and a plain UDP port (the Speed
//! mode), with a WireGuard exit behind them that answers pings, and a UDP path that drops datagrams. Also a
//! stand-in for the tunnel commands of the API, and a logged-in client state that uses both.

use crate::client_state::{ClientState, ClientStateHandle};
use crate::config::cached::{ConfigCached, Version};
use crate::exit_selection::ExitSelector;
use crate::hosting::HostingRules;
use crate::manager::{TunnelArgs, TunnelMode};
use crate::quicwg::{DEFAULT_UDP_PAYLOAD_SIZE, QUIC_IDLE_TIMEOUT, recv_message, send_message};
use crate::relay_selection::RelaySelector;
use crate::tokio::AbortOnDrop;
use crate::wg_key_store::WgKeyStore;
use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use bytes::Bytes;
use etherparse::{IcmpEchoHeader, Icmpv4Type, PacketBuilder, SlicedPacket, TransportSlice};
use ipnetwork::IpNetwork;
use obscuravpn_api::cmd::ExitList;
use obscuravpn_api::relay_protocol::{MessageCode, MessageContext, MessageHeader, RelayOpCode, RelayResponseCode};
use obscuravpn_api::types::{
    AccountId, AuthToken, CityCode, CountryCode, ObfuscatedTunnelConfig, OneExit, OneRelay, OneTunnel, TunnelConfig, TunnelStatus, WgClientConfig,
    WgPubkey, WgServerConfig,
};
use obscuravpn_api::wg_fragment::merge::{ReassembleResult, WgFragmentBuffer};
use obscuravpn_api::wg_fragment::split::WgMessageFragmenter;
use quinn::crypto::rustls::QuicServerConfig;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use quinn::{ConnectionId, ConnectionIdGenerator, EndpointConfig, rustls};
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::io;
use std::iter::once;
use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::select;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;

pub const CLIENT_TUNNEL_IP: Ipv4Addr = Ipv4Addr::new(10, 75, 0, 2);
pub const EXIT_TUNNEL_IP: Ipv4Addr = Ipv4Addr::new(10, 64, 0, 1);

pub struct TestRelay {
    pub addr: SocketAddr,
    pub tcp_tls_addr: SocketAddr,
    /// The relay port of a Speed mode tunnel (Ombra patch P5).
    pub udp_addr: SocketAddr,
    pub cert: CertificateDer<'static>,
    client_secret_key: [u8; 32],
    pub exit_public_key: PublicKey,
    tcp_tls_counts: Arc<TcpTlsCounts>,
    /// The next answers of the QUIC exit that the path loses.
    lost_quic_answers: Arc<AtomicUsize>,
    /// The bytes of the IP packets that the QUIC exit got from the client.
    pub exit_rx_bytes: Arc<AtomicU64>,
    _servers: [AbortOnDrop; 3],
}

/// The relay ops that the TCP/TLS server sent, and the OKs that the client answered them with.
#[derive(Default)]
struct TcpTlsCounts {
    relay_ops: AtomicUsize,
    oks: AtomicUsize,
}

impl TestRelay {
    /// Uses 8-byte connection IDs, the length that the byte budget of `DEFAULT_UDP_PAYLOAD_SIZE` assumes.
    pub fn spawn() -> Self {
        Self::spawn_for_client(rand::random())
    }

    /// A relay whose exit accepts only the client with this WireGuard secret key.
    pub fn spawn_for_client(client_secret_key: [u8; 32]) -> Self {
        let client_public_key = PublicKey::from(&StaticSecret::from(client_secret_key));
        let exit_secret_key: [u8; 32] = rand::random();
        let exit_public_key = PublicKey::from(&StaticSecret::from(exit_secret_key));
        let (cert, key) = self_signed_certificate();
        let tls = |alpn: &[u8]| {
            let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_protocol_versions(&[&rustls::version::TLS13])
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(vec![cert.clone()], key.clone_key())
                .unwrap();
            tls.alpn_protocols = vec![alpn.to_vec()];
            tls
        };
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls(b"h3")).unwrap()));
        // Full-size answers of the exit fit one datagram from the start, as they do from a relay.
        let mut transport_config = quinn::TransportConfig::default();
        transport_config.initial_mtu(DEFAULT_UDP_PAYLOAD_SIZE);
        // The congestion control of the real relay is not known. `LAB_RELAY_BBR=1` gives the test relay quinn's BBR in
        // place of quinn's default (Cubic), to see that a result does not depend on the default.
        if std::env::var("LAB_RELAY_BBR").is_ok_and(|value| value == "1") {
            transport_config.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
        }
        // As the client: quinn's default of 30 s ends an idle tunnel before its idle probe (55 s).
        transport_config.max_idle_timeout(Some(QUIC_IDLE_TIMEOUT.try_into().unwrap()));
        server_config.transport_config(Arc::new(transport_config));
        let mut endpoint_config = EndpointConfig::default();
        endpoint_config.cid_generator(|| Box::new(EightByteConnectionIds));
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = quinn::Endpoint::new(endpoint_config, Some(server_config), socket, quinn::default_runtime().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let new_exit = move || Tunn::new(StaticSecret::from(exit_secret_key), client_public_key, None, None, rand::random(), None).unwrap();
        let lost_quic_answers = Arc::new(AtomicUsize::new(0));
        let lost = lost_quic_answers.clone();
        let exit_rx_bytes = Arc::new(AtomicU64::new(0));
        let received = exit_rx_bytes.clone();
        let quic_server = AbortOnDrop::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                let (exit, lost, received) = (new_exit(), lost.clone(), received.clone());
                tokio::spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    tokio::spawn(serve_exit(connection.clone(), exit, lost, received));
                    let _ = serve_control_stream(&connection).await;
                    connection.closed().await;
                });
            }
        });
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let tcp_tls_addr = listener.local_addr().unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(tls(b"h2")));
        let tcp_tls_counts = Arc::new(TcpTlsCounts::default());
        let counts = tcp_tls_counts.clone();
        let tcp_tls_server = AbortOnDrop::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, exit, counts) = (acceptor.clone(), new_exit(), counts.clone());
                tokio::spawn(async move {
                    let Ok(stream) = acceptor.accept(stream).await else { return };
                    let _ = serve_tcp_tls(stream, exit, &counts).await;
                });
            }
        });
        let udp_socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        udp_socket.set_nonblocking(true).unwrap();
        let udp_socket = UdpSocket::from_std(udp_socket).unwrap();
        let udp_addr = udp_socket.local_addr().unwrap();
        let udp_server = AbortOnDrop::spawn(serve_udp_exit(udp_socket, new_exit()));
        Self {
            addr,
            tcp_tls_addr,
            udp_addr,
            cert,
            client_secret_key,
            exit_public_key,
            tcp_tls_counts,
            lost_quic_answers,
            exit_rx_bytes,
            _servers: [quic_server, tcp_tls_server, udp_server],
        }
    }

    /// The QUIC exit's next `count` answers get lost on the way to the client, as datagrams on a lossy path.
    pub fn lose_quic_answers(&self, count: usize) {
        self.lost_quic_answers.store(count, Ordering::Relaxed);
    }

    /// Waits until the client answered every relay op of the TCP/TLS server with OK, and returns their number.
    pub async fn tcp_tls_oks_for_all_relay_ops(&self) -> usize {
        for _ in 0..100 {
            let relay_ops = self.tcp_tls_counts.relay_ops.load(Ordering::Relaxed);
            if self.tcp_tls_counts.oks.load(Ordering::Relaxed) == relay_ops {
                return relay_ops;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the client did not answer every relay op with OK")
    }

    pub fn client_secret_key(&self) -> StaticSecret {
        StaticSecret::from(self.client_secret_key)
    }

    /// The relay as the API lists it, reached at `addr` (the relay itself or a path to it).
    pub fn listing(&self, addr: SocketAddr) -> OneRelay {
        OneRelay {
            id: format!("test-relay-{}", addr.port()),
            city_code: CityCode { country_code: CountryCode("DE".into()), city_code: "fra".into() },
            city_name: "Frankfurt".into(),
            preferred_exits: Vec::new(),
            ip_v4: Ipv4Addr::LOCALHOST,
            ports: vec![addr.port()],
            tls_cert: self.cert.to_vec(),
        }
    }
}

async fn serve_control_stream(connection: &quinn::Connection) -> io::Result<()> {
    let (mut send, mut recv) = connection.accept_bi().await.map_err(io::Error::other)?;
    let mut protocol_identifier = [0u8; 16];
    recv.read_exact(&mut protocol_identifier).await.map_err(io::Error::other)?;
    send.write_all(&protocol_identifier).await.map_err(io::Error::other)?;
    loop {
        // `recv_message` reads as the client, so a client op arrives as a response code: only the context matters.
        let (_code, context_id, _arg) = recv_message(&mut recv).await?;
        if context_id.client_initiated() {
            send_message(&mut send, MessageCode::Response(RelayResponseCode::Ok), context_id, &[]).await?;
        }
    }
}

/// The exit behind the QUIC server. It drops the first `lost` answers. As a relay, it splits an answer that does not fit
/// one datagram, for example after quinn lowered the MTU on loss.
async fn serve_exit(connection: quinn::Connection, mut exit: Tunn, lost: Arc<AtomicUsize>, received: Arc<AtomicU64>) {
    let mut fragments = WgFragmentBuffer::new(NonZeroU32::new(1000).unwrap(), 1540);
    let mut fragmenter = WgMessageFragmenter::default();
    let mut buffers = ExitBuffers::default();
    while let Ok(datagram) = connection.read_datagram().await {
        let wg_message = match fragments.reassemble(datagram) {
            ReassembleResult::NotFragmented(wg_message) | ReassembleResult::Reassembled(wg_message) => wg_message,
            ReassembleResult::UnmatchedFragment { .. } => continue,
        };
        let answers = exit_answers(&mut exit, &wg_message, &mut buffers);
        received.store(buffers.ip_rx_bytes, Ordering::Relaxed);
        for answer in answers {
            if lost.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)).is_err() {
                let max_size = connection
                    .max_datagram_size()
                    .and_then(|size| u16::try_from(size).ok())
                    .unwrap_or(u16::MAX);
                let (first, second) = fragmenter.fragment(answer, max_size);
                for datagram in once(first).chain(second) {
                    let _ = connection.send_datagram(datagram);
                }
            }
        }
    }
}

/// The exit behind the relay port of a Speed mode tunnel. It answers the address that sent last, as a relay that
/// follows a roaming client.
async fn serve_udp_exit(socket: UdpSocket, mut exit: Tunn) {
    let mut buffer = vec![0u8; usize::from(u16::MAX)];
    let mut buffers = ExitBuffers::default();
    while let Ok((len, from)) = socket.recv_from(&mut buffer).await {
        for answer in exit_answers(&mut exit, &buffer[..len], &mut buffers) {
            let _ = socket.send_to(&answer, from).await;
        }
    }
}

/// The TCP/TLS server: answers client ops with OK, gives WireGuard messages to the exit and sends its answers as relay
/// ops, which the client answers with OK.
async fn serve_tcp_tls(stream: tokio_rustls::server::TlsStream<TcpStream>, mut exit: Tunn, counts: &TcpTlsCounts) -> io::Result<()> {
    let (mut read, mut write) = tokio::io::split(stream);
    let mut protocol_identifier = [0u8; 16];
    read.read_exact(&mut protocol_identifier).await?;
    write.write_all(&protocol_identifier).await?;
    write.flush().await?;
    let mut buffers = ExitBuffers::default();
    loop {
        let (code, context_id, arg) = recv_client_message(&mut read).await?;
        if context_id.relay_initiated() {
            if RelayResponseCode::from_bytes(code).is_ok() {
                counts.oks.fetch_add(1, Ordering::Relaxed);
            }
        } else if let Some(RelayOpCode::WireGuard) = RelayOpCode::from_bytes(code) {
            for answer in exit_answers(&mut exit, &arg, &mut buffers) {
                counts.relay_ops.fetch_add(1, Ordering::Relaxed);
                send_message(
                    &mut write,
                    MessageCode::Op(RelayOpCode::WireGuard),
                    MessageContext::MIN_RELAY_INITIATED,
                    &answer,
                )
                .await?;
            }
        } else {
            send_message(&mut write, MessageCode::Response(RelayResponseCode::Ok), context_id, &[]).await?;
        }
    }
}

/// One message from the client, read as the relay does: code, context and argument.
async fn recv_client_message(read: &mut (impl AsyncRead + Unpin)) -> io::Result<([u8; 4], MessageContext, Vec<u8>)> {
    let mut header = [0u8; 8];
    read.read_exact(&mut header).await?;
    let header = MessageHeader::from(header);
    let mut code = [0u8; 4];
    read.read_exact(&mut code).await?;
    let mut arg = vec![0u8; header.payload_length_usize() - code.len()];
    read.read_exact(&mut arg).await?;
    Ok((code, header.context_id, arg))
}

/// The work buffers of one exit, and the bytes of the IP packets that it got. One allocation for the life of the exit:
/// a new buffer of 64 KiB for each message made the exit slower than the client that the labs measure.
struct ExitBuffers {
    message: Vec<u8>,
    reply: Vec<u8>,
    ip_rx_bytes: u64,
}

impl Default for ExitBuffers {
    fn default() -> Self {
        Self { message: vec![0u8; usize::from(u16::MAX)], reply: vec![0u8; usize::from(u16::MAX)], ip_rx_bytes: 0 }
    }
}

/// The WireGuard messages with which the exit answers `wg_message`: handshake messages and the replies to pings. Other
/// packets are dropped.
fn exit_answers(exit: &mut Tunn, wg_message: &[u8], buffers: &mut ExitBuffers) -> Vec<Bytes> {
    let ExitBuffers { message, reply, ip_rx_bytes } = buffers;
    // As the timer tick of a real peer: among other things, it resets the handshake rate limit once per second.
    let _ = exit.update_timers(message);
    let mut answers = Vec::new();
    let mut input = wg_message;
    loop {
        match exit.decapsulate(None, input, message) {
            TunnResult::WriteToNetwork(answer) => {
                answers.push(Bytes::copy_from_slice(answer));
                input = &[];
            }
            TunnResult::WriteToTunnelV4(packet, _) => {
                *ip_rx_bytes += u64::try_from(packet.len()).unwrap();
                for echo in echo_replies(packet) {
                    if let TunnResult::WriteToNetwork(wg_reply) = exit.encapsulate(&echo, reply) {
                        answers.push(Bytes::copy_from_slice(wg_reply));
                    }
                }
                return answers;
            }
            _ => return answers,
        }
    }
}

/// An ICMP echo request of `size` bytes from the client to the exit.
pub fn echo_request(seq: u16, size: usize) -> Vec<u8> {
    let builder = PacketBuilder::ipv4(CLIENT_TUNNEL_IP.octets(), EXIT_TUNNEL_IP.octets(), 64).icmpv4_echo_request(7, seq);
    let payload = vec![u8::try_from(seq % 256).unwrap(); size - builder.size(0)];
    let mut packet = Vec::new();
    builder.write(&mut packet, &payload).unwrap();
    packet
}

/// The payload start of an echo request whose reply is 1280 bytes: a download in the speed lab (`lab.rs`).
pub const DOWNLOAD_MARKER: &[u8] = b"DOWNLOAD";
/// The payload start of an echo request whose reply has no payload, as the ACK of a TCP upload (`lab.rs`).
pub const UPLOAD_MARKER: &[u8] = b"UPLOAD";
/// The payload start of an echo request with many replies of 1280 bytes, each with the next sequence number. The two
/// bytes after the marker are the number of replies: 2 is a download with one TCP ACK for two segments
/// (`lab/bench.rs`), a large number is a stream that needs no packet from the client (`lab.rs`).
pub const BURST_MARKER: &[u8] = b"BURST";
/// The payload start of an echo request with no reply: the first of two upload segments that share one TCP ACK
/// (`lab/bench.rs`).
pub const SILENT_MARKER: &[u8] = b"SILENT";

/// The answer to an ICMP echo request, or `None` for other packets. The reply has the payload of the request, except for
/// the requests with a marker.
pub fn echo_reply(request: &[u8]) -> Option<Vec<u8>> {
    echo_replies(request).into_iter().next()
}

/// The answers to an ICMP echo request: one reply with the payload of the request, or what the marker at the start of
/// the payload asks for. No answer for other packets.
pub fn echo_replies(request: &[u8]) -> Vec<Vec<u8>> {
    const FULL_SIZE: &[u8] = &[0u8; 1280 - 28];
    let Ok(ip) = SlicedPacket::from_ip(request) else { return Vec::new() };
    let (Some(etherparse::NetSlice::Ipv4(ipv4)), Some(TransportSlice::Icmpv4(icmp))) = (ip.net, ip.transport) else {
        return Vec::new();
    };
    let Icmpv4Type::EchoRequest(IcmpEchoHeader { id, seq }) = icmp.icmp_type() else {
        return Vec::new();
    };
    let (count, payload) = match icmp.payload() {
        payload if payload.starts_with(SILENT_MARKER) => (0, FULL_SIZE),
        [b'B', b'U', b'R', b'S', b'T', high, low, ..] => (u16::from_be_bytes([*high, *low]), FULL_SIZE),
        payload if payload.starts_with(DOWNLOAD_MARKER) => (1, FULL_SIZE),
        payload if payload.starts_with(UPLOAD_MARKER) => (1, &[][..]),
        payload => (1, payload),
    };
    let header = ipv4.header();
    let reply = |nth: u16| {
        let mut reply = Vec::new();
        PacketBuilder::ipv4(header.destination(), header.source(), 64)
            .icmpv4_echo_reply(id, seq.wrapping_add(nth))
            .write(&mut reply, payload)
            .ok()?;
        Some(reply)
    };
    (0..count).filter_map(reply).collect()
}

/// A QUIC server without the relay protocol, to test quinn alone. A datagram that starts with `B` and a big-endian
/// `u16` gets that number of 1200-byte datagrams as its answer; each other datagram comes back as it is.
pub struct BurstServer {
    pub addr: SocketAddr,
    pub cert: CertificateDer<'static>,
    _server: AbortOnDrop,
}

impl BurstServer {
    pub fn spawn() -> Self {
        Self::spawn_with(rustls::crypto::ring::default_provider())
    }

    /// With the key exchange groups of `provider`.
    pub fn spawn_with(provider: rustls::crypto::CryptoProvider) -> Self {
        let (cert, key) = self_signed_certificate();
        let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.clone()], key)
            .unwrap();
        tls.alpn_protocols = vec![b"h3".to_vec()];
        let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
        let mut transport_config = quinn::TransportConfig::default();
        transport_config.initial_mtu(DEFAULT_UDP_PAYLOAD_SIZE);
        server_config.transport_config(Arc::new(transport_config));
        let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let endpoint = quinn::Endpoint::new(EndpointConfig::default(), Some(server_config), socket, quinn::default_runtime().unwrap()).unwrap();
        let addr = endpoint.local_addr().unwrap();
        let server = AbortOnDrop::spawn(async move {
            while let Some(incoming) = endpoint.accept().await {
                tokio::spawn(async move {
                    let Ok(connection) = incoming.await else { return };
                    while let Ok(datagram) = connection.read_datagram().await {
                        match datagram[..] {
                            [b'B', high, low, ..] => (0..u16::from_be_bytes([high, low])).for_each(|_| {
                                let _ = connection.send_datagram(Bytes::from_static(&[0u8; 1200]));
                            }),
                            _ => drop(connection.send_datagram(datagram)),
                        }
                    }
                });
            }
        });
        Self { addr, cert, _server: server }
    }
}

struct EightByteConnectionIds;

impl ConnectionIdGenerator for EightByteConnectionIds {
    fn generate_cid(&mut self) -> ConnectionId {
        ConnectionId::new(&rand::random::<[u8; 8]>())
    }

    fn cid_len(&self) -> usize {
        8
    }

    fn cid_lifetime(&self) -> Option<Duration> {
        None
    }
}

/// A UDP path between a client and `upstream` that loses some datagrams.
pub struct LossyPath {
    pub addr: SocketAddr,
    _forwarder: AbortOnDrop,
}

impl LossyPath {
    /// Drops client datagrams larger than `max_payload` bytes, like a link with a small MTU.
    pub fn small_mtu(upstream: SocketAddr, max_payload: usize) -> Self {
        Self::spawn(upstream, move |_, datagram| datagram.len() <= max_payload, |_| true)
    }

    /// Drops the first `count` datagrams from `upstream`.
    pub fn losing_first_answers(upstream: SocketAddr, count: usize) -> Self {
        let mut answers = 0;
        let keep_answer = move |_: &[u8]| {
            answers += 1;
            answers > count
        };
        Self::spawn(upstream, |_, _| true, keep_answer)
    }

    /// Forwards only the datagrams of the first client address, like a relay that does not follow a client to a new
    /// network.
    pub fn first_client_only(upstream: SocketAddr) -> Self {
        let mut first = None;
        Self::spawn(upstream, move |from, _| *first.get_or_insert(from) == from, |_| true)
    }

    /// Forwards the datagrams of the address that sent the last WireGuard handshake initiation: like a Speed mode relay
    /// that learns the client address of a tunnel only from its handshake, not from later messages.
    pub fn client_from_wireguard_handshake(upstream: SocketAddr) -> Self {
        const HANDSHAKE_INITIATION: u8 = 1;
        let mut client = None;
        let keep_uplink = move |from, datagram: &[u8]| {
            if datagram.first() == Some(&HANDSHAKE_INITIATION) {
                client = Some(from);
            }
            client == Some(from)
        };
        Self::spawn(upstream, keep_uplink, |_| true)
    }

    /// Forwards in both directions only while the returned switch is true: a path that dies and comes back.
    pub fn with_switch(upstream: SocketAddr) -> (Self, Arc<AtomicBool>) {
        let open = Arc::new(AtomicBool::new(true));
        let (uplink, downlink) = (open.clone(), open.clone());
        let path = Self::spawn(
            upstream,
            move |_, _| uplink.load(Ordering::Relaxed),
            move |_| downlink.load(Ordering::Relaxed),
        );
        (path, open)
    }

    /// Forwards the datagrams that `keep_uplink` (from the client) and `keep_downlink` (from `upstream`) accept. The
    /// answers go to the client that sent the last forwarded datagram.
    fn spawn(
        upstream: SocketAddr,
        mut keep_uplink: impl FnMut(SocketAddr, &[u8]) -> bool + Send + 'static,
        mut keep_downlink: impl FnMut(&[u8]) -> bool + Send + 'static,
    ) -> Self {
        let socket = || {
            let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
            socket.set_nonblocking(true).unwrap();
            socket
        };
        let (client_side, relay_side) = (socket(), socket());
        relay_side.connect(upstream).unwrap();
        let addr = client_side.local_addr().unwrap();
        let (client_side, relay_side) = (UdpSocket::from_std(client_side).unwrap(), UdpSocket::from_std(relay_side).unwrap());
        let forwarder = AbortOnDrop::spawn(async move {
            let mut client = None;
            let mut uplink = vec![0u8; 65536];
            let mut downlink = vec![0u8; 65536];
            loop {
                select! {
                    received = client_side.recv_from(&mut uplink) => if let Ok((len, from)) = received
                        && keep_uplink(from, &uplink[..len])
                    {
                        client = Some(from);
                        let _ = relay_side.send(&uplink[..len]).await;
                    },
                    received = relay_side.recv(&mut downlink) => if let (Ok(len), Some(client)) = (received, client)
                        && keep_downlink(&downlink[..len])
                    {
                        let _ = client_side.send_to(&downlink[..len], client).await;
                    },
                }
            }
        });
        Self { addr, _forwarder: forwarder }
    }
}

/// The API over plain HTTP on the loopback interface, with only the tunnel commands. `POST tunnel` answers with
/// `tunnel`, with the requested id and tunnel kind, and `DELETE tunnel` with OK. `on_request` sees each request before
/// the answer. The lists are there after `serve_lists`.
pub struct TestApi {
    pub url: String,
    state: Arc<TestApiState>,
    _server: AbortOnDrop,
}

struct TestApiState {
    tunnel: Mutex<Option<OneTunnel>>,
    lists: Mutex<Option<(Vec<OneRelay>, ExitList)>>,
    on_request: Box<dyn Fn(&ApiRequest) + Send + Sync>,
    requests: Mutex<Vec<ApiRequest>>,
    create_delay: Mutex<Duration>,
    failing_deletes: Mutex<usize>,
}

#[derive(Clone, Debug)]
pub struct ApiRequest {
    pub method: String,
    pub path: String,
    pub body: serde_json::Value,
    pub received_at: std::time::Instant,
}

impl TestApi {
    pub fn spawn(tunnel: Option<OneTunnel>, on_request: impl Fn(&ApiRequest) + Send + Sync + 'static) -> Self {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let listener = TcpListener::from_std(listener).unwrap();
        let url = format!("http://{}/api", listener.local_addr().unwrap());
        let state = Arc::new(TestApiState {
            tunnel: Mutex::new(tunnel),
            lists: Default::default(),
            on_request: Box::new(on_request),
            requests: Default::default(),
            create_delay: Default::default(),
            failing_deletes: Default::default(),
        });
        let server_state = state.clone();
        let server = AbortOnDrop::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let state = server_state.clone();
                tokio::spawn(async move {
                    let _ = serve_api_request(stream, &state).await;
                });
            }
        });
        Self { url, state, _server: server }
    }

    /// Answers each later `POST tunnel` only after `delay`.
    pub fn delay_creates(&self, delay: Duration) {
        *self.state.create_delay.lock().unwrap() = delay;
    }

    /// Answers each later `POST tunnel` with this exit, also when the client asked for another one.
    pub fn answer_with_exit(&self, exit: OneExit) {
        if let Some(tunnel) = self.state.tunnel.lock().unwrap().as_mut() {
            tunnel.exit = exit;
        }
    }

    /// Answers each later `POST tunnel` with this address of the relay.
    pub fn answer_with_relay_ip(&self, ip_v4: Ipv4Addr) {
        if let Some(tunnel) = self.state.tunnel.lock().unwrap().as_mut() {
            tunnel.relay.ip_v4 = ip_v4;
        }
    }

    /// Answers each later request for the relay list and the exit list with these. Before, they fail.
    pub fn serve_lists(&self, relays: Vec<OneRelay>, exits: Vec<OneExit>) {
        *self.state.lists.lock().unwrap() = Some((relays, ExitList { exits }));
    }

    /// Answers the next `count` `DELETE tunnel` with an internal error.
    pub fn fail_deletes(&self, count: usize) {
        *self.state.failing_deletes.lock().unwrap() = count;
    }

    pub fn requests(&self) -> Vec<ApiRequest> {
        self.state.requests.lock().unwrap().clone()
    }

    /// The `id` of each request with this method so far.
    pub fn tunnel_ids(&self, method: &str) -> Vec<String> {
        let requests = self.requests();
        let matching = requests.iter().filter(|request| request.method == method);
        matching.filter_map(|request| request.body["id"].as_str().map(str::to_owned)).collect()
    }

    /// The ids of the `DELETE tunnel` requests so far.
    pub fn deleted_tunnel_ids(&self) -> Vec<String> {
        self.tunnel_ids("DELETE")
    }
}

async fn serve_api_request(stream: TcpStream, state: &TestApiState) -> io::Result<()> {
    let mut stream = BufReader::new(stream);
    let mut request_line = String::new();
    stream.read_line(&mut request_line).await?;
    let received_at = std::time::Instant::now();
    let mut parts = request_line.split_whitespace();
    let (method, path) = (parts.next().unwrap_or_default().to_owned(), parts.next().unwrap_or_default().to_owned());
    let mut content_length = 0;
    loop {
        let mut header = String::new();
        stream.read_line(&mut header).await?;
        if header.trim().is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; content_length];
    stream.read_exact(&mut body).await?;
    let request = ApiRequest { method, path: path.clone(), body: serde_json::from_slice(&body).unwrap_or_default(), received_at };
    (state.on_request)(&request);
    state.requests.lock().unwrap().push(request.clone());

    let tunnel = state.tunnel.lock().unwrap().clone();
    let lists = state.lists.lock().unwrap().clone();
    let (status, answer) = match (request.method.as_str(), path.as_str(), tunnel, lists) {
        ("POST", "/api/tunnel", Some(mut tunnel), _) => {
            let delay = *state.create_delay.lock().unwrap();
            sleep(delay).await;
            tunnel.id = request.body["id"].as_str().unwrap_or_default().to_owned();
            if request.body["type"] == "obfuscated"
                && let TunnelConfig::UdpPort { client, server } = &tunnel.config
            {
                tunnel.config = TunnelConfig::Obfuscated(obfuscated_config(client, server));
            }
            ("200 OK", serde_json::to_string(&tunnel).unwrap())
        }
        ("GET", "/api/relays", _, Some((relays, _))) => ("200 OK", serde_json::to_string(&relays).unwrap()),
        ("GET", "/api/exits2", _, Some((_, exits))) => ("200 OK", serde_json::to_string(&exits).unwrap()),
        // The registration before a connect with a new key (Ombra patch P14).
        ("POST", "/api/cache_wg_key", ..) => ("200 OK", String::new()),
        ("DELETE", "/api/tunnel", ..) => {
            let mut failing = state.failing_deletes.lock().unwrap();
            if *failing > 0 {
                *failing -= 1;
                (
                    "500 Internal Server Error",
                    r#"{"error":{"InternalError":{}},"msg":"internal error"}"#.to_owned(),
                )
            } else {
                ("200 OK", String::new())
            }
        }
        _ => ("404 Not Found", r#"{"error":{"NoApiRoute":{}},"msg":"no route"}"#.to_owned()),
    };
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
        answer.len()
    );
    stream.get_mut().write_all(response.as_bytes()).await?;
    stream.get_mut().shutdown().await
}

/// The config that the API gives for a Speed mode tunnel to the exit of `relay` through `endpoint`.
pub fn udp_port_config(relay: &TestRelay, client_public_key: WgPubkey, endpoint: SocketAddr) -> (WgClientConfig, WgServerConfig) {
    let client = WgClientConfig {
        wg_pubkey: client_public_key,
        addresses: vec!["10.75.0.2/32".parse().unwrap(), "fc00:bbbb:bbbb:bb01::2/128".parse().unwrap()],
    };
    let server = WgServerConfig {
        wg_pubkey: WgPubkey(relay.exit_public_key.to_bytes()),
        endpoints: vec![endpoint],
        dnses: vec![EXIT_TUNNEL_IP.into()],
    };
    (client, server)
}

/// The same tunnel for the QUIC and TCP/TLS modes.
fn obfuscated_config(client: &WgClientConfig, server: &WgServerConfig) -> ObfuscatedTunnelConfig {
    let addresses = || client.addresses.iter();
    ObfuscatedTunnelConfig {
        client_pubkey: client.wg_pubkey,
        client_ips_v4: addresses()
            .filter_map(|address| match address {
                IpNetwork::V4(address) => Some(*address),
                IpNetwork::V6(_) => None,
            })
            .collect(),
        client_ips_v6: addresses()
            .filter_map(|address| match address {
                IpNetwork::V4(_) => None,
                IpNetwork::V6(address) => Some(*address),
            })
            .collect(),
        dns: server.dnses.clone(),
        gateway_ip_v4: EXIT_TUNNEL_IP,
        exit_pubkey: server.wg_pubkey,
    }
}

/// An exit in Frankfurt. `provider_id` gives its hosting company: `xa-tst-wg-001` is at `Test A`, the company of the
/// loopback relay, and `xb-tst-wg-001` is at `Test B` (`hosting.rs`).
pub fn exit_with_provider_id(id: &str, provider_id: &str) -> OneExit {
    OneExit {
        id: id.into(),
        city_code: CityCode { country_code: CountryCode("DE".into()), city_code: "fra".into() },
        city_name: "Frankfurt".into(),
        datacenter_id: 1,
        provider_id: provider_id.into(),
        provider_url: format!("https://servers.example/{provider_id}"),
        provider_name: "Mullvad VPN".into(),
        provider_homepage_url: "https://mullvad.net".into(),
        tier: 0,
    }
}

/// A logged-in client state with a `TestApi` and a `TestRelay` (Ombra patch P5). Its relay and exit lists hold only
/// these, and the API makes Speed mode tunnels through `endpoint(&relay)`. Nothing leaves the loopback interface.
pub struct SpeedSetup {
    pub client_state: ClientStateHandle,
    pub api: TestApi,
    pub client_public_key: WgPubkey,
    /// Speed mode to the relay and the exit, with MTU 1400.
    pub args: TunnelArgs,
    /// For each create call: whether config.json held the requested id at that time.
    pub id_in_config_at_create: Arc<Mutex<Vec<bool>>>,
    _relay: TestRelay,
    _dir: tempfile::TempDir,
}

impl SpeedSetup {
    pub fn new(endpoint: impl FnOnce(&TestRelay) -> SocketAddr) -> Self {
        Self::with_exit(endpoint, "de-fra-wg-001")
    }

    /// See `exit_with_provider_id`.
    pub fn with_exit(endpoint: impl FnOnce(&TestRelay) -> SocketAddr, provider_id: &str) -> Self {
        // As the apps do at start. A second install fails, which is fine.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let client_state = ClientState::new(dir.path().into(), WgKeyStore::None, None, "test".into(), false).unwrap();
        // A cached auth token, so that no request asks for one. The login also resets the WireGuard key, so it comes
        // first.
        let account_id = AccountId::from_string_unchecked("test-account".into());
        client_state
            .set_account_id(Some((account_id, Some(AuthToken::from("test-token".to_owned())))))
            .unwrap();
        let (client_secret_key, client_public_key) = client_state.use_wg_key_pair();
        let relay = TestRelay::spawn_for_client(client_secret_key.to_bytes());
        let listing = relay.listing(relay.addr);
        let exit = exit_with_provider_id("FRA-EXIT-1", provider_id);
        let (client, server) = udp_port_config(&relay, client_public_key, endpoint(&relay));
        let tunnel = OneTunnel {
            id: String::new(),
            label: None,
            status: TunnelStatus::Created { when: Default::default() },
            config: TunnelConfig::UdpPort { client, server },
            relay: listing.clone(),
            exit: exit.clone(),
        };
        let config_file = dir.path().join("config.json");
        let id_in_config_at_create = Arc::new(Mutex::new(Vec::new()));
        let id_in_config = id_in_config_at_create.clone();
        let api = TestApi::spawn(Some(tunnel), move |request| {
            if request.method == "POST" && request.path == "/api/tunnel" {
                let config_json = std::fs::read_to_string(&config_file).unwrap();
                id_in_config
                    .lock()
                    .unwrap()
                    .push(config_json.contains(request.body["id"].as_str().unwrap()));
            }
        });
        let args = TunnelArgs {
            exit: ExitSelector::Exit { id: exit.id.clone() },
            relay: RelaySelector::Relay { id: listing.id.clone() },
            mode: TunnelMode::WireguardUdp,
            udp_mtu: Some(1400),
            hosting: HostingRules::default(),
        };
        client_state.change_config(|config| {
            // Not `set_api_url`: it would rotate the WireGuard key that the relay knows.
            config.api_url = Some(api.url.clone());
            config.api_host_alternate = Some("127.0.0.1".into());
            config.cached_relays = Some(ConfigCached::new(Arc::new(vec![listing]), Version::artificial()));
            config.cached_exits = Some(ConfigCached::new(Arc::new(ExitList { exits: vec![exit] }), Version::artificial()));
        });
        Self { client_state, api, client_public_key, args, id_in_config_at_create, _relay: relay, _dir: dir }
    }

    pub fn set_cached_relays(&self, relays: Vec<OneRelay>, last_updated: SystemTime) {
        let mut list = ConfigCached::new(Arc::new(relays), Version::artificial());
        list.last_updated = last_updated;
        self.client_state.change_config(|config| config.cached_relays = Some(list));
    }

    pub fn set_cached_exits(&self, exits: Vec<OneExit>, last_updated: SystemTime) {
        let mut list = ConfigCached::new(Arc::new(ExitList { exits }), Version::artificial());
        list.last_updated = last_updated;
        self.client_state.change_config(|config| config.cached_exits = Some(list));
    }
}

pub async fn wait_until(what: &str, condition: impl Fn() -> bool) {
    timeout(Duration::from_secs(10), async {
        while !condition() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting until {what}"));
}

/// A self-signed Ed25519 certificate. The crate has no certificate generator, so the DER is written by hand.
fn self_signed_certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap();
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
    let ed25519 = der(0x30, &[&der(0x06, &[&[0x2b, 0x65, 0x70]])]);
    let common_name = der(0x30, &[&der(0x06, &[&[0x55, 0x04, 0x03]]), &der(0x0c, &[b"relay.test"])]);
    let name = der(0x30, &[&der(0x31, &[&common_name])]);
    let validity = der(0x30, &[&der(0x17, &[b"250101000000Z"]), &der(0x17, &[b"491231235959Z"])]);
    let public_key = der(0x30, &[&ed25519, &der(0x03, &[&[0], key_pair.public_key().as_ref()])]);
    let version_3 = der(0xa0, &[&der(0x02, &[&[2]])]);
    let serial = der(0x02, &[&[1]]);
    let tbs = der(0x30, &[&version_3, &serial, &ed25519, &name, &validity, &name, &public_key]);
    let signature = key_pair.sign(&tbs);
    let cert = der(0x30, &[&tbs, &ed25519, &der(0x03, &[&[0], signature.as_ref()])]);
    (CertificateDer::from(cert), PrivatePkcs8KeyDer::from(pkcs8.as_ref().to_vec()).into())
}

fn der(tag: u8, parts: &[&[u8]]) -> Vec<u8> {
    let content = parts.concat();
    let mut encoded = vec![tag];
    // DER needs the shortest length form.
    match u8::try_from(content.len()) {
        Ok(len) if len < 0x80 => encoded.push(len),
        Ok(len) => encoded.extend_from_slice(&[0x81, len]),
        Err(_) => {
            let [high, low] = u16::try_from(content.len()).unwrap().to_be_bytes();
            encoded.extend_from_slice(&[0x82, high, low]);
        }
    }
    encoded.extend_from_slice(&content);
    encoded
}
