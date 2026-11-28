//! Where an HLS input may send a request.
//!
//! The operator names one URL, the playlist's. Every other URL comes from the origin: the
//! variants and renditions of a multivariant playlist, the segments, parts, maps and preload
//! hints of a media playlist, and the `Location` of every redirect. An origin that could
//! send the server anywhere could make it request its own loopback services, a cloud
//! metadata address (169.254.169.254) or the management interface of a device on the LAN,
//! with a path, a query and a `Range` of the origin's choosing.
//!
//! The rule: each address is in a [`Zone`], ordered from the world inward, and a request
//! never goes to a zone further in than the one the operator's own URL is in (the
//! [`Ceiling`]). An origin on the Internet leads only to the Internet. An origin the
//! operator put on the LAN may use the LAN and the Internet, but not loopback or link-local
//! addresses. Addresses in no zone ([`zone`] gives `None`: multicast, unspecified,
//! broadcast, documentation and the like) are never a destination. Only `http` and `https`
//! are schemes.
//!
//! This module is the classification and the rule, as pure functions. The HTTP client that
//! applies them to every request, every redirect and every address a name resolves to is the
//! server's.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use url::{Host, Url};

/// How far in an address is. The order is the rule's: a later zone is further in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Zone {
    /// A global unicast address.
    Public,
    /// A private network: RFC 1918 (10/8, 172.16/12, 192.168/16), carrier-grade NAT
    /// (100.64/10, RFC 6598), IPv6 unique local (fc00::/7, RFC 4193).
    Private,
    /// The link only: 169.254/16 (RFC 3927), fe80::/10.
    LinkLocal,
    /// The host itself: 127/8, ::1.
    Loopback,
}

/// The zone of an IPv4 address; `None` for one that is never a destination.
fn zone4(a: Ipv4Addr) -> Option<Zone> {
    let [b0, b1, b2, _] = a.octets();
    match (b0, b1, b2) {
        // "this network" (RFC 791; Linux connects 0.0.0.0 to the host itself)
        (0, _, _) => None,
        (10, _, _) => Some(Zone::Private),
        (100, 64..=127, _) => Some(Zone::Private),
        (127, _, _) => Some(Zone::Loopback),
        (169, 254, _) => Some(Zone::LinkLocal),
        (172, 16..=31, _) => Some(Zone::Private),
        // IETF protocol assignments (RFC 6890), TEST-NET-1
        (192, 0, 0 | 2) => None,
        // 6to4 relay anycast (RFC 7526)
        (192, 88, 99) => None,
        (192, 168, _) => Some(Zone::Private),
        // benchmarking (RFC 2544), TEST-NET-2, TEST-NET-3
        (198, 18..=19, _) | (198, 51, 100) | (203, 0, 113) => None,
        // multicast, reserved, broadcast
        (224..=255, _, _) => None,
        _ => Some(Zone::Public),
    }
}

/// The zone of an IPv6 address; `None` for one that is never a destination.
fn zone6(a: Ipv6Addr) -> Option<Zone> {
    if a == Ipv6Addr::LOCALHOST {
        return Some(Zone::Loopback);
    }
    let s = a.segments();
    let embedded =
        || Ipv4Addr::from([(s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8]);
    match s {
        // IPv4-mapped (::ffff:a.b.c.d): the IPv4 address it is
        [0, 0, 0, 0, 0, 0xFFFF, _, _] => zone4(embedded()),
        // NAT64 (64:ff9b::/96, RFC 6052): the IPv4 address the translator will reach
        [0x64, 0xFF9B, 0, 0, 0, 0, _, _] => zone4(embedded()),
        // unique local
        [x, ..] if x & 0xFE00 == 0xFC00 => Some(Zone::Private),
        // link-local
        [x, ..] if x & 0xFFC0 == 0xFE80 => Some(Zone::LinkLocal),
        // Teredo (2001::/32), ORCHID and other protocol assignments (2001::/23),
        // documentation (2001:db8::/32, 3fff::/20), 6to4 (2002::/16)
        [0x2001, x, ..] if x < 0x0200 || x == 0x0DB8 => None,
        [0x2002, ..] => None,
        [x, ..] if x & 0xFFF0 == 0x3FF0 => None,
        // global unicast
        [x, ..] if x & 0xE000 == 0x2000 => Some(Zone::Public),
        // unspecified, IPv4-compatible, site-local, multicast, everything unassigned
        _ => None,
    }
}

/// The zone of an address; `None` for one that is never a destination (multicast,
/// unspecified, broadcast, documentation, reserved, a transition mechanism's).
pub fn zone(a: IpAddr) -> Option<Zone> {
    match a {
        IpAddr::V4(a) => zone4(a),
        IpAddr::V6(a) => zone6(a),
    }
}

/// Why a request is not made.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    /// Not `http` or `https`.
    #[error("scheme {0:?} is not http or https")]
    Scheme(String),
    /// The URL names no host.
    #[error("no host")]
    NoHost,
    /// An address that is never a destination.
    #[error("{0} is not an address to request from")]
    Special(IpAddr),
    /// An address further in than the playlist URL's own.
    #[error("{addr} is a {zone:?} address and the playlist URL is a {ceiling:?} one")]
    Inward {
        /// The address.
        addr: IpAddr,
        /// Its zone.
        zone: Zone,
        /// The zone of the operator's URL.
        ceiling: Zone,
    },
}

