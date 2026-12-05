//! `ping A.B.C.D`: four ICMP echo requests over a raw socket (root only).

use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};

fn checksum(data: &[u8]) -> u16 {
    let mut sum: u32 = 0;
    for chunk in data.chunks(2) {
        let word = match chunk {
            [a, b] => u16::from_be_bytes([*a, *b]),
            [a] => u16::from_be_bytes([*a, 0]),
            _ => 0,
        };
        sum = sum.wrapping_add(u32::from(word));
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff).wrapping_add(sum >> 16);
    }
    !u16::try_from(sum & 0xffff).unwrap_or(0)
}

pub fn echo_request(id: u16, seq: u16) -> Vec<u8> {
    let mut p = vec![8, 0, 0, 0];
    p.extend_from_slice(&id.to_be_bytes());
    p.extend_from_slice(&seq.to_be_bytes());
    p.extend_from_slice(b"asta-cli ping 0123456789abcdef");
    let c = checksum(&p).to_be_bytes();
    p.splice(2..4, c);
    p
}

pub fn ping(to: Ipv4Addr) -> Result<(), String> {
    let sock = asta_sys::raw_icmp_socket().map_err(|e| format!("% ping needs root ({})", e))?;
    sock.set_read_timeout(Some(Duration::from_millis(200))).map_err(|e| e.to_string())?;
    let id = u16::try_from(std::process::id() & 0xffff).unwrap_or(1);
    println!("Sending 4 ICMP echoes to {}, timeout is 2 seconds:", to);
    let mut ok = 0u32;
    for seq in 0..4u16 {
        let start = Instant::now();
        sock.send_to(&echo_request(id, seq), SocketAddrV4::new(to, 0)).map_err(|e| format!("% {}", e))?;
        let mut answered = false;
        let mut buf = [0u8; 1500];
        while start.elapsed() < Duration::from_secs(2) && !answered {
            if let Ok((n, from)) = sock.recv_from(&mut buf) {
                // A raw socket hands us the IP header too; skip it.
                let ihl = usize::from(buf.first().copied().unwrap_or(0) & 0x0f).saturating_mul(4);
                let icmp = buf.get(ihl..n).unwrap_or(&[]);
                let reply_to_us = icmp.first() == Some(&0) && icmp.get(4..6) == Some(&id.to_be_bytes()[..]) && icmp.get(6..8) == Some(&seq.to_be_bytes()[..]);
                if reply_to_us && from.ip() == std::net::IpAddr::V4(to) {
                    answered = true;
                }
            }
        }
        if answered {
            ok = ok.saturating_add(1);
            print!("!");
        } else {
            print!(".");
        }
    }
    println!("\nSuccess rate is {} percent ({}/4)", ok.saturating_mul(25), ok);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_checksum_verifies() {
        let p = echo_request(0x1234, 1);
        assert_eq!(checksum(&p), 0, "a packet with its checksum sums to zero");
    }
}
