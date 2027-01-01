use crate::positive_u31::PositiveU31;
use crate::quic_tuning::small_udp_payload;
#[cfg(all(target_os = "macos", feature = "connected-udp"))]
use crate::relay_socket::RelaySocket;
use crate::tokio::AbortOnDrop;
use anyhow::Context;
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
#[cfg(not(target_os = "windows"))]
use std::os::fd::AsRawFd;
#[cfg(not(target_os = "windows"))]
use std::ptr::addr_of_mut;
use std::sync::Arc;
#[cfg(not(target_os = "windows"))]
use std::{mem, ptr};

#[cfg(target_os = "linux")]
pub const FWMARK: u32 = u32::from_be_bytes(*b"obsc");

/// UDP socket buffer sizes (Ombra patch P4, B6). When the single quinn driver runs late (little core, thermal limit),
/// a small kernel default (often 208 KiB on Android) drops bursts, which looks like path loss to the relay and to the
/// inner TCP. Without CAP_NET_ADMIN the kernel caps them at `rmem_max` and `wmem_max`. Only UDP: SO_RCVBUF on a TCP
/// socket turns off receive autotuning.
///
/// Receive: 8 MiB, the `rmem_max` of the phone, before 4 MiB (Ombra patch P28). With 4 MiB a download with 4 streams
/// at about 500 Mbit/s lost 300 to 2000 packets in 10 s at this buffer, with 8 MiB 0 to 400, and it ran at about 590
/// against 460 Mbit/s (median of 8 interleaved connections, device test 2026-11-10).
const UDP_RECV_BUFFER_SIZE: usize = 8 << 20;
const UDP_SEND_BUFFER_SIZE: usize = 2 << 20;

/// The send buffer of the QUIC socket on Android follows the rate (Ombra patch P68): the smallest and the largest
/// request. Linux gives the socket two times the request.
const QUIC_SEND_BUFFER_MIN: usize = 128 << 10;
const QUIC_SEND_BUFFER_MAX: usize = UDP_SEND_BUFFER_SIZE;

/// The send buffer request for a socket that sent `bytes` in the last second: what it sends in 1/8 s, between the two
/// limits. With the two times of Linux, the buffer holds at most about 0.25 s of data. Above 134 Mbit/s it is the 2 MiB
/// of before.
///
/// The packets that wait in the queue of the interface and in its driver count against the send buffer of their
/// socket until they are sent (the Wi-Fi driver of a Pixel does not take them out of that count). So the buffer is the
/// limit of the queue that an upload makes in the phone itself when the first hop is slower than the upload: weak
/// Wi-Fi, or a fast line behind slow Wi-Fi. With the fixed 2 MiB (4 MiB in the kernel), about 3 MB could wait there:
/// more than 1 s at 20 Mbit/s, with no loss that slows the inner TCP flows down. A TCP socket of an app has such a
/// limit from the kernel (TCP small queues), but its packets leave that count when they go into the tunnel.
///
/// A smaller buffer at a high rate costs rate: on the phone, an upload at about 165 Mbit/s over Wi-Fi had its rate
/// with 2 MiB, and less with each smaller size (`docs/research/lab-2026-12-27.md`, L27-3). So the rule changes nothing
/// at such a rate, and limits only the queue of a slow link. A mobile interface that takes each packet at once (the
/// modem has the queue) gets nothing from this.
pub fn quic_send_buffer(bytes_last_second: u64) -> usize {
    usize::try_from(bytes_last_second / 8)
        .unwrap_or(usize::MAX)
        .clamp(QUIC_SEND_BUFFER_MIN, QUIC_SEND_BUFFER_MAX)
}

/// Whether `request` is the smallest or the largest request of [`quic_send_buffer`].
pub fn is_quic_send_buffer_limit(request: usize) -> bool {
    request == QUIC_SEND_BUFFER_MIN || request == QUIC_SEND_BUFFER_MAX
}

