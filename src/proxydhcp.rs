use crate::network::{format_mac, resolve_advertise_ip};
use crate::state::AppState;
use chrono::Utc;
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{Ipv4Addr, SocketAddr};
use tokio::net::UdpSocket;
use tracing::{debug, error, info, warn};

const DHCP_MAGIC_COOKIE: [u8; 4] = [99, 130, 83, 99];

/// DHCP 消息类型
const DHCPDISCOVER: u8 = 1;
const DHCPOFFER: u8 = 2;
const DHCPREQUEST: u8 = 3;
const DHCPACK: u8 = 5;

#[derive(Debug)]
struct DhcpRequest {
    xid: [u8; 4],
    flags: [u8; 2],
    ciaddr: [u8; 4],
    chaddr: [u8; 16],
    mac: String,
    msg_type: Option<u8>,
    vendor_class: Option<String>,
    user_class: Option<String>,
    arch: Option<u16>,
}

fn parse_dhcp_packet(buf: &[u8]) -> Option<DhcpRequest> {
    if buf.len() < 240 {
        return None;
    }
    // BOOTREQUEST = 1
    if buf[0] != 1 {
        return None;
    }
    if buf[236..240] != DHCP_MAGIC_COOKIE {
        return None;
    }

    let mut xid = [0u8; 4];
    xid.copy_from_slice(&buf[4..8]);
    let mut flags = [0u8; 2];
    flags.copy_from_slice(&buf[10..12]);
    let mut ciaddr = [0u8; 4];
    ciaddr.copy_from_slice(&buf[12..16]);
    let mut chaddr = [0u8; 16];
    chaddr.copy_from_slice(&buf[28..44]);
    let mac = format_mac(&chaddr[0..6]);

    let mut msg_type = None;
    let mut vendor_class = None;
    let mut user_class = None;
    let mut arch = None;

    let mut i = 240;
    while i < buf.len() {
        let opt = buf[i];
        if opt == 0xFF {
            break;
        }
        if opt == 0x00 {
            i += 1;
            continue;
        }
        if i + 1 >= buf.len() {
            break;
        }
        let len = buf[i + 1] as usize;
        if i + 2 + len > buf.len() {
            break;
        }
        let val = &buf[i + 2..i + 2 + len];
        match opt {
            53 if len == 1 => msg_type = Some(val[0]),
            60 => vendor_class = Some(String::from_utf8_lossy(val).to_string()),
            77 => user_class = Some(String::from_utf8_lossy(val).to_string()),
            93 if len >= 2 => arch = Some(u16::from_be_bytes([val[0], val[1]])),
            _ => {}
        }
        i += 2 + len;
    }

    Some(DhcpRequest {
        xid,
        flags,
        ciaddr,
        chaddr,
        mac,
        msg_type,
        vendor_class,
        user_class,
        arch,
    })
}

fn arch_label(arch: Option<u16>) -> &'static str {
    match arch {
        Some(0) => "BIOS x86PC",
        Some(6) => "UEFI IA32",
        Some(7) => "UEFI x64 (BC)",
        Some(9) => "UEFI x64",
        Some(11) => "UEFI ARM64",
        _ => "Unknown",
    }
}

fn build_proxy_reply(
    req: &DhcpRequest,
    reply_type: u8,
    server_ip: Ipv4Addr,
    bootfile: &str,
    include_vendor_pxe: bool,
) -> Vec<u8> {
    let mut pkt = vec![0u8; 240];
    pkt[0] = 2; // BOOTREPLY
    pkt[1] = 1; // Ethernet
    pkt[2] = 6; // MAC length
    pkt[3] = 0; // hops
    pkt[4..8].copy_from_slice(&req.xid);
    pkt[10..12].copy_from_slice(&req.flags);
    // yiaddr 保持 0.0.0.0 —— 绝不分配 IP，不干扰主路由 DHCP！
    pkt[20..24].copy_from_slice(&server_ip.octets()); // siaddr = next server
    pkt[28..44].copy_from_slice(&req.chaddr);

    // bootfile (128 bytes at offset 108)
    let bf_bytes = bootfile.as_bytes();
    let copy_len = bf_bytes.len().min(127);
    pkt[108..108 + copy_len].copy_from_slice(&bf_bytes[..copy_len]);

    // Magic cookie
    pkt[236..240].copy_from_slice(&DHCP_MAGIC_COOKIE);

    // Option 53: DHCP Message Type
    pkt.extend_from_slice(&[53, 1, reply_type]);
    // Option 54: Server Identifier
    pkt.extend_from_slice(&[54, 4]);
    pkt.extend_from_slice(&server_ip.octets());
    // Option 60: Vendor Class Identifier = PXEClient
    let vc = b"PXEClient";
    pkt.push(60);
    pkt.push(vc.len() as u8);
    pkt.extend_from_slice(vc);
    // Option 66: TFTP Server Name
    let ip_str = server_ip.to_string();
    pkt.push(66);
    pkt.push(ip_str.len() as u8);
    pkt.extend_from_slice(ip_str.as_bytes());
    // Option 67: Bootfile Name
    let bf_opt = bootfile.as_bytes();
    pkt.push(67);
    pkt.push(bf_opt.len().min(255) as u8);
    pkt.extend_from_slice(&bf_opt[..bf_opt.len().min(255)]);

    if include_vendor_pxe {
        // Option 43: PXE Vendor-Specific Info (sub-option 6 = Discovery Control = 8: bypass boot menu, use bootfile directly)
        let opt43 = [6u8, 1, 8, 255];
        pkt.push(43);
        pkt.push(opt43.len() as u8);
        pkt.extend_from_slice(&opt43);
    }

    // End option
    pkt.push(255);
    pkt
}

