use anyhow::{anyhow, Context, Result};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

const STUN_MAGIC_COOKIE: u32 = 0x2112_A442;
const STUN_BINDING_REQUEST: u16 = 0x0001;
const STUN_BINDING_RESPONSE: u16 = 0x0101;
const ATTR_MAPPED_ADDRESS: u16 = 0x0001;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

/// Descobre o IP IPv4 local principal usado para sair à internet (sem enviar pacotes reais).
pub fn discover_local_ipv4() -> IpAddr {
    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
        if sock.connect("1.1.1.1:80").is_ok() {
            if let Ok(local) = sock.local_addr() {
                if !local.ip().is_unspecified() && !local.ip().is_loopback() {
                    return local.ip();
                }
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

/// Executa uma requisição STUN Binding RFC 5389 usando o próprio socket UDP do transmissor
/// para descobrir o candidato reflexivo (`srflx`) IP público : porta NAT.
pub fn probe_stun_reflexive(
    socket: &UdpSocket,
    stun_urls: &[String],
    timeout: Duration,
) -> Result<SocketAddr> {
    let mut tx_id = [0u8; 12];
    rand::fill(&mut tx_id);

    let mut req = [0u8; 20];
    req[0..2].copy_from_slice(&STUN_BINDING_REQUEST.to_be_bytes());
    req[2..4].copy_from_slice(&0u16.to_be_bytes());
    req[4..8].copy_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
    req[8..20].copy_from_slice(&tx_id);

    let mut targets = Vec::new();
    for url in stun_urls {
        let host_port = url
            .trim()
            .strip_prefix("stun:")
            .unwrap_or(url.trim())
            .split('?')
            .next()
            .unwrap_or("");
        let with_port = if host_port.contains(':') {
            host_port.to_string()
        } else {
            format!("{host_port}:3478")
        };
        if let Ok(addrs) = with_port.to_socket_addrs() {
            for addr in addrs {
                if addr.is_ipv4() {
                    targets.push(addr);
                    break;
                }
            }
        }
    }

    if targets.is_empty() {
        return Err(anyhow!("nenhum servidor STUN resolvido"));
    }

    for target in &targets {
        let _ = socket.send_to(&req, target);
    }

    let prev_timeout = socket.read_timeout().ok().flatten();
    let _ = socket.set_read_timeout(Some(Duration::from_millis(80)));

    let deadline = Instant::now() + timeout;
    let mut buf = [0u8; 512];
    let mut found = None;

    while Instant::now() < deadline {
        match socket.recv_from(&mut buf) {
            Ok((len, _from)) => {
                if let Some(addr) = parse_stun_binding_response(&buf[..len], &tx_id) {
                    found = Some(addr);
                    break;
                }
            }
            Err(_) => continue,
        }
    }

    let _ = socket.set_read_timeout(prev_timeout);
    found.context("timeout aguardando resposta STUN")
}

pub fn parse_stun_binding_response(pkt: &[u8], expected_tx_id: &[u8; 12]) -> Option<SocketAddr> {
    if pkt.len() < 20 {
        return None;
    }
    let msg_type = u16::from_be_bytes([pkt[0], pkt[1]]);
    let msg_len = u16::from_be_bytes([pkt[2], pkt[3]]) as usize;
    let cookie = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    if msg_type != STUN_BINDING_RESPONSE || cookie != STUN_MAGIC_COOKIE {
        return None;
    }
    if &pkt[8..20] != expected_tx_id {
        return None;
    }

    let end = (20 + msg_len).min(pkt.len());
    let mut offset = 20;
    let mut fallback_mapped = None;

    while offset + 4 <= end {
        let attr_type = u16::from_be_bytes([pkt[offset], pkt[offset + 1]]);
        let attr_len = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]) as usize;
        offset += 4;
        if offset + attr_len > end {
            break;
        }
        let val = &pkt[offset..offset + attr_len];
        if attr_type == ATTR_XOR_MAPPED_ADDRESS && attr_len >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]) ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
            let ip_raw = u32::from_be_bytes([val[4], val[5], val[6], val[7]]) ^ STUN_MAGIC_COOKIE;
            return Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip_raw)), port));
        } else if attr_type == ATTR_MAPPED_ADDRESS && attr_len >= 8 && val[1] == 0x01 {
            let port = u16::from_be_bytes([val[2], val[3]]);
            let ip_raw = u32::from_be_bytes([val[4], val[5], val[6], val[7]]);
            fallback_mapped = Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::from(ip_raw)), port));
        }
        // Padding de 4 bytes RFC 5389
        offset += (attr_len + 3) & !3;
    }

    fallback_mapped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_xor_mapped_ipv4_response() {
        let tx_id = [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12];
        let ip = Ipv4Addr::new(203, 0, 113, 42);
        let port: u16 = 54321;
        let xport = port ^ ((STUN_MAGIC_COOKIE >> 16) as u16);
        let xip = u32::from(ip) ^ STUN_MAGIC_COOKIE;

        let mut pkt = Vec::new();
        pkt.extend_from_slice(&STUN_BINDING_RESPONSE.to_be_bytes());
        pkt.extend_from_slice(&12u16.to_be_bytes());
        pkt.extend_from_slice(&STUN_MAGIC_COOKIE.to_be_bytes());
        pkt.extend_from_slice(&tx_id);
        pkt.extend_from_slice(&ATTR_XOR_MAPPED_ADDRESS.to_be_bytes());
        pkt.extend_from_slice(&8u16.to_be_bytes());
        pkt.extend_from_slice(&[0x00, 0x01]);
        pkt.extend_from_slice(&xport.to_be_bytes());
        pkt.extend_from_slice(&xip.to_be_bytes());

        let parsed = parse_stun_binding_response(&pkt, &tx_id).unwrap();
        assert_eq!(parsed, SocketAddr::new(IpAddr::V4(ip), port));
    }
}