#[derive(PartialEq, Eq, Clone, Debug, Deserialize, Serialize)]
pub struct NetworkInterface {
    pub name: String,
    pub index: PositiveU31,
    /// Android: `Network.getNetworkHandle()` of the network. The outer sockets are bound to it (Ombra patch P4, D1).
    /// 0: no binding.
    #[serde(default)]
    pub network_handle: u64,
    /// The MTU that the OS side found for the network, on Android CLAT-aware (Ombra patch P4). `None`: unknown.
    #[serde(default)]
    pub mtu_hint: Option<u16>,
    #[cfg(target_os = "windows")]
    pub ip: std::net::IpAddr,
    #[cfg(target_os = "windows")]
    pub mtu: i32,
}

impl NetworkInterface {
    /// Whether both are the same network, maybe with another MTU hint.
    pub fn same_network(&self, other: &Self) -> bool {
        let same = self.name == other.name && self.index == other.index && self.network_handle == other.network_handle;
        #[cfg(target_os = "windows")]
        let same = same && self.ip == other.ip;
        same
    }

    /// The interface MTU for the MTU decisions: the smaller of the hint and `read_mtu` (what Rust read from the
    /// interface), or the one that is known. On an IPv6-only Android network the IPv4 packets to the relay go through
    /// the CLAT interface (`v4-` + name), whose MTU only the hint has.
    pub fn decision_mtu(&self, read_mtu: Option<u16>) -> Option<u16> {
        self.mtu_hint.into_iter().chain(read_mtu).min()
    }
}

/// An address that no host has (TEST-NET-1 of RFC 5737), with the discard port. Only for a question to the routing table:
/// no packet goes to it.
#[cfg(target_os = "macos")]
const ANY_INTERNET_HOST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 9);

/// The source address that macOS gives a packet that leaves through the interface with this index to `destination`
/// (Ombra patch P74). A UDP socket is connected for a moment, which sends nothing, and the kernel tells the address that
/// it selected. `None`: the interface has no route to the destination, or no address.
#[cfg(target_os = "macos")]
fn source_address(interface: std::num::NonZeroU32, destination: SocketAddrV4) -> Option<Ipv4Addr> {
    let probe = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).ok()?;
    probe.bind_device_by_index_v4(Some(interface)).ok()?;
    probe.connect(&destination.into()).ok()?;
    let address = *probe.local_addr().ok()?.as_socket_ipv4()?.ip();
    (!address.is_unspecified()).then_some(address)
}

/// The address that a socket with the address `local` must move to, when macOS selects `of_now` (Ombra patch P74).
/// `None`: the socket is good. A socket with 0.0.0.0 gets the address of each packet from the kernel. Without an address
/// of now there is no network, and a new socket does not help.
#[cfg(all(target_os = "macos", not(feature = "connected-udp")))]
fn address_to_move_to(local: Ipv4Addr, of_now: Option<Ipv4Addr>) -> Option<Ipv4Addr> {
    of_now.filter(|of_now| !local.is_unspecified() && *of_now != local)
}

/// The local address of a UDP socket on `network_interface` (Ombra patch P74). On Ombra Mac it is the address of the
/// interface, and on each other system it is 0.0.0.0, as before.
///
/// For each packet of a UDP socket with the address 0.0.0.0 and no peer, macOS does the work for the source address
/// again (`udp_output` of XNU, the part that calls `in_pcbladdr`). With a fixed address it does not. Measured on an M5
/// with 28 network interfaces (`docs/research/lab-2027-01.md`): one send of 1350 bytes on Wi-Fi needs about 6.3 us of CPU
/// in place of 8.7 us, and the client thread needs 17 to 45 % fewer instructions for each byte. Which step of the kernel
/// has which part of this cost is not measured.
///
/// A connected socket (P62) is cheaper still. But a socket with a fixed address and no peer does not have the two
/// faults that only a peer gives: the interface queue does not stop its flow, and it gets no error of an ICMP answer.
///
/// One thing is the same as with a peer: when the address goes away, each send fails until the address comes back or
/// the socket is new. Two things give a new socket. The Mac daemon gives the core a new network for each new address
/// (its `network_handle` changes). And the tunnel looks one time each second if macOS still selects the address of its
/// socket (`RelayEndpoint::socket_for_the_address_of_now`), so a change that the daemon does not tell stops the tunnel
/// for 1 s at most.
#[cfg(not(target_os = "macos"))]
fn udp_bind_address(_network_interface: Option<&NetworkInterface>) -> Ipv4Addr {
    Ipv4Addr::UNSPECIFIED
}