fn bind_udp_broadcast(addr: SocketAddr) -> std::io::Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_broadcast(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&addr.into())?;
    let std_sock: std::net::UdpSocket = socket.into();
    UdpSocket::from_std(std_sock)
}

async fn resolve_bootfile(state: &AppState, req: &DhcpRequest, server_ip: Ipv4Addr) -> String {
    let cfg = state.config.read().await;
    // 若客户端已经进入 iPXE 阶段，直接下发 HTTP 动态启动脚本
    if let Some(ref uc) = req.user_class {
        if uc.contains("iPXE") {
            return format!(
                "http://{}:{}/boot/{}.ipxe",
                server_ip, cfg.server.web_port, req.mac
            );
        }
    }

    // 优先检查 WebUI 是否为该 MAC 强制指定了引导模式
    let forced_mode = {
        let store = state.store.read().await;
        store
            .clients
            .iter()
            .find(|c| c.mac == req.mac)
            .map(|c| c.firmware_mode.clone())
    };

    match forced_mode.as_deref() {
        Some("bios") => return cfg.proxydhcp.bios_bootfile.clone(),
        Some("uefi") => {
            return if req.arch == Some(11) {
                cfg.proxydhcp.uefi_arm64_bootfile.clone()
            } else {
                cfg.proxydhcp.uefi_x64_bootfile.clone()
            }
        }
        _ => {}
    }

    match req.arch {
        Some(0) => cfg.proxydhcp.bios_bootfile.clone(),
        Some(11) => cfg.proxydhcp.uefi_arm64_bootfile.clone(),
        Some(6) | Some(7) | Some(9) => cfg.proxydhcp.uefi_x64_bootfile.clone(),
        _ => cfg.proxydhcp.uefi_x64_bootfile.clone(),
    }
}

async fn update_client_seen(state: &AppState, req: &DhcpRequest, src_ip: Option<String>) {
    let mut store = state.store.write().await;
    if let Some(client) = store.clients.iter_mut().find(|c| c.mac == req.mac) {
        client.last_seen = Some(Utc::now());
        client.last_arch = Some(arch_label(req.arch).to_string());
        if let Some(ip) = src_ip {
            if ip != "0.0.0.0" {
                client.last_ip = Some(ip);
            }
        }
    }
}

