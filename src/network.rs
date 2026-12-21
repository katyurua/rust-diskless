use std::net::{Ipv4Addr, UdpSocket};

/// 自动探测本机局域网出口 IPv4 地址（不发送真实数据，仅路由查询）
pub fn detect_local_ip() -> Ipv4Addr {
    if let Ok(socket) = UdpSocket::bind("0.0.0.0:0") {
        if socket.connect("223.5.5.5:80").is_ok() {
            if let Ok(addr) = socket.local_addr() {
                if let std::net::IpAddr::V4(v4) = addr.ip() {
                    if !v4.is_loopback() && !v4.is_unspecified() {
                        return v4;
                    }
                }
            }
        }
    }
    Ipv4Addr::new(127, 0, 0, 1)
}

pub fn resolve_advertise_ip(configured: &str) -> Ipv4Addr {
    let trimmed = configured.trim();
    if !trimmed.is_empty() {
        if let Ok(ip) = trimmed.parse::<Ipv4Addr>() {
            return ip;
        }
    }
    detect_local_ip()
}

pub fn normalize_mac(mac: &str) -> Option<String> {
    let hex: String = mac
        .chars()
        .filter(|c| c.is_ascii_hexdigit())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if hex.len() != 12 {
        return None;
    }
    let parts: Vec<&str> = (0..6).map(|i| &hex[i * 2..i * 2 + 2]).collect();
    Some(parts.join(":"))
}

pub fn mac_bytes(mac: &str) -> Option<[u8; 6]> {
    let norm = normalize_mac(mac)?;
    let mut out = [0u8; 6];
    for (i, part) in norm.split(':').enumerate() {
        out[i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(out)
}

pub fn format_mac(bytes: &[u8]) -> String {
    if bytes.len() < 6 {
        return String::new();
    }
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5]
    )
}
