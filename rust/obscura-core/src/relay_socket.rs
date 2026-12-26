//! The QUIC socket of Ombra Mac, connected to the relay (Ombra patch P62, cargo feature `connected-udp`).
//!
//! On a socket without a peer, macOS looks up the route and the policies for each packet that goes out. After `connect`
//! it does this one time, and the client needs about 40 % less CPU for each GB of an upload (PF-4 of Ombra Mac,
//! `docs/research/m5-performance.md`). The kernel also drops the packets of all other addresses before this process
//! gets them. Only public system calls.
//!
//! The relay race uses one socket for all relays, so the socket gets its peer after the race (`RelayEndpoint` in
//! `net.rs`). Until then it works as the socket of quinn.
//!
//! A connected socket shows errors that a socket without a peer does not show. None of them may stop the tunnel, because
//! only the liveness check decides if it is dead:
//! - `ENOBUFS`: the queue of the interface is full, and the kernel took no packet (PF-25). For quinn this is "not
//!   writable now", so the packets wait and are not lost.
//! - The errors of ICMP answers, which anyone on the path can send (PF-26): the packet goes out again one time, and a
//!   receive goes on.
//! - `EADDRNOTAVAIL`: the local address is gone (PF-27). The packet is lost, as on a dead path. The network monitor gives
//!   the core a new network, and the tunnel moves to a new socket.

use quinn::udp::{EcnCodepoint, RecvMeta, Transmit, UdpSocketState};
use quinn::{AsyncUdpSocket, UdpPoller};
use socket2::SockRef;
use static_assertions::const_assert;
use std::io::{self, IoSliceMut};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};
use std::time::Duration;
use tokio::io::Interest;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use tokio_util::sync::ReusableBoxFuture;

/// How many packets quinn makes in one step. It is also the largest number that quinn takes.
const MAX_SEGMENTS: usize = 10;

/// The longest wait before the next try after a full queue. The kernel tells the end of the pause, but not in each case
/// that gives `ENOBUFS`, and without a limit such a case would stop the tunnel.
const BLOCKED_RETRY: Duration = Duration::from_millis(2);

/// The end of the last packet of a transmit: its AEAD tag, which no other packet has.
type Tag = [u8; 16];

#[derive(Debug)]
pub struct RelaySocket {
    io: UdpSocket,
    state: UdpSocketState,
    /// Set after `connect`: from then on, the kernel takes no packet with an address.
    peer: OnceLock<SocketAddr>,
    /// The last send found no room.
    blocked: AtomicBool,
    /// tokio takes the socket as not writable since a send without room, and got no event of the kernel after it. The event
    /// may never come, so until then the sends do not ask tokio.
    no_event: AtomicBool,
    /// The transmit that the kernel took only in part, and how many of its packets are out. quinn gives the same
    /// transmit again.
    partial: Mutex<Option<(Tag, usize)>>,
    /// The errors of the next sends of a test.
    #[cfg(test)]
    faults: Mutex<std::collections::VecDeque<Option<i32>>>,
}

impl RelaySocket {
    /// Only inside the tokio runtime.
    pub fn new(socket: std::net::UdpSocket) -> io::Result<Self> {
        Ok(Self {
            // It also makes the socket non-blocking.
            state: UdpSocketState::new((&socket).into())?,
            io: UdpSocket::from_std(socket)?,
            peer: OnceLock::new(),
            blocked: AtomicBool::new(false),
            no_event: AtomicBool::new(false),
            partial: Mutex::new(None),
            #[cfg(test)]
            faults: Mutex::default(),
        })
    }

    /// Sends to `peer` only, and receives from it only. The local port stays the same. A packet that another thread sends
    /// during this call can be lost.
    pub fn connect(&self, peer: SocketAddr) -> io::Result<()> {
        if self.peer.get().is_some() {
            return Ok(());
        }
        let socket = SockRef::from(&self.io);
        // Without an interface, `connect` takes the default route of this moment, and this can be our own tunnel (PF-7).
        if socket.device_index_v4()?.is_none() && !peer.ip().is_loopback() {
            return Err(io::Error::other("the socket has no interface"));
        }
        socket.connect(&peer.into())?;
        let _ = self.peer.set(peer);
        Ok(())
    }