/// 启动 ProxyDHCP 服务 (UDP 67)：只响应 PXEClient，yiaddr 恒为 0.0.0.0
pub async fn run_proxydhcp(state: AppState) {
    let cfg = state.config.read().await.clone();
    if !cfg.proxydhcp.enabled {
        info!("ProxyDHCP 已在配置中禁用");
        return;
    }

    let bind_addr: SocketAddr =
        format!("{}:{}", cfg.proxydhcp.bind_ip, cfg.proxydhcp.dhcp_port)
            .parse()
            .unwrap_or_else(|_| "0.0.0.0:67".parse().unwrap());

    let socket = match bind_udp_broadcast(bind_addr) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("绑定 ProxyDHCP 端口 {} 失败: {}", bind_addr, e);
            error!("{}", msg);
            let mut st = state.service_status.write().await;
            st.proxydhcp_running = false;
            st.proxydhcp_error = Some(msg);
            return;
        }
    };

    {
        let mut st = state.service_status.write().await;
        st.proxydhcp_running = true;
        st.proxydhcp_error = None;
    }
    info!(
        "ProxyDHCP 已启动监听 {}（仅响应 PXEClient，不分配 IP，不干扰主路由 DHCP）",
        bind_addr
    );

    let mut buf = vec![0u8; 2048];
    loop {
        let (len, peer) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                warn!("ProxyDHCP 接收异常: {}", e);
                continue;
            }
        };

        let Some(req) = parse_dhcp_packet(&buf[..len]) else {
            continue;
        };

        // 核心安全阀：忽略所有非 PXEClient 的普通 DHCP 请求！
        let is_pxe = req
            .vendor_class
            .as_deref()
            .map(|s| s.starts_with("PXEClient"))
            .unwrap_or(false);
        if !is_pxe {
            debug!(
                "ProxyDHCP 忽略普通 DHCP 请求: mac={} vendor_class={:?} from={}",
                req.mac, req.vendor_class, peer
            );
            continue;
        }

        let server_ip = resolve_advertise_ip(&state.config.read().await.server.advertise_ip);
        let bootfile = resolve_bootfile(&state, &req, server_ip).await;
        let peer_ip = match peer {
            SocketAddr::V4(v4) => Some(v4.ip().to_string()),
            _ => None,
        };
        update_client_seen(&state, &req, peer_ip.clone()).await;

        let reply_type = match req.msg_type {
            Some(DHCPDISCOVER) => DHCPOFFER,
            Some(DHCPREQUEST) => DHCPACK,
            _ => continue,
        };

        info!(
            "ProxyDHCP 响应: mac={} msg={:?}->{} arch={}({}) user_class={:?} bootfile={} server_ip={}",
            req.mac,
            req.msg_type,
            reply_type,
            req.arch.unwrap_or(999),
            arch_label(req.arch),
            req.user_class,
            bootfile,
            server_ip
        );

        let reply = build_proxy_reply(&req, reply_type, server_ip, &bootfile, true);

        let dst: SocketAddr = if req.ciaddr != [0, 0, 0, 0] {
            SocketAddr::from((Ipv4Addr::from(req.ciaddr), 68))
        } else {
            SocketAddr::from((Ipv4Addr::BROADCAST, 68))
        };

        if let Err(e) = socket.send_to(&reply, dst).await {
            warn!("ProxyDHCP 发送响应到 {} 失败: {}", dst, e);
        }
        state
            .record_event(
                &req.mac,
                "proxydhcp",
                format!("{} -> {} ({})", arch_label(req.arch), bootfile, server_ip),
            )
            .await;
    }
}

/// 启动 PXE Boot Server (UDP 4011)：响应 ProxyDHCP 后续引导请求
pub async fn run_pxe_boot_server(state: AppState) {
    let cfg = state.config.read().await.clone();
    if !cfg.proxydhcp.enabled {
        return;
    }

    let bind_addr: SocketAddr =
        format!("{}:{}", cfg.proxydhcp.bind_ip, cfg.proxydhcp.pxe_port)
            .parse()
            .unwrap_or_else(|_| "0.0.0.0:4011".parse().unwrap());

    let socket = match bind_udp_broadcast(bind_addr) {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("绑定 PXE 4011 端口 {} 失败: {}", bind_addr, e);
            error!("{}", msg);
            let mut st = state.service_status.write().await;
            st.pxe_boot_running = false;
            st.pxe_boot_error = Some(msg);
            return;
        }
    };

    {
        let mut st = state.service_status.write().await;
        st.pxe_boot_running = true;
        st.pxe_boot_error = None;
    }
    info!("PXE Boot Server (4011) 已启动监听 {}", bind_addr);

    let mut buf = vec![0u8; 2048];
    loop {
        let (len, peer) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                warn!("PXE 4011 接收异常: {}", e);
                continue;
            }
        };

        let Some(req) = parse_dhcp_packet(&buf[..len]) else {
            continue;
        };

        let server_ip = resolve_advertise_ip(&state.config.read().await.server.advertise_ip);
        let bootfile = resolve_bootfile(&state, &req, server_ip).await;

        info!(
            "PXE-4011 响应: mac={} arch={} user_class={:?} bootfile={} to={}",
            req.mac,
            arch_label(req.arch),
            req.user_class,
            bootfile,
            peer
        );

        let reply = build_proxy_reply(&req, DHCPACK, server_ip, &bootfile, true);
        if let Err(e) = socket.send_to(&reply, peer).await {
            warn!("PXE-4011 发送响应到 {} 失败: {}", peer, e);
        }
    }
}
