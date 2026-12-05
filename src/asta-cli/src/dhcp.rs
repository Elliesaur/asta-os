//! A small DHCPv4 client (RFC 2131): discover, offer, request, acknowledge,
//! then renew at half the lease. Replies are parsed strictly: everything is
//! bounds-checked, and a reply must carry our transaction id and hardware
//! address to be considered at all.

use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
use std::os::fd::AsFd;
use std::time::{Duration, Instant};

const MAGIC: [u8; 4] = [99, 130, 83, 99];
const DISCOVER: u8 = 1;
const OFFER: u8 = 2;
const REQUEST: u8 = 3;
const ACK: u8 = 5;
const NAK: u8 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub address: Ipv4Addr,
    pub prefix: u8,
    pub router: Option<Ipv4Addr>,
    pub dns: Vec<Ipv4Addr>,
    pub server: Ipv4Addr,
    pub seconds: u32,
}

impl Default for Lease {
    fn default() -> Self {
        Lease { address: Ipv4Addr::UNSPECIFIED, prefix: 0, router: None, dns: Vec::new(), server: Ipv4Addr::UNSPECIFIED, seconds: 0 }
    }
}

/// Build a DISCOVER or REQUEST. `requested`/`server` are for REQUEST;
/// `ciaddr` is our address when renewing.
pub fn build(kind: u8, xid: u32, mac: [u8; 6], requested: Option<Ipv4Addr>, server: Option<Ipv4Addr>, ciaddr: Option<Ipv4Addr>) -> Vec<u8> {
    let mut p = Vec::with_capacity(300);
    p.extend_from_slice(&[1, 1, 6, 0]); // BOOTREQUEST, Ethernet, 6-byte address, 0 hops
    p.extend_from_slice(&xid.to_be_bytes());
    p.extend_from_slice(&[0, 0]); // seconds
    // Ask for broadcast replies unless renewing (we have no address to receive on yet).
    p.extend_from_slice(if ciaddr.is_some() { &[0, 0] } else { &[0x80, 0] });
    p.extend_from_slice(&ciaddr.unwrap_or(Ipv4Addr::UNSPECIFIED).octets());
    p.extend_from_slice(&[0; 12]); // yiaddr, siaddr, giaddr
    p.extend_from_slice(&mac);
    p.extend_from_slice(&[0; 10 + 64 + 128]); // rest of chaddr, sname, file
    p.extend_from_slice(&MAGIC);
    p.extend_from_slice(&[53, 1, kind]);
    if let Some(r) = requested {
        p.extend_from_slice(&[50, 4]);
        p.extend_from_slice(&r.octets());
    }
    if let Some(s) = server {
        p.extend_from_slice(&[54, 4]);
        p.extend_from_slice(&s.octets());
    }
    p.extend_from_slice(&[55, 5, 1, 3, 6, 51, 54]); // ask for mask, router, DNS, lease, server
    p.extend_from_slice(&[12, 4]);
    p.extend_from_slice(b"asta");
    p.push(255);
    while p.len() < 300 {
        p.push(0);
    }
    p
}

