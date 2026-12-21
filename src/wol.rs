use crate::network::mac_bytes;
use anyhow::{anyhow, Result};
use std::net::UdpSocket;
use tracing::info;

/// 发送 Wake-on-LAN 魔术包唤醒指定 MAC 的客户机
pub fn send_wol(mac: &str, broadcast_ip: Option<&str>) -> Result<()> {
    let bytes = mac_bytes(mac).ok_or_else(|| anyhow!("无效的 MAC 地址: {}", mac))?;
    let mut packet = Vec::with_capacity(102);
    packet.extend_from_slice(&[0xFFu8; 6]);
    for _ in 0..16 {
        packet.extend_from_slice(&bytes);
    }

    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.set_broadcast(true)?;

    let target = format!("{}:9", broadcast_ip.unwrap_or("255.255.255.255"));
    socket.send_to(&packet, &target)?;
    info!("已发送 Wake-on-LAN 魔术包到 {} (目标广播 {})", mac, target);
    Ok(())
}
