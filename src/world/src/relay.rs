//! A world's way out when Asta has no egress proxy (under virt-manager, or
//! on real hardware): the same rules as host/egress.py, applied here.
//!
//! The world speaks to 127.0.0.1:3128 as it would to the proxy. Each
//! connection must be `CONNECT host:443`; the name is resolved here, outside
//! the world, and the tunnel is refused if ANY address it resolves to is not
//! public (loopback, private, link-local, CGNAT, multicast, reserved, their
//! IPv6 forms, IPv4-mapped included) or is on a network this machine is
//! directly connected to. The connection then goes to an address that was
//! checked. Unlike the host's proxy there is no log and no allowlist.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const HEADER_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const IDLE_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_HEAD: usize = 8192;

/// A network: an address and how many leading bits of it count.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Net {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl Net {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX.checked_shl(32u32.saturating_sub(u32::from(self.prefix))).unwrap_or(0);
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX.checked_shl(128u32.saturating_sub(u32::from(self.prefix))).unwrap_or(0);
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

/// Directly connected IPv4 networks, from the text of /proc/net/route.
pub fn route_networks(text: &str) -> Vec<Net> {
    let mut nets = Vec::new();
    for line in text.lines().skip(1) {
        let p: Vec<&str> = line.split_whitespace().collect();
        let (Some(dest), Some(&"00000000"), Some(mask)) = (p.get(1), p.get(2), p.get(7)) else { continue };
        let (Ok(dest), Ok(mask)) = (u32::from_str_radix(dest, 16), u32::from_str_radix(mask, 16)) else { continue };
        if mask == 0 {
            continue;
        }
        // The kernel prints these as the bytes sit in memory.
        let mask = u32::from_be_bytes(mask.to_le_bytes());
        nets.push(Net { addr: IpAddr::V4(Ipv4Addr::from(dest.to_le_bytes())), prefix: u8::try_from(mask.leading_ones()).unwrap_or(32) });
    }
    nets
}

/// This machine's IPv6 networks, from the text of /proc/net/if_inet6.
pub fn inet6_networks(text: &str) -> Vec<Net> {
    let mut nets = Vec::new();
    for line in text.lines() {
        let p: Vec<&str> = line.split_whitespace().collect();
        let (Some(addr), Some(prefix)) = (p.first(), p.get(2)) else { continue };
        let (Ok(addr), Ok(prefix)) = (u128::from_str_radix(addr, 16), u8::from_str_radix(prefix, 16)) else { continue };
        nets.push(Net { addr: IpAddr::V6(Ipv6Addr::from(addr)), prefix });
    }
    nets
}

/// The networks this machine is directly on. Even a public one is refused:
/// that would be the machine's own services or its LAN.
pub fn own_networks() -> Vec<Net> {
    let mut nets = route_networks(&std::fs::read_to_string("/proc/net/route").unwrap_or_default());
    nets.extend(inet6_networks(&std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default()));
    nets
}

fn v4_in(ip: Ipv4Addr, net: [u8; 4], prefix: u8) -> bool {
    Net { addr: IpAddr::V4(Ipv4Addr::from(net)), prefix }.contains(IpAddr::V4(ip))
}