/// Parse a server reply. Returns (message type, lease) or None if it isn't
/// a well-formed reply to us.
pub fn parse(packet: &[u8], xid: u32, mac: [u8; 6]) -> Option<(u8, Lease)> {
    if packet.len() < 240 || packet.first() != Some(&2) {
        return None;
    }
    let field = |at: usize, len: usize| packet.get(at..at.checked_add(len)?);
    if field(4, 4)? != xid.to_be_bytes() || field(28, 6)? != mac || field(236, 4)? != MAGIC {
        return None;
    }
    let yi: [u8; 4] = field(16, 4)?.try_into().ok()?;
    let mut lease = Lease { address: Ipv4Addr::from(yi), prefix: 24, ..Lease::default() };
    let mut kind = 0u8;
    let mut i = 240usize;
    while let Some(&code) = packet.get(i) {
        match code {
            0 => {
                i = i.checked_add(1)?;
                continue;
            }
            255 => break,
            _ => {}
        }
        let len = usize::from(*packet.get(i.checked_add(1)?)?);
        let start = i.checked_add(2)?;
        let value = packet.get(start..start.checked_add(len)?)?;
        let ip = |v: &[u8]| -> Option<Ipv4Addr> { Some(Ipv4Addr::from(<[u8; 4]>::try_from(v.get(..4)?).ok()?)) };
        match code {
            53 => kind = *value.first()?,
            1 => lease.prefix = crate::model::mask_to_prefix(ip(value)?)?,
            3 => lease.router = ip(value),
            6 => lease.dns = value.chunks_exact(4).take(3).filter_map(ip).collect(),
            51 => lease.seconds = u32::from_be_bytes(value.get(..4)?.try_into().ok()?),
            54 => lease.server = ip(value)?,
            _ => {}
        }
        i = start.checked_add(len)?;
    }
    if kind == 0 || lease.address.is_unspecified() && kind != NAK {
        return None;
    }
    Some((kind, lease))
}

pub fn read_mac(iface: &str) -> Result<[u8; 6], String> {
    let text = std::fs::read_to_string(format!("/sys/class/net/{}/address", iface)).map_err(|e| format!("{}: {}", iface, e))?;
    let bytes: Vec<u8> = text.trim().split(':').filter_map(|h| u8::from_str_radix(h, 16).ok()).collect();
    bytes.try_into().map_err(|_wrong_length| format!("{}: no Ethernet address", iface))
}

fn random_xid() -> u32 {
    let mut b = [0u8; 4];
    if std::fs::File::open("/dev/urandom").and_then(|mut f| std::io::Read::read_exact(&mut f, &mut b)).is_err() {
        // Not secret, only needs to differ between runs: fall back to the clock.
        return std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(1);
    }
    u32::from_be_bytes(b)
}

pub struct Client {
    sock: UdpSocket,
    iface: String,
    mac: [u8; 6],
}

impl Client {
    pub fn new(iface: &str) -> Result<Client, String> {
        let sock = UdpSocket::bind("0.0.0.0:68").map_err(|e| format!("can't use the DHCP client port: {}", e))?;
        asta_sys::bind_to_device(sock.as_fd(), iface).map_err(|e| format!("{}: {}", iface, e))?;
        sock.set_broadcast(true).map_err(|e| e.to_string())?;
        Ok(Client { sock, iface: iface.to_string(), mac: read_mac(iface)? })
    }

    fn exchange(&self, packet: &[u8], to: Ipv4Addr, xid: u32, want: &[u8], wait: Duration) -> Result<Option<(u8, Lease)>, String> {
        self.sock.send_to(packet, SocketAddrV4::new(to, 67)).map_err(|e| format!("{}: send: {}", self.iface, e))?;
        let start = Instant::now();
        let mut buf = [0u8; 1500];
        while start.elapsed() < wait {
            let left = wait.saturating_sub(start.elapsed()).max(Duration::from_millis(10));
            self.sock.set_read_timeout(Some(left)).map_err(|e| e.to_string())?;
            match self.sock.recv_from(&mut buf) {
                Ok((n, _)) => {
                    if let Some(reply) = buf.get(..n).and_then(|p| parse(p, xid, self.mac)) {
                        if want.contains(&reply.0) {
                            return Ok(Some(reply));
                        }
                    }
                }
                Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                Err(e) => return Err(format!("{}: receive: {}", self.iface, e)),
            }
        }
        Ok(None)
    }

