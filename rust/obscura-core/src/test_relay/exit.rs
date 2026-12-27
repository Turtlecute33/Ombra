//! The QUIC server of the test relay and the WireGuard exit behind it. This file uses no other part of the crate:
//! `rust/lab-relay` builds it alone, as the far end of a lab on another machine (`LAB_RELAY` in `lab/bench.rs`). So the
//! far end has the same code as the relay of the labs on the loopback interface.

use boringtun::noise::{Tunn, TunnResult};
use boringtun::x25519::{PublicKey, StaticSecret};
use bytes::Bytes;
use etherparse::{IcmpEchoHeader, Icmpv4Type, PacketBuilder, SlicedPacket, TransportSlice};
use obscuravpn_api::relay_protocol::{MessageCode, MessageContext, MessageHeader, RelayResponseCode};
use obscuravpn_api::wg_fragment::merge::{ReassembleResult, WgFragmentBuffer};
use obscuravpn_api::wg_fragment::split::WgMessageFragmenter;
use quinn::crypto::rustls::QuicServerConfig;
use quinn::rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use quinn::{ConnectionId, ConnectionIdGenerator, EndpointConfig, rustls};
use ring::hmac;
use ring::rand::SystemRandom;
use ring::signature::{Ed25519KeyPair, KeyPair};
use std::future::Future;
use std::io;
use std::iter::once;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

/// `DEFAULT_UDP_PAYLOAD_SIZE` and `QUIC_IDLE_TIMEOUT` of `quicwg.rs`. `test_relay.rs` checks that they are equal.
pub const UDP_PAYLOAD_SIZE: u16 = 1350;
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(600);

/// The keys of a far end on another machine. The far end and the lab client make them from one shared seed, so no
/// key goes over the network. The number in the labels is the version of the far end: a change of it gives other
/// keys, and an old far end then refuses a new client.
pub struct SeededKeys {
    pub cert: CertificateDer<'static>,
    pub tls_key: PrivateKeyDer<'static>,
    pub client_secret: [u8; 32],
    pub exit_secret: [u8; 32],
}

impl SeededKeys {
    /// From 64 hex digits, the form of `LAB_RELAY_KEY`.
    pub fn from_hex(text: &str) -> Option<Self> {
        let text = text.trim().as_bytes();
        let mut seed = [0u8; 32];
        if text.len() != 2 * seed.len() {
            return None;
        }
        for (byte, digits) in seed.iter_mut().zip(text.chunks(2)) {
            *byte = u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()?;
        }
        let part = |label: &str| -> [u8; 32] {
            hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, &seed), label.as_bytes())
                .as_ref()
                .try_into()
                .unwrap()
        };
        let tls_seed = part("lab relay 1: certificate");
        let public_key = Ed25519KeyPair::from_seed_unchecked(&tls_seed).ok()?;
        // PKCS #8 version 2 with the public key, the form that ring makes.
        let algorithm = der(0x30, &[&der(0x06, &[&[0x2b, 0x65, 0x70]])]);
        let secret = der(0x04, &[&der(0x04, &[&tls_seed])]);
        let public = der(0xa1, &[&der(0x03, &[&[0], public_key.public_key().as_ref()])]);
        let pkcs8 = der(0x30, &[&der(0x02, &[&[1]]), &algorithm, &secret, &public]);
        let (cert, tls_key) = certificate(&pkcs8);
        Some(Self { cert, tls_key, client_secret: part("lab relay 1: client"), exit_secret: part("lab relay 1: exit") })
    }

    pub fn exit_public(&self) -> PublicKey {
        PublicKey::from(&StaticSecret::from(self.exit_secret))
    }
}

/// The TLS configuration of a relay for one ALPN protocol.
pub fn tls_config(cert: &CertificateDer<'static>, key: &PrivateKeyDer<'static>, alpn: &[u8]) -> rustls::ServerConfig {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert.clone()], key.clone_key())
        .unwrap();
    tls.alpn_protocols = vec![alpn.to_vec()];
    tls
}