/// Only public unicast addresses, never this machine's own networks.
/// IPv4-mapped IPv6 is judged as IPv4. With no known network of its own the
/// machine can't tell its LAN apart, so everything is refused.
pub fn public(ip: IpAddr, own: &[Net]) -> bool {
    let ip = match ip {
        IpAddr::V6(a) => a.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    };
    if own.is_empty() || own.iter().any(|n| n.contains(ip)) {
        return false;
    }
    match ip {
        IpAddr::V4(a) => {
            const REFUSED: &[([u8; 4], u8)] = &[
                ([0, 0, 0, 0], 8),        // this network
                ([10, 0, 0, 0], 8),       // private
                ([100, 64, 0, 0], 10),    // carrier-grade NAT
                ([127, 0, 0, 0], 8),      // loopback
                ([169, 254, 0, 0], 16),   // link-local
                ([172, 16, 0, 0], 12),    // private
                ([192, 0, 0, 0], 24),     // protocol assignments
                ([192, 0, 2, 0], 24),     // documentation
                ([192, 88, 99, 0], 24),   // 6to4 relays
                ([192, 168, 0, 0], 16),   // private
                ([198, 18, 0, 0], 15),    // benchmarking
                ([198, 51, 100, 0], 24),  // documentation
                ([203, 0, 113, 0], 24),   // documentation
                ([224, 0, 0, 0], 4),      // multicast
                ([240, 0, 0, 0], 4),      // reserved, broadcast
            ];
            !REFUSED.iter().any(|&(net, prefix)| v4_in(a, net, prefix))
        }
        IpAddr::V6(a) => {
            let s = a.segments();
            // Global unicast is 2000::/3; within it, not the protocol
            // assignments (2001::/23, Teredo included), documentation
            // (2001:db8::/32, 3fff::/20) or 6to4 (2002::/16, which carries
            // an IPv4 address this check wouldn't see).
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && s[1] < 0x0200)
                && !(s[0] == 0x2001 && s[1] == 0x0db8)
                && s[0] != 0x2002
                && s[0] & 0xfff0 != 0x3ff0
        }
    }
}

/// A DNS name as host/egress.py accepts it: letters, digits and hyphens in
/// dot-separated labels, an optional final dot.
fn host_name(host: &str) -> bool {
    let name = host.strip_suffix('.').unwrap_or(host);
    !host.is_empty()
        && host.len() <= 253
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && !label.starts_with('-')
                && !label.ends_with('-')
        })
}

/// What a request asks to reach: a name to resolve, or a literal address.
#[derive(Debug, PartialEq)]
pub enum Target {
    Name(String),
    Address(IpAddr),
}

/// The target of `CONNECT host:443 HTTP/1.x`, or the status to refuse with.
pub fn parse_request(head: &str) -> Result<Target, (u16, &'static str)> {
    let line = head.lines().next().unwrap_or("");
    let mut words = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (words.next(), words.next(), words.next(), words.next()) else {
        return Err((400, "Bad request"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err((400, "Bad request"));
    }
    if method != "CONNECT" {
        return Err((405, "Only HTTPS (CONNECT) is supported"));
    }
    let bad = (400, "Bad target");
    let (host, port, found) = if let Some(rest) = target.strip_prefix('[') {
        let (inner, port) = rest.split_once("]:").ok_or(bad)?;
        (inner, port, Some(IpAddr::V6(inner.parse::<Ipv6Addr>().map_err(|_e| bad)?)))
    } else {
        let (host, port) = target.rsplit_once(':').ok_or(bad)?;
        (host, port, host.parse::<Ipv4Addr>().ok().map(IpAddr::V4))
    };
    if port.is_empty() || port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad);
    }
    let target = match found {
        Some(ip) => Target::Address(ip),
        None if host_name(host) => Target::Name(host.to_string()),
        None => return Err(bad),
    };
    if port != "443" {
        return Err((403, "Only port 443 is allowed"));
    }
    Ok(target)
}

/// Every address the target stands for; refused unless ALL are public.
fn addresses(target: &Target, own: &[Net]) -> Result<Vec<IpAddr>, (u16, &'static str)> {
    let found: Vec<IpAddr> = match target {
        Target::Address(ip) => vec![*ip],
        Target::Name(name) => (name.as_str(), 443).to_socket_addrs().map_err(|_e| (502, "Name does not resolve"))?.map(|a| a.ip()).collect(),
    };
    if found.is_empty() {
        return Err((502, "Name does not resolve"));
    }
    if found.iter().any(|ip| !public(*ip, own)) {
        return Err((403, "Destination not allowed"));
    }
    Ok(found)
}