    #[cfg(test)]
    pub fn peer(&self) -> Option<SocketAddr> {
        self.peer.get().copied()
    }

    /// The results of the next sends: an `errno`, or `None` for a real send.
    #[cfg(test)]
    pub fn add_faults(&self, faults: impl IntoIterator<Item = Option<i32>>) {
        self.faults.lock().unwrap().extend(faults);
    }

    /// Sends the packets of `transmit` that are not out. `WouldBlock`: there is no room for the rest.
    fn send(&self, transmit: &Transmit) -> io::Result<()> {
        let size = transmit.segment_size.unwrap_or(transmit.contents.len()).max(1);
        let Some(&peer) = self.peer.get() else {
            // Also after a move to a network where `connect` failed, with packets that quinn made for the old socket.
            return transmit.contents.chunks(size).try_for_each(|contents| {
                self.state
                    .send((&self.io).into(), &Transmit { contents, segment_size: None, ..*transmit })
            });
        };
        if transmit.destination != peer {
            return Ok(()); // The last words to a relay that lost the race.
        }
        let tag = transmit.contents.last_chunk::<16>().copied().unwrap_or_default();
        let out = self
            .partial
            .lock()
            .unwrap()
            .take()
            .map_or(0, |(partial, out)| if partial == tag { out } else { 0 });
        for (index, packet) in transmit.contents.chunks(size).enumerate().skip(out) {
            let mut result = self.send_packet(transmit.ecn, packet);
            if result
                .as_ref()
                .is_err_and(|error| !is_full(error) && error.raw_os_error() != Some(libc::EMSGSIZE))
            {
                // It can be the error of an ICMP answer to an earlier packet. The kernel tells it one time, and did not send.
                result = self.send_packet(transmit.ecn, packet);
            }
            match result {
                Err(error) if is_full(&error) => {
                    *self.partial.lock().unwrap() = Some((tag, index));
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                // The packet is larger than the interface takes: a probe of the MTU discovery.
                Err(error) if error.raw_os_error() != Some(libc::EMSGSIZE) => rate_limited_log!(
                    Duration::from_secs(60),
                    tracing::warn!(message_id = "Rw3nKe7T", ?error, "a packet for the relay was not sent")
                ),
                Ok(()) | Err(_) => {}
            }
        }
        Ok(())
    }

    /// One `sendmsg` without an address, with the ECN bits.
    fn send_packet(&self, ecn: Option<EcnCodepoint>, packet: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        if let Some(Some(errno)) = self.faults.lock().unwrap().pop_front() {
            return Err(io::Error::from_raw_os_error(errno));
        }
        let mut data = libc::iovec { iov_base: packet.as_ptr().cast_mut().cast(), iov_len: packet.len() };
        let mut control = TosMessage::new(ecn);
        // SAFETY: the type has only numbers and pointers, so zeros are a valid value. Without a name, the peer counts.
        let mut message: libc::msghdr = unsafe { std::mem::zeroed() };
        (message.msg_iov, message.msg_iovlen) = (&raw mut data, 1);
        if ecn.is_some() {
            (message.msg_control, message.msg_controllen) = ((&raw mut control).cast(), TosMessage::LENGTH);
        }
        loop {
            // SAFETY: `message` points to `data`, `packet` and `control`, which live during the call. The kernel only reads
            // them.
            if unsafe { libc::sendmsg(self.io.as_raw_fd(), &raw const message, 0) } >= 0 {
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    /// Waits until the next send can work.
    async fn writable(self: Arc<Self>) -> io::Result<()> {
        if self.blocked.load(Ordering::Relaxed) {
            let Ok(result) = timeout(BLOCKED_RETRY, self.io.writable()).await else {
                return Ok(());
            };
            self.no_event.store(false, Ordering::Relaxed);
            return result;
        }
        if self.no_event.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.io.writable().await
    }
}

/// The interface or the socket has no room now.
fn is_full(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::WouldBlock || error.raw_os_error() == Some(libc::ENOBUFS)
}

/// The control message with the TOS byte of a packet.
#[repr(C)]
struct TosMessage {
    header: libc::cmsghdr,
    tos: libc::c_int,
}

const_assert!(size_of::<TosMessage>() == 16 && size_of::<libc::cmsghdr>() == 12);

impl TosMessage {
    const LENGTH: libc::socklen_t = 16;

    fn new(ecn: Option<EcnCodepoint>) -> Self {
        let tos = match ecn {
            Some(EcnCodepoint::Ect0) => 0b10,
            Some(EcnCodepoint::Ect1) => 0b01,
            Some(EcnCodepoint::Ce) => 0b11,
            None => 0,
        };
        Self {
            header: libc::cmsghdr { cmsg_len: Self::LENGTH, cmsg_level: libc::IPPROTO_IP, cmsg_type: libc::IP_TOS },
            tos,
        }
    }
}

impl AsyncUdpSocket for RelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable { wait: ReusableBoxFuture::new(self.clone().writable()), socket: self })
    }

    fn try_send(&self, transmit: &Transmit) -> io::Result<()> {
        let result = if self.no_event.load(Ordering::Relaxed) {
            self.send(transmit)
        } else {
            let result = self.io.try_io(Interest::WRITABLE, || self.send(transmit));
            self.no_event.store(result.is_err(), Ordering::Relaxed);
            result
        };
        self.blocked.store(result.is_err(), Ordering::Relaxed);
        result
    }

    /// As the socket of quinn: each error except "nothing there" ends only this try. The kernel tells an error one time.
    fn poll_recv(&self, cx: &mut Context, buffers: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        loop {
            ready!(self.io.poll_recv_ready(cx))?;
            let receive = || self.state.recv((&self.io).into(), buffers, meta);
            if let Ok(count) = self.io.try_io(Interest::READABLE, receive) {
                return Poll::Ready(Ok(count));
            }
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }

    fn max_transmit_segments(&self) -> usize {
        MAX_SEGMENTS
    }

    fn max_receive_segments(&self) -> usize {
        self.state.gro_segments()
    }

    fn may_fragment(&self) -> bool {
        self.state.may_fragment()
    }
}

/// The wait of one connection for a socket that is writable. Each one has its own waker.
#[derive(Debug)]
struct Writable {
    socket: Arc<RelaySocket>,
    wait: ReusableBoxFuture<'static, io::Result<()>>,
}

impl UdpPoller for Writable {
    fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        let result = ready!(self.wait.poll(cx));
        // quinn calls this again for each transmit.
        let next = self.socket.clone().writable();
        self.wait.set(next);
        Poll::Ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use tokio::time::sleep;

    fn local_socket() -> std::net::UdpSocket {
        std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap()
    }

    fn transmit(destination: SocketAddr, contents: &[u8], segment_size: Option<usize>) -> Transmit<'_> {
        Transmit { destination, ecn: Some(EcnCodepoint::Ect0), contents, segment_size, src_ip: None }
    }

    /// As a connection of quinn: a new socket of tokio is not writable until its first event.
    async fn send(socket: &Arc<RelaySocket>, transmit: &Transmit<'_>) {
        let mut poller = socket.clone().create_io_poller();
        loop {
            std::future::poll_fn(|cx| poller.as_mut().poll_writable(cx)).await.unwrap();
            match socket.try_send(transmit) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                result => return result.unwrap(),
            }
        }
    }