    /// Discover and request: a fresh lease, trying a few times.
    pub fn acquire(&self, attempts: u32) -> Result<Lease, String> {
        let mut wait = Duration::from_secs(2);
        for _ in 0..attempts {
            let xid = random_xid();
            let discover = build(DISCOVER, xid, self.mac, None, None, None);
            if let Some((_, offer)) = self.exchange(&discover, Ipv4Addr::BROADCAST, xid, &[OFFER], wait)? {
                let request = build(REQUEST, xid, self.mac, Some(offer.address), Some(offer.server), None);
                if let Some((ACK, lease)) = self.exchange(&request, Ipv4Addr::BROADCAST, xid, &[ACK, NAK], wait)? {
                    return Ok(lease);
                }
            }
            wait = wait.saturating_mul(2).min(Duration::from_secs(16));
        }
        Err(format!("{}: no answer from a DHCP server", self.iface))
    }

    /// Renew an existing lease with its server.
    pub fn renew(&self, lease: &Lease) -> Result<Option<Lease>, String> {
        let xid = random_xid();
        let request = build(REQUEST, xid, self.mac, None, None, Some(lease.address));
        match self.exchange(&request, lease.server, xid, &[ACK, NAK], Duration::from_secs(5))? {
            Some((ACK, l)) => Ok(Some(l)),
            _ => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(kind: u8, xid: u32, mac: [u8; 6], options: &[u8]) -> Vec<u8> {
        let mut p = vec![0u8; 240];
        if let Some(b) = p.get_mut(0) {
            *b = 2;
        }
        p.splice(4..8, xid.to_be_bytes());
        p.splice(16..20, [10, 0, 2, 15]);
        p.splice(28..34, mac);
        p.splice(236..240, MAGIC);
        p.extend_from_slice(&[53, 1, kind]);
        p.extend_from_slice(options);
        p.push(255);
        p
    }

    const MAC: [u8; 6] = [0x52, 0x54, 0, 0x12, 0x34, 0x56];

    #[test]
    fn requests_are_well_formed() {
        let p = build(DISCOVER, 7, MAC, None, None, None);
        assert_eq!(p.len(), 300);
        assert_eq!(p.get(236..240), Some(&MAGIC[..]));
        assert_eq!(p.get(240..243), Some(&[53, 1, DISCOVER][..]));
        assert_eq!(p.get(10..12), Some(&[0x80, 0][..]), "broadcast flag while unconfigured");
    }

    #[test]
    fn a_full_ack_parses() {
        let opts = [1, 4, 255, 255, 255, 0, 3, 4, 10, 0, 2, 2, 6, 4, 10, 0, 2, 3, 51, 4, 0, 1, 81, 128, 54, 4, 10, 0, 2, 2];
        let (kind, lease) = parse(&reply(ACK, 7, MAC, &opts), 7, MAC).unwrap_or_default();
        assert_eq!(kind, ACK);
        assert_eq!(lease.address, Ipv4Addr::new(10, 0, 2, 15));
        assert_eq!(lease.prefix, 24);
        assert_eq!(lease.router, Some(Ipv4Addr::new(10, 0, 2, 2)));
        assert_eq!(lease.dns, vec![Ipv4Addr::new(10, 0, 2, 3)]);
        assert_eq!(lease.seconds, 86400);
    }

    #[test]
    fn replies_for_someone_else_or_malformed_are_ignored() {
        let ok = reply(OFFER, 7, MAC, &[54, 4, 10, 0, 2, 2]);
        assert!(parse(&ok, 8, MAC).is_none(), "wrong transaction");
        assert!(parse(&ok, 7, [0; 6]).is_none(), "wrong hardware address");
        let mut truncated = reply(OFFER, 7, MAC, &[3, 200, 1]); // claims 200 bytes, has 1
        truncated.pop();
        assert!(parse(&truncated, 7, MAC).is_none());
        assert!(parse(ok.get(..100).unwrap_or(&[]), 7, MAC).is_none());
        assert!(parse(&reply(OFFER, 7, MAC, &[1, 4, 255, 0, 255, 0]), 7, MAC).is_none(), "non-contiguous mask");
    }
}