/// The request head (up to the blank line) and anything sent after it.
fn read_head(conn: &mut TcpStream) -> Option<(String, Vec<u8>)> {
    let deadline = Instant::now().checked_add(HEADER_TIMEOUT)?;
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        if let Some(end) = got.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = got.split_off(end.saturating_add(4));
            return Some((String::from_utf8(got).ok()?, rest));
        }
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero())?;
        if got.len() >= MAX_HEAD {
            return None;
        }
        conn.set_read_timeout(Some(left)).ok()?;
        match conn.read(&mut buf) {
            Ok(0) | Err(_) => return None,
            Ok(n) => got.extend_from_slice(buf.get(..n)?),
        }
    }
}

fn refuse(conn: &mut TcpStream, code: u16, why: &str) {
    let _ = write!(conn, "HTTP/1.1 {} {}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}\n", code, why, why.len().saturating_add(1), why);
}

/// Serve one connection from the world: check its request, open the tunnel.
pub fn serve(mut conn: TcpStream, own: &[Net]) {
    let Some((head, early)) = read_head(&mut conn) else {
        return refuse(&mut conn, 400, "Bad request");
    };
    let found = match parse_request(&head).and_then(|target| addresses(&target, own)) {
        Ok(found) => found,
        Err((code, why)) => return refuse(&mut conn, code, why),
    };
    let Some(mut out) = found.iter().find_map(|ip| TcpStream::connect_timeout(&SocketAddr::new(*ip, 443), CONNECT_TIMEOUT).ok()) else {
        return refuse(&mut conn, 502, "Could not connect");
    };
    if conn.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").is_err() || out.write_all(&early).is_err() {
        return;
    }
    // A tunnel with nothing passing either way for this long is closed.
    let _ = conn.set_read_timeout(Some(IDLE_TIMEOUT));
    let _ = out.set_read_timeout(Some(IDLE_TIMEOUT));
    crate::splice(conn, out);
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing, reason = "tests fail loudly on purpose")]
mod tests {
    use super::*;