    fn relay_socket(socket: std::net::UdpSocket) -> Arc<RelaySocket> {
        Arc::new(RelaySocket::new(socket).unwrap())
    }

    /// The next datagram of the socket.
    async fn receive(socket: &RelaySocket) -> Vec<u8> {
        let mut buffer = [0; 2048];
        let mut meta = [RecvMeta::default()];
        let count = std::future::poll_fn(|cx| socket.poll_recv(cx, &mut [IoSliceMut::new(&mut buffer)], &mut meta)).await;
        assert_eq!(count.unwrap(), 1);
        buffer[..meta[0].len].to_vec()
    }

    /// Each segment is one packet with the ECN bits, and the kernel gives us only the packets of the peer.
    #[tokio::test]
    async fn it_talks_only_to_its_peer() {
        let (relay, stranger) = (relay_socket(local_socket()), local_socket());
        let relay_addr = relay.local_addr().unwrap();
        let socket = relay_socket(local_socket());
        let addr = socket.local_addr().unwrap();
        socket.connect(relay_addr).unwrap();
        assert_eq!(socket.local_addr().unwrap(), addr, "the port stays");

        // For another relay: no error, and nothing goes out.
        send(&socket, &transmit(stranger.local_addr().unwrap(), b"to a loser", None)).await;
        send(&socket, &transmit(relay_addr, b"onetwothree", Some(3))).await;
        let mut buffer = [0; 2048];
        let mut meta = [RecvMeta::default()];
        for expected in ["one", "two", "thr", "ee"] {
            std::future::poll_fn(|cx| relay.poll_recv(cx, &mut [IoSliceMut::new(&mut buffer)], &mut meta))
                .await
                .unwrap();
            assert_eq!(&buffer[..meta[0].len], expected.as_bytes());
            assert_eq!((meta[0].addr, meta[0].ecn), (addr, Some(EcnCodepoint::Ect0)));
        }
        stranger.set_nonblocking(true).unwrap();
        assert_eq!(stranger.recv(&mut buffer).unwrap_err().kind(), io::ErrorKind::WouldBlock);

        stranger.send_to(b"from a stranger", addr).unwrap();
        send(&relay, &transmit(addr, b"from the relay", None)).await;
        assert_eq!(receive(&socket).await, b"from the relay");
    }