/// The QUIC server of a relay on `socket`, with a new exit for each connection. Uses 8-byte connection IDs, the length
/// that the byte budget of `UDP_PAYLOAD_SIZE` assumes. The server runs as long as the returned future. Call it in a
/// tokio runtime.
pub fn quic_server(
    socket: std::net::UdpSocket,
    tls: rustls::ServerConfig,
    new_exit: impl Fn() -> Tunn + Send + 'static,
    lost: Arc<AtomicUsize>,
    received: Arc<AtomicU64>,
) -> impl Future<Output = ()> + Send + 'static {
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(QuicServerConfig::try_from(tls).unwrap()));
    // Full-size answers of the exit fit one datagram from the start, as they do from a relay.
    let mut transport_config = quinn::TransportConfig::default();
    transport_config.initial_mtu(UDP_PAYLOAD_SIZE);
    // The congestion control of the real relay is not known. `LAB_RELAY_BBR=1` gives the test relay quinn's BBR in
    // place of quinn's default (Cubic), to see that a result does not depend on the default.
    if std::env::var("LAB_RELAY_BBR").is_ok_and(|value| value == "1") {
        transport_config.congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    }
    // As the client: quinn's default of 30 s ends an idle tunnel before its idle probe (55 s).
    transport_config.max_idle_timeout(Some(IDLE_TIMEOUT.try_into().unwrap()));
    server_config.transport_config(Arc::new(transport_config));
    let mut endpoint_config = EndpointConfig::default();
    endpoint_config.cid_generator(|| Box::new(EightByteConnectionIds));
    let endpoint = quinn::Endpoint::new(endpoint_config, Some(server_config), socket, quinn::default_runtime().unwrap()).unwrap();
    async move {
        while let Some(incoming) = endpoint.accept().await {
            let (exit, lost, received) = (new_exit(), lost.clone(), received.clone());
            tokio::spawn(async move {
                let Ok(connection) = incoming.await else { return };
                tokio::spawn(serve_exit(connection.clone(), exit, lost, received));
                let _ = serve_control_stream(&connection).await;
                connection.closed().await;
            });
        }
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

/// The control stream of a relay: it echoes the protocol identifier and answers each op of the client with OK.
async fn serve_control_stream(connection: &quinn::Connection) -> io::Result<()> {
    let (mut send, mut recv) = connection.accept_bi().await.map_err(io::Error::other)?;
    let mut protocol_identifier = [0u8; 16];
    recv.read_exact(&mut protocol_identifier).await.map_err(io::Error::other)?;
    send.write_all(&protocol_identifier).await.map_err(io::Error::other)?;
    loop {
        let (_code, context_id, _arg) = recv_client_message(&mut recv).await?;
        if context_id.client_initiated() {
            let mut answer = <[u8; 8]>::from(MessageHeader { context_id, payload_length: 4 }).to_vec();
            answer.extend_from_slice(&MessageCode::Response(RelayResponseCode::Ok).to_bytes());
            send.write_all(&answer).await.map_err(io::Error::other)?;
        }
    }
}

/// One message from the client, read as the relay does: code, context and argument. A length that no message of the
/// client has is an error, because the far end of a lab is open to its network.
pub async fn recv_client_message(read: &mut (impl AsyncRead + Unpin)) -> io::Result<([u8; 4], MessageContext, Vec<u8>)> {
    let mut header = [0u8; 8];
    read.read_exact(&mut header).await?;
    let header = MessageHeader::from(header);
    let mut code = [0u8; 4];
    let len = header.payload_length_usize();
    if len < code.len() || len > usize::from(u16::MAX) + code.len() {
        return Err(io::Error::other("the length of the message is out of range"));
    }
    read.read_exact(&mut code).await?;
    let mut arg = vec![0u8; len - code.len()];
    read.read_exact(&mut arg).await?;
    Ok((code, header.context_id, arg))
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

/// The work buffers of one exit, and the bytes of the IP packets that it got. One allocation for the life of the exit:
/// a new buffer of 64 KiB for each message made the exit slower than the client that the labs measure.
pub struct ExitBuffers {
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
pub fn exit_answers(exit: &mut Tunn, wg_message: &[u8], buffers: &mut ExitBuffers) -> Vec<Bytes> {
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

/// A self-signed Ed25519 certificate. The crate has no certificate generator, so the DER is written by hand.
pub fn self_signed_certificate() -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    certificate(Ed25519KeyPair::generate_pkcs8(&SystemRandom::new()).unwrap().as_ref())
}

/// The certificate of a key. The same key gives the same certificate: an Ed25519 signature has no random part.
fn certificate(pkcs8: &[u8]) -> (CertificateDer<'static>, PrivateKeyDer<'static>) {
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8).unwrap();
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
    (CertificateDer::from(cert), PrivatePkcs8KeyDer::from(pkcs8.to_vec()).into())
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