    fn lan() -> Vec<Net> {
        // As under libvirt's default network.
        route_networks("Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                        eth0\t00000000\t017AA8C0\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
                        eth0\t007AA8C0\t00000000\t0001\t0\t0\t0\t00FFFFFF\t0\t0\t0\n")
    }

    fn ok(ip: &str) -> bool {
        public(ip.parse().unwrap(), &lan())
    }

    #[test]
    fn reads_the_route_table() {
        assert_eq!(lan(), vec![Net { addr: "192.168.122.0".parse().unwrap(), prefix: 24 }]);
    }

    #[test]
    fn reads_ipv6_addresses() {
        let nets = inet6_networks("fe80000000000000505400fffe123456 02 40 20 80     eth0\n20010db8000000000000000000000001 02 40 00 00 eth0\n");
        assert_eq!(nets[1], Net { addr: "2001:db8::1".parse().unwrap(), prefix: 64 });
        assert!(nets[0].contains("fe80::1".parse().unwrap()));
    }

    #[test]
    fn public_addresses_pass() {
        for ip in ["1.1.1.1", "8.8.8.8", "151.101.1.140", "2606:4700:4700::1111", "2a00:1450:4001::1"] {
            assert!(ok(ip), "{}", ip);
        }
    }

    #[test]
    fn everything_else_is_refused() {
        for ip in [
            "0.0.0.0", "127.0.0.1", "127.8.8.8", "10.0.2.2", "10.1.2.3", "172.16.0.1", "172.31.255.255", "192.168.122.1", "192.168.1.1",
            "169.254.169.254", "100.64.0.1", "100.127.255.255", "224.0.0.1", "239.1.1.1", "240.0.0.1", "255.255.255.255", "192.0.2.1",
            "198.18.0.1", "198.51.100.1", "203.0.113.1", "192.0.0.1", "192.88.99.1",
            "::", "::1", "fe80::1", "fc00::1", "fd12:3456::1", "fec0::1", "ff02::1", "2001:db8::1", "2001::1", "2002:7f00:1::1",
            "64:ff9b::7f00:1", "::ffff:127.0.0.1", "::ffff:10.0.0.1", "::ffff:192.168.1.1", "::127.0.0.1", "3fff::1",
        ] {
            assert!(!ok(ip), "{}", ip);
        }
    }

    #[test]
    fn mapped_public_addresses_are_judged_as_ipv4() {
        assert!(ok("::ffff:1.1.1.1"));
    }

    #[test]
    fn own_networks_are_refused_even_when_public() {
        let own = [Net { addr: "8.8.8.0".parse().unwrap(), prefix: 24 }, Net { addr: "2606:4700::".parse().unwrap(), prefix: 32 }];
        assert!(!public("8.8.8.8".parse().unwrap(), &own));
        assert!(!public("2606:4700:4700::1111".parse().unwrap(), &own));
        assert!(public("1.1.1.1".parse().unwrap(), &own));
    }

    #[test]
    fn nothing_passes_when_own_networks_are_unknown() {
        assert!(!public("1.1.1.1".parse().unwrap(), &[]));
    }

    #[test]
    fn accepts_only_connect_to_port_443() {
        assert_eq!(parse_request("CONNECT dl-cdn.alpinelinux.org:443 HTTP/1.1\r\nHost: x\r\n\r\n"), Ok(Target::Name("dl-cdn.alpinelinux.org".into())));
        assert_eq!(parse_request("CONNECT example.org.:443 HTTP/1.0\r\n\r\n"), Ok(Target::Name("example.org.".into())));
        assert_eq!(parse_request("CONNECT 1.1.1.1:443 HTTP/1.1\r\n\r\n"), Ok(Target::Address("1.1.1.1".parse().unwrap())));
        assert_eq!(parse_request("CONNECT [2606:4700::1]:443 HTTP/1.1\r\n\r\n"), Ok(Target::Address("2606:4700::1".parse().unwrap())));
        assert_eq!(parse_request("GET http://example.org/ HTTP/1.1\r\n\r\n").unwrap_err().0, 405);
        assert_eq!(parse_request("POST / HTTP/1.1\r\n\r\n").unwrap_err().0, 405);
        assert_eq!(parse_request("CONNECT example.org:80 HTTP/1.1\r\n\r\n").unwrap_err().0, 403);
        assert_eq!(parse_request("CONNECT example.org:22 HTTP/1.1\r\n\r\n").unwrap_err().0, 403);
        assert_eq!(parse_request("CONNECT [::1]:8443 HTTP/1.1\r\n\r\n").unwrap_err().0, 403);
    }

    #[test]
    fn refuses_malformed_requests() {
        for head in [
            "", "CONNECT", "CONNECT example.org:443", "CONNECT example.org HTTP/1.1", "CONNECT example.org:443 HTTP/2", "CONNECT :443 HTTP/1.1",
            "CONNECT example.org: HTTP/1.1", "CONNECT example.org:44x HTTP/1.1", "CONNECT exa mple.org:443 HTTP/1.1", "CONNECT -bad.org:443 HTTP/1.1",
            "CONNECT bad_name.org:443 HTTP/1.1", "CONNECT a..b:443 HTTP/1.1", "CONNECT [::1:443 HTTP/1.1", "CONNECT [nope]:443 HTTP/1.1",
            "CONNECT user@example.org:443 HTTP/1.1", "CONNECT example.org:443 HTTP/1.1 extra", "CONNECT example.org:4430000 HTTP/1.1",
        ] {
            assert_eq!(parse_request(head).unwrap_err().0, 400, "{:?}", head);
        }
    }

    #[test]
    fn literal_addresses_are_checked_like_resolved_ones() {
        let own = lan();
        assert_eq!(addresses(&Target::Address("127.0.0.1".parse().unwrap()), &own).unwrap_err().0, 403);
        assert_eq!(addresses(&Target::Address("192.168.122.1".parse().unwrap()), &own).unwrap_err().0, 403);
        assert_eq!(addresses(&Target::Address("1.1.1.1".parse().unwrap()), &own).unwrap().len(), 1);
    }
}