#[cfg(target_os = "macos")]
fn udp_bind_address(network_interface: Option<&NetworkInterface>) -> Ipv4Addr {
    // The labs compare both ways with one program: `LAB_BIND=0` gives 0.0.0.0, and `LAB_BIND=127.0.0.1` that address.
    #[cfg(test)]
    if let Ok(lab) = std::env::var("LAB_BIND") {
        return if lab == "0" {
            Ipv4Addr::UNSPECIFIED
        } else {
            lab.parse().expect("LAB_BIND is 0 or an IPv4 address")
        };
    }
    network_interface
        .filter(|_| crate::MAC_CLIENT)
        .and_then(|network_interface| source_address(network_interface.index.into(), ANY_INTERNET_HOST))
        .unwrap_or(Ipv4Addr::UNSPECIFIED)
}

/// `address`: the local address, or 0.0.0.0 for the address that the system selects for each packet.
fn new_socket(network_interface: Option<&NetworkInterface>, ty: Type, protocol: Option<Protocol>, address: Ipv4Addr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV4, ty, protocol)?;
    #[cfg(not(any(target_os = "android", target_os = "linux", target_os = "windows")))]
    if let Some(network_interface) = network_interface {
        socket.bind_device_by_index_v4(Some(network_interface.index.into()))?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = network_interface;
        socket.set_mark(FWMARK)?;
    }
    #[allow(unused_mut)]
    let mut bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into();
    #[cfg(target_os = "windows")]
    if let Some(interface) = network_interface {
        bind_addr = std::net::SocketAddr::new(interface.ip, 0).into();
    }
    #[cfg(target_os = "android")]
    if let Some(network_interface) = network_interface
        && network_interface.network_handle != 0
    {
        bind_to_android_network(&socket, network_interface.network_handle)?;
    }
    // Ombra patch P74. An address that went away between the question and this bind: 0.0.0.0, as before.
    if !address.is_unspecified() && socket.bind(&SocketAddrV4::new(address, 0).into()).is_ok() {
        return Ok(socket);
    }
    socket.bind(&bind_addr)?;
    Ok(socket)
}

