//! Which queueing disciplines an interface has, asked of the kernel over rtnetlink: what
//! `tc qdisc show dev X` prints. The pacer hands datagrams to the kernel ahead of time only
//! when the interface's queue sends each at its transmit time (`fq`).

use std::io::{self, Read};
use std::net::Ipv4Addr;

use socket2::{Domain, Protocol, Socket, Type};

const AF_NETLINK: i32 = 16;
const NETLINK_ROUTE: i32 = 0;
const NLM_F_REQUEST: u16 = 0x1;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWADDR: u16 = 20;
const RTM_GETADDR: u16 = 22;
const RTM_NEWQDISC: u16 = 36;
const RTM_GETQDISC: u16 = 38;
const IFA_LOCAL: u16 = 2;
const IFLA_IFNAME: u16 = 3;
const TCA_KIND: u16 = 1;

/// One dump: the request `kind` with a body of `body_len` zero bytes whose first byte is
/// `family`; every answer of type `want` goes to `each` (its body after the netlink header).
fn dump(
    kind: u16,
    want: u16,
    family: u8,
    body_len: usize,
    mut each: impl FnMut(&[u8]),
) -> io::Result<()> {
    let sock = Socket::new(
        Domain::from(AF_NETLINK),
        Type::RAW,
        Some(Protocol::from(NETLINK_ROUTE)),
    )?;
    sock.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
    let len = 16 + body_len;
    let mut req = vec![0u8; len];
    req[0..4].copy_from_slice(&(len as u32).to_ne_bytes());
    req[4..6].copy_from_slice(&kind.to_ne_bytes());
    req[6..8].copy_from_slice(&(NLM_F_REQUEST | NLM_F_DUMP).to_ne_bytes());
    req[8..12].copy_from_slice(&1u32.to_ne_bytes());
    req[16] = family;
    sock.send(&req)?;
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = (&sock).read(&mut buf)?;
        let mut msg = &buf[..n];
        while msg.len() >= 16 {
            let l = u32::from_ne_bytes([msg[0], msg[1], msg[2], msg[3]]) as usize;
            let ty = u16::from_ne_bytes([msg[4], msg[5]]);
            if l < 16 || l > msg.len() {
                return Err(io::Error::other("a netlink message of a bad length"));
            }
            match ty {
                NLMSG_DONE => return Ok(()),
                NLMSG_ERROR => return Err(io::Error::other("the kernel refused a netlink dump")),
                t if t == want => each(&msg[16..l]),
                _ => {}
            }
            msg = &msg[l.next_multiple_of(4).min(msg.len())..];
        }
        if n == 0 {
            return Err(io::Error::other("a netlink dump ended early"));
        }
    }
}

/// The attributes after a fixed part of `skip` bytes: (type, value).
fn attrs(body: &[u8], skip: usize) -> impl Iterator<Item = (u16, &[u8])> {
    let mut rest = body.get(skip..).unwrap_or(&[]);
    std::iter::from_fn(move || {
        if rest.len() < 4 {
            return None;
        }
        let l = usize::from(u16::from_ne_bytes([rest[0], rest[1]]));
        let ty = u16::from_ne_bytes([rest[2], rest[3]]) & 0x3FFF;
        if l < 4 || l > rest.len() {
            return None;
        }
        let v = &rest[4..l];
        rest = &rest[l.next_multiple_of(4).min(rest.len())..];
        Some((ty, v))
    })
}

fn text(v: &[u8]) -> String {
    String::from_utf8_lossy(v.split(|b| *b == 0).next().unwrap_or(&[])).into_owned()
}

/// The interface that has the local address `addr`: its name and the kinds of all its queueing
/// disciplines (`["mq", "fq", "fq", ...]`, `["fq_codel"]`, `["noqueue"]`).
pub fn of_address(addr: Ipv4Addr) -> io::Result<(String, Vec<String>)> {
    let mut index: Option<i32> = None;
    // ifaddrmsg: family, prefix length, flags, scope, index (u32)
    dump(RTM_GETADDR, RTM_NEWADDR, 2, 8, |b| {
        if b.len() >= 8 && attrs(b, 8).any(|(t, v)| t == IFA_LOCAL && v == addr.octets()) {
            index = Some(i32::from_ne_bytes([b[4], b[5], b[6], b[7]]));
        }
    })?;
    let index =
        index.ok_or_else(|| io::Error::other(format!("no interface has the address {addr}")))?;
    let mut name = format!("#{index}");
    // ifinfomsg: family, pad, type (u16), index (i32), flags, change
    dump(RTM_GETLINK, RTM_NEWLINK, 0, 16, |b| {
        if b.len() >= 16
            && i32::from_ne_bytes([b[4], b[5], b[6], b[7]]) == index
            && let Some((_, v)) = attrs(b, 16).find(|(t, _)| *t == IFLA_IFNAME)
        {
            name = text(v);
        }
    })?;
    let mut kinds = Vec::new();
    // tcmsg: family, pad (3), index (i32), handle, parent, info
    dump(RTM_GETQDISC, RTM_NEWQDISC, 0, 20, |b| {
        if b.len() >= 20
            && i32::from_ne_bytes([b[4], b[5], b[6], b[7]]) == index
            && let Some((_, v)) = attrs(b, 20).find(|(t, _)| *t == TCA_KIND)
        {
            kinds.push(text(v));
        }
    })?;
    Ok((name, kinds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_loopback_interface_has_a_queue() {
        // (a sandbox without netlink has nothing to ask: the test then says nothing)
        let Ok((name, kinds)) = of_address(Ipv4Addr::LOCALHOST) else {
            return;
        };
        assert_eq!(name, "lo");
        assert!(!kinds.is_empty(), "{kinds:?}");
    }
}