/// The host of a URL to request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An address written in the URL: no resolver will see it, so it is checked as it is.
    Literal(IpAddr),
    /// A name, to resolve. Each address it resolves to needs [`Ceiling::check`].
    Name(String),
}

/// The host of `url`, when its scheme is `http` or `https`.
pub fn target(url: &Url) -> Result<Target, Refused> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(Refused::Scheme(url.scheme().to_owned()));
    }
    match url.host() {
        Some(Host::Ipv4(a)) => Ok(Target::Literal(IpAddr::V4(a))),
        Some(Host::Ipv6(a)) => Ok(Target::Literal(IpAddr::V6(a))),
        // (a name an HTTP client would itself read as an address is one)
        Some(Host::Domain(d)) => Ok(match d.parse::<IpAddr>() {
            Ok(a) => Target::Literal(a),
            Err(_) => Target::Name(d.to_owned()),
        }),
        None => Err(Refused::NoHost),
    }
}

/// The furthest zone in that requests may go to: the zone of the operator's own URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ceiling(Zone);

impl Ceiling {
    /// The ceiling of an operator's URL whose host has the addresses `addrs` (the literal
    /// in the URL, or what its name resolves to): the zone furthest in among them. `None`
    /// when none of them is an address to request from.
    pub fn of(addrs: impl IntoIterator<Item = IpAddr>) -> Option<Self> {
        addrs.into_iter().filter_map(zone).max().map(Ceiling)
    }

    /// The zone.
    pub fn zone(self) -> Zone {
        self.0
    }

    /// Whether a request may go to `addr`.
    pub fn check(self, addr: IpAddr) -> Result<(), Refused> {
        match zone(addr) {
            None => Err(Refused::Special(addr)),
            Some(z) if z > self.0 => Err(Refused::Inward {
                addr,
                zone: z,
                ceiling: self.0,
            }),
            Some(_) => Ok(()),
        }
    }

    /// Whether `url` may be requested as far as the URL itself says: its scheme, and its
    /// address when the host is one. For a name it gives the name back: each address it
    /// resolves to must pass [`Ceiling::check`] before a connection is made.
    pub fn check_url(self, url: &Url) -> Result<Target, Refused> {
        let t = target(url)?;
        if let Target::Literal(a) = &t {
            self.check(*a)?;
        }
        Ok(t)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn z(s: &str) -> Option<Zone> {
        zone(s.parse().unwrap())
    }

    #[test]
    fn zones_of_ipv4() {
        for a in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0",
        ] {
            assert_eq!(z(a), Some(Zone::Public), "{a}");
        }
        for a in [
            "172.15.255.255",
            "172.32.0.0",
            "192.167.1.1",
            "169.253.1.1",
            "198.17.0.1",
        ] {
            assert_eq!(z(a), Some(Zone::Public), "{a}");
        }
        for a in [
            "10.0.0.1",
            "10.42.20.2",
            "10.42.21.2",
            "172.16.0.1",
            "172.31.255.255",
        ] {
            assert_eq!(z(a), Some(Zone::Private), "{a}");
        }
        for a in ["192.168.1.1", "100.64.0.1", "100.127.255.255"] {
            assert_eq!(z(a), Some(Zone::Private), "{a}");
        }
        for a in ["169.254.169.254", "169.254.0.1"] {
            assert_eq!(z(a), Some(Zone::LinkLocal), "{a}");
        }
        for a in ["127.0.0.1", "127.255.255.254", "127.1.2.3"] {
            assert_eq!(z(a), Some(Zone::Loopback), "{a}");
        }
        for a in [
            "0.0.0.0",
            "0.1.2.3",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.7",
            "203.0.113.9",
            "198.18.0.1",
            "198.19.255.255",
            "192.0.0.8",
            "192.88.99.1",
        ] {
            assert_eq!(z(a), None, "{a}");
        }
    }

