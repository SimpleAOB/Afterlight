//! Minimal STUN binding request (RFC 5389), used once per server to learn
//! this PC's public address so viewers outside the LAN can reach it.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};

const MAGIC: u32 = 0x2112_A442;

pub fn binding_request(txid: &[u8; 12]) -> Vec<u8> {
    let mut b = Vec::with_capacity(20);
    b.extend_from_slice(&0x0001u16.to_be_bytes());
    b.extend_from_slice(&0u16.to_be_bytes());
    b.extend_from_slice(&MAGIC.to_be_bytes());
    b.extend_from_slice(txid);
    b
}

pub fn new_txid() -> [u8; 12] {
    let mut t = [0u8; 12];
    let _ = getrandom::fill(&mut t);
    t
}

/// If `buf` is a binding success response for `txid`, the mapped address.
pub fn parse_response(buf: &[u8], txid: &[u8; 12]) -> Option<SocketAddr> {
    if buf.len() < 20 || u16::from_be_bytes([buf[0], buf[1]]) != 0x0101 {
        return None;
    }
    if u32::from_be_bytes([buf[4], buf[5], buf[6], buf[7]]) != MAGIC || &buf[8..20] != txid {
        return None;
    }
    let len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
    let attrs = buf.get(20..20 + len)?;
    let mut i = 0;
    let mut plain = None;
    while i + 4 <= attrs.len() {
        let typ = u16::from_be_bytes([attrs[i], attrs[i + 1]]);
        let alen = u16::from_be_bytes([attrs[i + 2], attrs[i + 3]]) as usize;
        let v = attrs.get(i + 4..i + 4 + alen)?;
        match typ {
            0x0020 => return parse_addr(v, true, &buf[4..20]),
            0x0001 => plain = parse_addr(v, false, &buf[4..20]),
            _ => {}
        }
        i += 4 + ((alen + 3) & !3);
    }
    plain
}

fn parse_addr(v: &[u8], xor: bool, magic_tx: &[u8]) -> Option<SocketAddr> {
    if v.len() < 8 {
        return None;
    }
    let mut port = u16::from_be_bytes([v[2], v[3]]);
    if xor {
        port ^= (MAGIC >> 16) as u16;
    }
    match v[1] {
        1 => {
            let mut ip = [v[4], v[5], v[6], v[7]];
            if xor {
                for (k, b) in ip.iter_mut().enumerate() {
                    *b ^= magic_tx[k];
                }
            }
            Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip)), port))
        }
        2 if v.len() >= 20 => {
            let mut ip = [0u8; 16];
            ip.copy_from_slice(&v[4..20]);
            if xor {
                for (k, b) in ip.iter_mut().enumerate() {
                    *b ^= magic_tx[k];
                }
            }
            Some(SocketAddr::new(IpAddr::V6(Ipv6Addr::from(ip)), port))
        }
        _ => None,
    }
}

/// "stun:host:port" / "stun:host" -> IPv4 socket addresses.
pub fn resolve(url: &str) -> Vec<SocketAddr> {
    let Some(rest) = url.strip_prefix("stun:") else { return vec![] };
    let rest = rest.split('?').next().unwrap_or(rest);
    let hostport = if rest.rsplit_once(':').map(|(_, p)| p.parse::<u16>().is_ok()).unwrap_or(false) {
        rest.to_string()
    } else {
        format!("{rest}:3478")
    };
    hostport.to_socket_addrs().map(|it| it.filter(|a| a.is_ipv4()).collect()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xor_mapped_roundtrip() {
        let tx = [7u8; 12];
        // Response with XOR-MAPPED-ADDRESS 203.0.113.5:40000
        let mut r = vec![0x01, 0x01, 0, 12];
        r.extend_from_slice(&MAGIC.to_be_bytes());
        r.extend_from_slice(&tx);
        r.extend_from_slice(&[0x00, 0x20, 0, 8, 0, 1]);
        r.extend_from_slice(&(40000u16 ^ 0x2112).to_be_bytes());
        let ip = [203u8, 0, 113, 5];
        let m = MAGIC.to_be_bytes();
        r.extend_from_slice(&[ip[0] ^ m[0], ip[1] ^ m[1], ip[2] ^ m[2], ip[3] ^ m[3]]);
        assert_eq!(parse_response(&r, &tx), Some("203.0.113.5:40000".parse().unwrap()));
        assert_eq!(parse_response(&r, &[0u8; 12]), None);
    }
}
