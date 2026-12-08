//! Where datagrams go: a UDP socket (unicast or multicast, with an explicit outgoing interface
//! and TTL; SPEC §4.2), a file (for tests and recordings), or nowhere.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{Ipv4Addr, SocketAddrV4};

use socket2::{Domain, Protocol, SockAddr, Socket, Type};

/// A destination for datagrams. Sending must not wait for the network: the pacer thread of an
/// interface sends for all its carriers, and a send that waits makes every one of them late.
/// A sink that cannot take a datagram now drops it and returns an error, which the pacer
/// counts; the pacer does not offer the datagram again.
pub trait Sink: Send {
    /// Sends one datagram, or drops it and says why.
    fn send(&mut self, datagram: &[u8]) -> io::Result<()>;
    /// Sends one datagram at `at` (the kernel's `CLOCK_MONOTONIC`, ns), if the sink is
    /// [`Sink::timed`]; at once otherwise.
    fn send_at(&mut self, datagram: &[u8], _at: Option<u64>) -> io::Result<()> {
        self.send(datagram)
    }
    /// The sink sends each datagram at the time [`Sink::send_at`] is given: it may be handed
    /// datagrams ahead of time.
    fn timed(&self) -> bool {
        false
    }
    /// Flushes buffered output (files).
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
    /// Whether what is sent here has no time of its own (a file): a datagram that the pacer
    /// comes to late is then written all the same, where one for a receiver is left out
    /// (it would arrive in a burst). A file with datagrams left out is a stream with holes
    /// that the stream never had.
    fn untimed(&self) -> bool {
        false
    }
}

/// A UDP socket bound to an optional local interface address. The socket is non-blocking from
/// its creation: when the transmit queue of the interface is full, [`Sink::send`] returns
/// [`io::ErrorKind::WouldBlock`] at once and the datagram is dropped.
pub struct UdpSink {
    /// (shared with its [`TtlHandle`]s, which do not keep it open)
    sock: std::sync::Arc<Socket>,
    dest: SockAddr,
    dest_v4: SocketAddrV4,
    iface: Option<Ipv4Addr>,
    /// The socket has `SO_TXTIME` and its interface the queue that honors it.
    timed: bool,
}

/// Why a socket cannot send at given times ([`UdpSink::timed_by_the_kernel`]).
#[derive(Debug, thiserror::Error)]
pub enum TimedError {
    /// The sink has no interface address to look the queue up by.
    #[error("no interface address is configured for the carrier")]
    NoInterface,
    /// The interface's queueing discipline does not send at a packet's transmit time.
    #[error(
        "interface {name} has queueing discipline {found:?}, not fq \
         (tc qdisc replace dev {name} root fq)"
    )]
    Qdisc {
        /// The interface.
        name: String,
        /// Its queueing disciplines.
        found: Vec<String>,
    },
    /// A system call failed.
    #[error("{0}")]
    Sys(#[from] io::Error),
}

/// Now, and the kernel's `CLOCK_MONOTONIC` now in nanoseconds: the clock of the transmit
/// times ([`Sink::send_at`]). `Instant` is that clock on Linux but does not show its value.
pub fn monotonic_now() -> Option<(std::time::Instant, u64)> {
    let a = std::time::Instant::now();
    let t = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    let b = std::time::Instant::now();
    let ns = u64::try_from(t.tv_sec).ok()? * 1_000_000_000 + u64::try_from(t.tv_nsec).ok()?;
    // (the reading lies between the two instants: take the middle)
    Some((a + (b - a) / 2, ns))
}

impl UdpSink {
    /// A socket sending to `dest`. For a multicast destination, `iface` selects the outgoing
    /// interface by address (`IP_MULTICAST_IF`) and `ttl` the multicast TTL; loopback of our
    /// own multicast is turned off. For unicast, `iface` binds the source address.
    pub fn new(dest: SocketAddrV4, iface: Option<Ipv4Addr>, ttl: u32) -> io::Result<Self> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        // Never wait in a send (see [`Sink`]). Without this the socket cannot be used.
        sock.set_nonblocking(true)?;
        // How much the kernel may hold for this socket before a send is refused.
        let _ = sock.set_send_buffer_size(1 << 20);
        if dest.ip().is_multicast() {
            if let Some(a) = iface {
                sock.set_multicast_if_v4(&a)?;
            }
            sock.set_multicast_ttl_v4(ttl)?;
            sock.set_multicast_loop_v4(false)?;
        } else if let Some(a) = iface {
            sock.bind(&SockAddr::from(SocketAddrV4::new(a, 0)))?;
        }
        Ok(UdpSink {
            sock: std::sync::Arc::new(sock),
            dest: SockAddr::from(dest),
            dest_v4: dest,
            iface,
            timed: false,
        })
    }

    /// Has the kernel send each datagram at the transmit time it is given with
    /// (`SO_TXTIME`), which takes the `fq` queueing discipline on the outgoing interface: any
    /// other sends a datagram as soon as it has it, and datagrams handed over ahead of time
    /// would leave in bursts. So the interface's queue is looked at first, and the socket is
    /// left as it was when it is not `fq`.
    pub fn timed_by_the_kernel(&mut self) -> Result<(), TimedError> {
        let addr = self.iface.ok_or(TimedError::NoInterface)?;
        let (name, kinds) = crate::qdisc::of_address(addr)?;
        // `mq` only hands out to one queue for each of the device's transmit queues.
        if kinds.is_empty() || kinds.iter().any(|k| k != "fq" && k != "mq") {
            return Err(TimedError::Qdisc { name, found: kinds });
        }
        rustix::net::sockopt::set_txtime(
            &*self.sock,
            rustix::time::ClockId::Monotonic,
            rustix::net::TxTimeFlags::empty(),
        )
        .map_err(io::Error::from)?;
        self.timed = true;
        Ok(())
    }

    /// A handle that changes the multicast TTL of this sink's socket while the sink sends
    /// from another thread (a reload's `multicast_ttl`); `None` for a unicast destination,
    /// which has none. The handle does not keep the socket open: once the sink is gone it
    /// changes nothing.
    pub fn ttl_handle(&self) -> Option<TtlHandle> {
        self.dest_v4
            .ip()
            .is_multicast()
            .then(|| TtlHandle(std::sync::Arc::downgrade(&self.sock)))
    }
}