    #[test]
    fn zones_of_ipv6() {
        assert_eq!(z("2606:4700:4700::1111"), Some(Zone::Public));
        assert_eq!(z("2a00:1450:4001:81b::200e"), Some(Zone::Public));
        assert_eq!(z("fd12:3456:789a::1"), Some(Zone::Private));
        assert_eq!(z("fc00::1"), Some(Zone::Private));
        assert_eq!(z("fe80::1"), Some(Zone::LinkLocal));
        assert_eq!(z("febf::1"), Some(Zone::LinkLocal));
        assert_eq!(z("::1"), Some(Zone::Loopback));
        // IPv4-mapped: the IPv4 address's zone, not a way around it
        assert_eq!(z("::ffff:127.0.0.1"), Some(Zone::Loopback));
        assert_eq!(z("::ffff:7f00:1"), Some(Zone::Loopback));
        assert_eq!(z("::ffff:10.42.20.2"), Some(Zone::Private));
        assert_eq!(z("::ffff:169.254.169.254"), Some(Zone::LinkLocal));
        assert_eq!(z("::ffff:8.8.8.8"), Some(Zone::Public));
        assert_eq!(z("::ffff:0.0.0.0"), None);
        assert_eq!(z("::ffff:224.0.0.1"), None);
        // NAT64 likewise
        assert_eq!(z("64:ff9b::7f00:1"), Some(Zone::Loopback));
        assert_eq!(z("64:ff9b::808:808"), Some(Zone::Public));
        for a in [
            "::",
            "::2",
            "::127.0.0.1",
            "ff02::1",
            "ff0e::1",
            "2001:db8::1",
            "2001::1",
            "2002:7f00:1::1",
            "fec0::1",
            "3fff::1",
            "4000::1",
            "100::1",
            "64:ff9b:1::1",
        ] {
            assert_eq!(z(a), None, "{a}");
        }
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn ceiling(addr: &str) -> Ceiling {
        Ceiling::of([addr.parse().unwrap()]).unwrap()
    }

    /// The audit's destinations, from an origin on the Internet: all refused.
    #[test]
    fn a_public_origin_leads_only_to_public_addresses() {
        let c = ceiling("93.184.216.34");
        assert_eq!(c.zone(), Zone::Public);
        for bad in [
            "http://127.0.0.1:9000/x",
            "http://10.42.20.2/cgi",
            "http://10.42.21.2/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:10.42.20.2]/",
            "http://[fe80::1]/",
            "http://[fd00::1]/",
            "http://0.0.0.0/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            // the forms a URL parser reads as the same addresses
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://0177.0.0.1/",
            "http://127.1/",
            "http://0xa2a1402/",
            "https://127.0.0.1/",
        ] {
            let r = c.check_url(&url(bad));
            assert!(
                matches!(r, Err(Refused::Inward { .. } | Refused::Special(_))),
                "{bad}: {r:?}"
            );
        }
        for bad in [
            "file:///etc/passwd",
            "ftp://example.com/a",
            "gopher://x/",
            "data:,x",
        ] {
            assert!(
                matches!(c.check_url(&url(bad)), Err(Refused::Scheme(_))),
                "{bad}"
            );
        }
        assert_eq!(
            c.check_url(&url("https://8.8.8.8/a.ts")),
            Ok(Target::Literal("8.8.8.8".parse().unwrap()))
        );
        assert_eq!(
            c.check_url(&url("https://cdn.example.net/a.ts")),
            Ok(Target::Name("cdn.example.net".into()))
        );
        // a name is checked by what it resolves to
        assert!(c.check("93.184.216.35".parse().unwrap()).is_ok());
        for a in [
            "127.0.0.1",
            "10.42.20.2",
            "169.254.169.254",
            "::1",
            "::ffff:10.0.0.1",
        ] {
            assert!(c.check(a.parse().unwrap()).is_err(), "{a}");
        }
    }

    /// An origin the operator put on the LAN may use the LAN and the Internet, and still
    /// not loopback, link-local or special addresses.
    #[test]
    fn a_private_origin_does_not_lead_further_in() {
        let c = ceiling("192.168.7.20");
        assert_eq!(c.zone(), Zone::Private);
        for ok in [
            "http://192.168.7.21/a.ts",
            "http://10.42.20.2/",
            "https://8.8.8.8/",
        ] {
            assert!(c.check_url(&url(ok)).is_ok(), "{ok}");
        }
        for bad in [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://169.254.169.254/",
            "http://[fe80::1]/",
            "http://0.0.0.0/",
            "http://224.0.0.1/",
            "http://255.255.255.255/",
        ] {
            assert!(c.check_url(&url(bad)).is_err(), "{bad}");
        }
        let c = ceiling("169.254.10.10");
        assert!(c.check_url(&url("http://169.254.169.254/")).is_ok());
        assert!(c.check_url(&url("http://127.0.0.1/")).is_err());
        let c = ceiling("127.0.0.1");
        for ok in [
            "http://127.0.0.1/",
            "http://[::1]/",
            "http://10.0.0.1/",
            "http://1.1.1.1/",
        ] {
            assert!(c.check_url(&url(ok)).is_ok(), "{ok}");
        }
        assert!(
            c.check_url(&url("http://0.0.0.0/")).is_err(),
            "special, always"
        );
        assert!(c.check_url(&url("http://[ff02::1]/")).is_err());
    }

    #[test]
    fn the_ceiling_of_a_host() {
        let of = |v: &[&str]| Ceiling::of(v.iter().map(|a| a.parse().unwrap())).map(Ceiling::zone);
        assert_eq!(of(&["1.1.1.1", "2606:4700::1111"]), Some(Zone::Public));
        assert_eq!(of(&["1.1.1.1", "10.0.0.1"]), Some(Zone::Private));
        assert_eq!(of(&["::1", "127.0.0.1"]), Some(Zone::Loopback));
        assert_eq!(of(&["0.0.0.0", "224.0.0.1"]), None);
        assert_eq!(of(&[]), None);
    }
}
