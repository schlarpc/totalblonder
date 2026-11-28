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
    /// Flushes buffered output (files).
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A UDP socket bound to an optional local interface address. The socket is non-blocking from
/// its creation: when the transmit queue of the interface is full, [`Sink::send`] returns
/// [`io::ErrorKind::WouldBlock`] at once and the datagram is dropped.
pub struct UdpSink {
    sock: Socket,
    dest: SockAddr,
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
            sock,
            dest: SockAddr::from(dest),
        })
    }
}

impl Sink for UdpSink {
    fn send(&mut self, datagram: &[u8]) -> io::Result<()> {
        self.sock.send_to(datagram, &self.dest).map(|_| ())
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