    /// The kernel can end the pause without an event. Then the time ends the wait, and the later sends do not wait at all.
    #[tokio::test]
    async fn a_full_queue_without_an_event_stops_nothing() {
        let relay = relay_socket(local_socket());
        let relay_addr = relay.local_addr().unwrap();
        let socket = relay_socket(local_socket());
        socket.connect(relay_addr).unwrap();
        // The kernel takes "a" and "b" of the first transmit, then has no room two times.
        socket.add_faults([None, None, Some(libc::ENOBUFS), Some(libc::ENOBUFS)]);
        let sends = async {
            // The tag is the end of the transmit, so the contents must be long enough for one.
            send(&socket, &transmit(relay_addr, &[[b'a'; 8], [b'b'; 8], [b'c'; 8]].concat(), Some(8))).await;
            send(&socket, &transmit(relay_addr, &[b'd'; 16], None)).await;
        };
        timeout(Duration::from_secs(1), sends).await.expect("the wait has no end");
        for (expected, length) in [(b'a', 8), (b'b', 8), (b'c', 8), (b'd', 16)] {
            assert_eq!(receive(&relay).await, vec![expected; length], "each packet one time, in order");
        }
    }

    /// PF-26: a real ICMP answer. The socket works again when the relay is back.
    #[tokio::test]
    async fn an_icmp_answer_stops_nothing() {
        let relay = local_socket();
        let relay_addr = relay.local_addr().unwrap();
        let socket = relay_socket(local_socket());
        let addr = socket.local_addr().unwrap();
        socket.connect(relay_addr).unwrap();
        drop(relay);
        for _ in 0..5 {
            send(&socket, &transmit(relay_addr, b"lost", None)).await;
            assert!(
                timeout(Duration::from_millis(20), receive(&socket)).await.is_err(),
                "an error or a packet"
            );
        }
        // The answer to the last packet of the loop: the next send gets this error, and the packet must still go out.
        send(&socket, &transmit(relay_addr, b"lost", None)).await;
        sleep(Duration::from_millis(20)).await;
        let relay = std::net::UdpSocket::bind(relay_addr).unwrap();
        relay.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        send(&socket, &transmit(relay_addr, b"again", None)).await;
        let mut buffer = [0; 16];
        assert_eq!(relay.recv(&mut buffer).unwrap(), 5);
        relay.send_to(b"answer", addr).unwrap();
        assert_eq!(receive(&socket).await, b"answer");
    }

    /// Without `IP_BOUND_IF`, the route can go into our own tunnel (PF-7).
    #[tokio::test]
    async fn without_an_interface_it_takes_no_peer_on_the_network() {
        let socket = relay_socket(std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).unwrap());
        assert!(socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9).into()).is_err());
        assert_eq!(socket.peer(), None);
    }
}