/// The multicast TTL of a [`UdpSink`]'s socket, changed from another thread
/// ([`UdpSink::ttl_handle`]): `setsockopt` on the socket the sink sends on, which the kernel
/// applies to the datagrams sent after it.
#[derive(Debug, Clone)]
pub struct TtlHandle(std::sync::Weak<Socket>);

impl TtlHandle {
    /// Sets the TTL of the datagrams sent from now on. `None`: the sink is gone.
    pub fn set(&self, ttl: u32) -> Option<io::Result<()>> {
        self.0.upgrade().map(|s| s.set_multicast_ttl_v4(ttl))
    }

    /// The TTL the socket has now. `None`: the sink is gone.
    pub fn get(&self) -> Option<io::Result<u32>> {
        self.0.upgrade().map(|s| s.multicast_ttl_v4())
    }
}

impl Sink for UdpSink {
    fn send(&mut self, datagram: &[u8]) -> io::Result<()> {
        self.sock.send_to(datagram, &self.dest).map(|_| ())
    }

    fn send_at(&mut self, datagram: &[u8], at: Option<u64>) -> io::Result<()> {
        let Some(at) = at.filter(|_| self.timed) else {
            return self.send(datagram);
        };
        use rustix::net::{SendAncillaryBuffer, SendAncillaryMessage, SendFlags};
        let mut space = [std::mem::MaybeUninit::<u8>::uninit(); rustix::cmsg_space!(TxTime(1))];
        let mut cmsg = SendAncillaryBuffer::new(&mut space);
        if !cmsg.push(SendAncillaryMessage::TxTime(at)) {
            return self.send(datagram);
        }
        rustix::net::sendmsg_addr(
            &*self.sock,
            &self.dest_v4,
            &[io::IoSlice::new(datagram)],
            &mut cmsg,
            SendFlags::DONTWAIT,
        )
        .map(|_| ())
        .map_err(io::Error::from)
    }

    fn timed(&self) -> bool {
        self.timed
    }
}

/// A file of raw TS packets (the RTP header, if any, is left out so the file is plain TS).
pub struct FileSink {
    w: BufWriter<File>,
    skip: usize,
}

impl FileSink {
    /// Writes to `file`, dropping `skip` header bytes of each datagram (12 for RTP).
    pub fn new(file: File, skip: usize) -> Self {
        FileSink {
            w: BufWriter::with_capacity(1 << 20, file),
            skip,
        }
    }
}

impl Sink for FileSink {
    fn send(&mut self, datagram: &[u8]) -> io::Result<()> {
        self.w.write_all(datagram.get(self.skip..).unwrap_or(&[]))
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
    fn untimed(&self) -> bool {
        true
    }
}

/// Discards everything.
pub struct NullSink;

impl Sink for NullSink {
    fn send(&mut self, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;
    use std::time::Duration;

    /// A multicast sink's TTL changes while it is the sender's: the handle sets the socket's
    /// `IP_MULTICAST_TTL`, which the sink sends with from then on; once the sink is dropped
    /// the handle changes nothing and keeps no socket open. A unicast sink has no handle.
    #[test]
    fn a_ttl_handle_changes_the_sink_s_socket_and_dies_with_it() {
        let dest = SocketAddrV4::new(Ipv4Addr::new(239, 1, 1, 9), 5000);
        let sink = UdpSink::new(dest, None, 1).unwrap();
        let h = sink.ttl_handle().unwrap();
        assert_eq!(h.get().unwrap().unwrap(), 1);
        h.set(16).unwrap().unwrap();
        assert_eq!(sink.sock.multicast_ttl_v4().unwrap(), 16);
        assert_eq!(h.get().unwrap().unwrap(), 16);
        drop(sink);
        assert!(h.set(4).is_none() && h.get().is_none());
        let unicast = UdpSink::new(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000), None, 1).unwrap();
        assert!(unicast.ttl_handle().is_none());
    }

    fn local(rx: &UdpSocket) -> SocketAddrV4 {
        match rx.local_addr().unwrap() {
            std::net::SocketAddr::V4(a) => a,
            a => panic!("{a}"),
        }
    }

    #[test]
    fn a_udp_sink_never_blocks() {
        let rx = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        rx.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        for iface in [None, Some(Ipv4Addr::LOCALHOST)] {
            let mut sink = UdpSink::new(local(&rx), iface, 1).unwrap();
            // O_NONBLOCK is on the socket itself, so no send through it can wait.
            assert!(sink.sock.nonblocking().unwrap());
            sink.send(&[0x47; 1316]).unwrap();
            let mut buf = [0u8; 2048];
            assert_eq!(rx.recv(&mut buf).unwrap(), 1316);
            assert_eq!(buf[..1316], [0x47; 1316]);
        }
    }
}