/// Binds the socket to the Android network with this `Network.getNetworkHandle()` (Ombra patch P4, D1). Its packets
/// then leave on that network, not on the default network of the moment, and a network change needs a new socket.
#[cfg(target_os = "android")]
fn bind_to_android_network(socket: &Socket, network_handle: u64) -> io::Result<()> {
    // NDK `<android/multinetwork.h>`, API 23. `net_handle_t` is a `uint64_t`.
    #[link(name = "android")]
    unsafe extern "C" {
        fn android_setsocknetwork(network: u64, fd: libc::c_int) -> libc::c_int;
    }
    // SAFETY: the socket is open for the call, which only sets the network of the socket.
    match unsafe { android_setsocknetwork(network_handle, socket.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

pub fn new_udp(network_interface: Option<&NetworkInterface>) -> io::Result<std::net::UdpSocket> {
    new_udp_at(network_interface, udp_bind_address(network_interface))
}

/// A UDP socket with the local address `address` (see `new_socket`).
pub(crate) fn new_udp_at(network_interface: Option<&NetworkInterface>, address: Ipv4Addr) -> io::Result<std::net::UdpSocket> {
    let socket = new_socket(network_interface, Type::DGRAM, Some(Protocol::UDP), address)?;
    // A failure shows in the effective sizes, which are logged.
    let _ = socket.set_recv_buffer_size(UDP_RECV_BUFFER_SIZE);
    let _ = socket.set_send_buffer_size(UDP_SEND_BUFFER_SIZE);
    // Not the address itself: it is the address of the user in the local network.
    let fixed_address = socket
        .local_addr()
        .is_ok_and(|local| local.as_socket_ipv4().is_some_and(|local| !local.ip().is_unspecified()));
    tracing::info!(
        message_id = "Bf6pWz2R",
        recv_buffer_size = ?socket.recv_buffer_size(),
        send_buffer_size = ?socket.send_buffer_size(),
        fixed_address,
        "UDP socket buffers"
    );
    Ok(socket.into())
}

pub fn new_nonblocking_tcp(network_interface: Option<&NetworkInterface>) -> io::Result<tokio::net::TcpSocket> {
    let socket = new_socket(network_interface, Type::STREAM, Some(Protocol::TCP), Ipv4Addr::UNSPECIFIED)?;
    socket.set_nonblocking(true)?;
    Ok(tokio::net::TcpSocket::from_std_stream(socket.into()))
}

#[cfg(not(any(target_os = "android", target_os = "ios", target_os = "macos", target_os = "windows")))]
const SIOCGIFMTU: libc::Ioctl = libc::SIOCGIFMTU;

#[cfg(target_os = "android")]
const SIOCGIFMTU: libc::Ioctl = crate::int_helper::try_c_ulong_into_c_int(libc::SIOCGIFMTU).unwrap();

#[cfg(any(target_os = "ios", target_os = "macos"))]
const SIOCGIFMTU: libc::c_ulong = 3223349555; // From sys/sockio.h.

#[cfg(not(target_os = "windows"))]
pub fn interface_mtu(interface: &NetworkInterface) -> anyhow::Result<i32> {
    let name = &interface.name;
    let socket = Socket::new_raw(Domain::IPV4, Type::DGRAM, None)?;

    let mut name_buf: [u8; libc::IFNAMSIZ] = [0; _];
    // Note: It isn't clear if the name needs to be null terminated if it is the maximum length but we just assume so.
    anyhow::ensure!(name_buf.len() > name.len(), "Interface name too long.");
    name_buf[..name.len()].copy_from_slice(name.as_bytes());
    #[allow(clippy::useless_transmute)]
    let name_buf: [libc::c_char; libc::IFNAMSIZ] = unsafe { mem::transmute(name_buf) };

    unsafe {
        let mut ifreq = mem::MaybeUninit::<libc::ifreq>::uninit();
        ptr::write(addr_of_mut!((*ifreq.as_mut_ptr()).ifr_name), name_buf);

        let r = libc::ioctl(socket.as_raw_fd(), SIOCGIFMTU, ifreq.as_mut_ptr());
        if r < 0 {
            Err(io::Error::last_os_error().into())
        } else {
            Ok(ifreq.assume_init().ifr_ifru.ifru_mtu)
        }
    }
}

#[cfg(target_os = "windows")]
pub fn interface_mtu(interface: &NetworkInterface) -> anyhow::Result<i32> {
    Ok(interface.mtu)
}

/// The QUIC endpoint of the relay connections, and whether it asks the relays for small UDP payloads. A network change
/// moves it to a new socket (Ombra patch P4, D1).
#[derive(Clone)]
pub struct RelayEndpoint {
    pub endpoint: quinn::Endpoint,
    pub small_udp_payload: bool,
    /// The socket that the endpoint uses now (Ombra patch P62).
    #[cfg(all(target_os = "macos", feature = "connected-udp"))]
    socket: Arc<std::sync::Mutex<Arc<RelaySocket>>>,
    /// A second handle of the socket that the endpoint uses now, only to set its send buffer (Ombra patch P68). quinn
    /// owns the socket and gives no access to it.
    #[cfg(not(all(target_os = "macos", feature = "connected-udp")))]
    socket: Arc<std::sync::Mutex<std::net::UdpSocket>>,
}

#[cfg(all(target_os = "macos", feature = "connected-udp"))]
impl RelayEndpoint {
    fn new(config: quinn::EndpointConfig, udp: std::net::UdpSocket, runtime: Arc<dyn quinn::Runtime>, small_udp_payload: bool) -> io::Result<Self> {
        let socket = Arc::new(RelaySocket::new(udp)?);
        let endpoint = quinn::Endpoint::new_with_abstract_socket(config, None, socket.clone(), runtime)?;
        Ok(Self { endpoint, small_udp_payload, socket: Arc::new(std::sync::Mutex::new(socket)) })
    }

    /// Moves the endpoint to `udp`, connected to `relay`.
    pub fn rebind(&self, udp: std::net::UdpSocket, relay: SocketAddr) -> io::Result<()> {
        let socket = Arc::new(RelaySocket::new(udp)?);
        connect_or_warn(&socket, relay);
        self.endpoint.rebind_abstract(socket.clone())?;
        *self.socket.lock().unwrap() = socket;
        Ok(())
    }

    /// Connects the socket to `relay`, the winner of the race. The task first waits until the other connections of the race are
    /// closed: they use the same socket to tell their relays that they stop.
    pub fn connect_socket(&self, relay: SocketAddr) -> Option<AbortOnDrop> {
        const LOSERS_CHECK: std::time::Duration = std::time::Duration::from_millis(250);
        let this = self.clone();
        Some(AbortOnDrop::spawn(async move {
            while this.endpoint.open_connections() > 1 {
                tokio::time::sleep(LOSERS_CHECK).await;
            }
            let socket = this.socket.lock().unwrap().clone();
            connect_or_warn(&socket, relay);
        }))
    }

    #[cfg(test)]
    pub fn socket(&self) -> Arc<RelaySocket> {
        self.socket.lock().unwrap().clone()
    }

    /// Nothing: only Android changes the send buffer (P68).
    pub fn set_send_buffer(&self, _request: usize) {}

    /// Nothing: for a socket with a peer, only the daemon tells a new address (PF-27 of Ombra Mac).
    pub fn socket_for_the_address_of_now(&self) -> Option<std::net::UdpSocket> {
        None
    }
}

/// Without a peer the socket works too, only with more CPU.
#[cfg(all(target_os = "macos", feature = "connected-udp"))]
fn connect_or_warn(socket: &RelaySocket, relay: SocketAddr) {
    match socket.connect(relay) {
        Ok(()) => tracing::info!(message_id = "Cq7vNs2D", "the QUIC socket is connected to the relay"),
        Err(error) => tracing::warn!(message_id = "Lp4xWb9H", ?error, "the QUIC socket has no peer"),
    }
}

#[cfg(not(all(target_os = "macos", feature = "connected-udp")))]
impl RelayEndpoint {
    fn new(config: quinn::EndpointConfig, udp: std::net::UdpSocket, runtime: Arc<dyn quinn::Runtime>, small_udp_payload: bool) -> io::Result<Self> {
        let socket = Arc::new(std::sync::Mutex::new(udp.try_clone()?));
        Ok(Self { endpoint: quinn::Endpoint::new(config, None, udp, runtime)?, small_udp_payload, socket })
    }

    /// Moves the endpoint to `udp`.
    pub fn rebind(&self, udp: std::net::UdpSocket, _relay: SocketAddr) -> io::Result<()> {
        let socket = udp.try_clone()?;
        self.endpoint.rebind(udp)?;
        *self.socket.lock().unwrap() = socket;
        Ok(())
    }

    /// Sets the send buffer of the socket that the endpoint uses now (P68). A failure changes nothing.
    pub fn set_send_buffer(&self, request: usize) {
        let _ = socket2::SockRef::from(&*self.socket.lock().unwrap()).set_send_buffer_size(request);
    }

    #[cfg(test)]
    pub fn send_buffer(&self) -> usize {
        socket2::SockRef::from(&*self.socket.lock().unwrap()).send_buffer_size().unwrap()
    }

    /// Nothing: the socket has no peer.
    pub fn connect_socket(&self, _relay: SocketAddr) -> Option<AbortOnDrop> {
        None
    }

    /// A new socket on the same interface, when the socket that the endpoint uses has a fixed address that macOS does
    /// not select any more (Ombra patch P74): the sends of the old socket fail then. `None`: the socket is good.
    #[cfg(target_os = "macos")]
    pub fn socket_for_the_address_of_now(&self) -> Option<std::net::UdpSocket> {
        let (local, index) = {
            let socket = self.socket.lock().unwrap();
            let local = *socket2::SockRef::from(&*socket).local_addr().ok()?.as_socket_ipv4()?.ip();
            // Without a fixed address there is nothing to ask the kernel.
            if local.is_unspecified() {
                return None;
            }
            (local, socket2::SockRef::from(&*socket).device_index_v4().ok()??)
        };
        let address = address_to_move_to(local, source_address(index, ANY_INTERNET_HOST))?;
        // On macOS a socket needs only the index of its interface.
        let interface = NetworkInterface { name: String::new(), index: u32::from(index).try_into().ok()?, network_handle: 0, mtu_hint: None };
        new_udp_at(Some(&interface), address).ok()
    }
}

pub fn new_quic(udp: std::net::UdpSocket, mtu: Option<u16>, force_small_mtu: bool) -> anyhow::Result<RelayEndpoint> {
    let runtime = quinn::default_runtime().context("no quinn runtime found")?;
    let mut endpoint_config = quinn::EndpointConfig::default();
    let small_udp_payload = small_udp_payload(mtu, force_small_mtu);
    if small_udp_payload {
        match force_small_mtu {
            true => tracing::info!(
                message_id = "kq0AuTsT",
                "forcing relay to use small UDP payload due to small MTU experimental flag being set"
            ),
            false => tracing::info!(
                message_id = "TF51QUHb",
                mtu,
                "forcing relay to use small UDP payload due to low network MTU"
            ),
        }
        // TODO: Remove once relays does MTU discovery https://linear.app/soveng/issue/OBS-3201/replace-client-side-max-udp-payload-size-constraint-with-relay-side
        endpoint_config
            // A less conservative udp payload size could be calculated as `mtu - IPV4_UDP_OVERHEAD`, but:
            // - this is an uncommon case (for networks with very low MTU)
            // - packet size distribution tends to be bimodal, the exact fragmentation threshold doesn't matter much
            // - technically QUIC and IP overhead aren't fixed
            // - this will be removed once the relay supports MTU discovery
            // - 1200 is the hard lower limit for QUIC and easily fits WG fragments and has the best compatibility with low-MTU network environments
            .max_udp_payload_size(1200)
            .context("invalid max_udp_payload_size")?;
    }
    Ok(RelayEndpoint::new(endpoint_config, udp, runtime, small_udp_payload)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn udp_socket_buffers_are_larger_than_the_default() {
        let default = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP)).unwrap();
        let tuned = Socket::from(new_udp(None).unwrap());
        assert!(tuned.recv_buffer_size().unwrap() > default.recv_buffer_size().unwrap());
        assert!(tuned.send_buffer_size().unwrap() > default.send_buffer_size().unwrap());
    }

    #[cfg(target_os = "macos")]
    fn loopback_interface() -> NetworkInterface {
        // SAFETY: the name is a C string.
        let index = unsafe { libc::if_nametoindex(c"lo0".as_ptr()) };
        NetworkInterface { name: "lo0".into(), index: index.try_into().unwrap(), network_handle: 0, mtu_hint: None }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_source_address_is_the_one_that_the_kernel_selects_on_the_interface() {
        let local = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9);
        assert_eq!(source_address(loopback_interface().index.into(), local), Some(Ipv4Addr::LOCALHOST));
    }

    #[cfg(all(target_os = "macos", not(feature = "connected-udp")))]
    #[test]
    fn a_socket_moves_only_from_a_fixed_address_that_is_not_the_one_of_now() {
        let (old, new) = (Ipv4Addr::new(198, 51, 100, 7), Ipv4Addr::new(198, 51, 100, 8));
        assert_eq!(address_to_move_to(old, Some(new)), Some(new));
        assert_eq!(address_to_move_to(old, Some(old)), None);
        // No network now: the address can come back, and a new socket would have none.
        assert_eq!(address_to_move_to(old, None), None);
        assert_eq!(address_to_move_to(Ipv4Addr::UNSPECIFIED, Some(new)), None);
    }

    /// The loopback interface has no route to the internet, so macOS selects no address there.
    #[cfg(all(target_os = "macos", not(feature = "connected-udp")))]
    #[tokio::test]
    async fn an_endpoint_whose_socket_is_good_gets_no_new_socket() {
        for address in [Ipv4Addr::LOCALHOST, Ipv4Addr::UNSPECIFIED] {
            let endpoint = new_quic(new_udp_at(Some(&loopback_interface()), address).unwrap(), None, false).unwrap();
            assert!(endpoint.socket_for_the_address_of_now().is_none());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_udp_socket_takes_a_fixed_address_and_falls_back_to_none() {
        let fixed = new_udp_at(Some(&loopback_interface()), Ipv4Addr::LOCALHOST).unwrap();
        assert_eq!(fixed.local_addr().unwrap().ip(), Ipv4Addr::LOCALHOST);
        // An address that this Mac does not have, as one that went away after the question.
        let gone = new_udp_at(Some(&loopback_interface()), Ipv4Addr::new(192, 0, 2, 7)).unwrap();
        assert!(gone.local_addr().unwrap().ip().is_unspecified());
        assert_ne!(gone.local_addr().unwrap().port(), 0);
    }

    /// The loopback interface has no route to the internet.
    #[cfg(target_os = "macos")]
    #[test]
    fn an_interface_without_a_route_has_no_source_address_and_its_socket_has_no_fixed_address() {
        assert_eq!(source_address(loopback_interface().index.into(), ANY_INTERNET_HOST), None);
        let socket = new_udp(Some(&loopback_interface())).unwrap();
        assert!(socket.local_addr().unwrap().ip().is_unspecified());
        assert_ne!(socket.local_addr().unwrap().port(), 0);
    }

    #[test]
    fn the_quic_send_buffer_follows_the_rate_between_its_limits() {
        const MBIT: u64 = 1_000_000 / 8;
        assert_eq!(quic_send_buffer(0), QUIC_SEND_BUFFER_MIN);
        assert_eq!(quic_send_buffer(8 * MBIT), QUIC_SEND_BUFFER_MIN);
        // 0.25 s of data in the two times of the request that Linux gives.
        let at_20 = quic_send_buffer(20 * MBIT);
        assert_eq!(at_20, 312_500);
        assert_eq!(2 * at_20 as u64 * 1000 / (20 * MBIT), 250);
        // The size of before at the rates where a smaller one cost rate on the phone.
        assert_eq!(quic_send_buffer(135 * MBIT), UDP_SEND_BUFFER_SIZE);
        assert_eq!(quic_send_buffer(u64::MAX), UDP_SEND_BUFFER_SIZE);
    }

    fn interface(network_handle: u64, mtu_hint: Option<u16>) -> NetworkInterface {
        NetworkInterface { name: "wlan0".into(), index: PositiveU31::try_from(3).unwrap(), network_handle, mtu_hint }
    }

    #[test]
    fn the_mtu_hint_counts_when_it_is_smaller_or_the_only_one() {
        // CLAT on an IPv6-only network: the hint has the smaller MTU of the `v4-` interface.
        assert_eq!(interface(1, Some(1480)).decision_mtu(Some(1500)), Some(1480));
        assert_eq!(interface(1, Some(1500)).decision_mtu(Some(1400)), Some(1400));
        assert_eq!(interface(1, Some(1280)).decision_mtu(None), Some(1280));
        assert_eq!(interface(1, None).decision_mtu(Some(1500)), Some(1500));
        assert_eq!(interface(1, None).decision_mtu(None), None);
    }

    #[test]
    fn another_mtu_hint_is_the_same_network() {
        assert!(interface(1, Some(1500)).same_network(&interface(1, Some(1280))));
        assert!(interface(1, None).same_network(&interface(1, Some(1280))));
        assert!(!interface(1, None).same_network(&interface(2, None)));
        let other_interface = NetworkInterface { name: "rmnet0".into(), ..interface(1, None) };
        assert!(!interface(1, None).same_network(&other_interface));
    }

    #[test]
    fn network_interface_json_without_the_new_fields_decodes() {
        let json = serde_json::json!({"name": "wlan0", "index": 3});
        assert_eq!(serde_json::from_value::<NetworkInterface>(json).unwrap(), interface(0, None));
    }
}
