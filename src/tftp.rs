use crate::state::AppState;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

const OP_RRQ: u16 = 1;
const OP_DATA: u16 = 3;
const OP_ACK: u16 = 4;
const OP_ERROR: u16 = 5;
const OP_OACK: u16 = 6;

fn sanitize_tftp_path(base: &Path, requested: &str) -> Option<PathBuf> {
    let trimmed = requested.trim_start_matches('/').trim_start_matches('\\');
    let rel = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(c) => clean.push(c),
            Component::CurDir => {}
            _ => return None, // 拒绝路径穿越 (.., /, Prefix)
        }
    }
    if clean.as_os_str().is_empty() {
        return None;
    }
    Some(base.join(clean))
}

fn parse_rrq(pkt: &[u8]) -> Option<(String, String, HashMap<String, String>)> {
    if pkt.len() < 4 || u16::from_be_bytes([pkt[0], pkt[1]]) != OP_RRQ {
        return None;
    }
    let parts: Vec<&[u8]> = pkt[2..].split(|&b| b == 0).collect();
    if parts.len() < 2 {
        return None;
    }
    let filename = String::from_utf8_lossy(parts[0]).to_string();
    let mode = String::from_utf8_lossy(parts[1]).to_ascii_lowercase();
    let mut opts = HashMap::new();
    let mut idx = 2;
    while idx + 1 < parts.len() && !parts[idx].is_empty() {
        let k = String::from_utf8_lossy(parts[idx]).to_ascii_lowercase();
        let v = String::from_utf8_lossy(parts[idx + 1]).to_string();
        opts.insert(k, v);
        idx += 2;
    }
    Some((filename, mode, opts))
}

fn build_error(code: u16, msg: &str) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(5 + msg.len());
    pkt.extend_from_slice(&OP_ERROR.to_be_bytes());
    pkt.extend_from_slice(&code.to_be_bytes());
    pkt.extend_from_slice(msg.as_bytes());
    pkt.push(0);
    pkt
}

async fn handle_rrq(
    peer: SocketAddr,
    filename: String,
    opts: HashMap<String, String>,
    tftp_dir: PathBuf,
    state: AppState,
) {
    let Some(file_path) = sanitize_tftp_path(&tftp_dir, &filename) else {
        warn!("TFTP 拒绝非法路径请求: {} from {}", filename, peer);
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
            let _ = sock.send_to(&build_error(2, "Access violation"), peer).await;
        }
        return;
    };

    let data = match tokio::fs::read(&file_path).await {
        Ok(d) => d,
        Err(e) => {
            warn!("TFTP 文件不存在 {}: {} (from {})", file_path.display(), e, peer);
            if let Ok(sock) = UdpSocket::bind("0.0.0.0:0").await {
                let _ = sock.send_to(&build_error(1, "File not found"), peer).await;
            }
            return;
        }
    };

    let sock = match UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(e) => {
            error!("TFTP 创建临时传输 socket 失败: {}", e);
            return;
        }
    };

    let mut blksize: usize = 512;
    let mut ack_timeout = Duration::from_secs(3);
    let mut oack_opts: Vec<(String, String)> = Vec::new();

    if let Some(bs_str) = opts.get("blksize") {
        if let Ok(bs) = bs_str.parse::<usize>() {
            blksize = bs.clamp(8, 1468);
            oack_opts.push(("blksize".to_string(), blksize.to_string()));
        }
    }
    if opts.contains_key("tsize") {
        oack_opts.push(("tsize".to_string(), data.len().to_string()));
    }
    if let Some(to_str) = opts.get("timeout") {
        if let Ok(secs) = to_str.parse::<u64>() {
            let clamped = secs.clamp(1, 10);
            ack_timeout = Duration::from_secs(clamped);
            oack_opts.push(("timeout".to_string(), clamped.to_string()));
        }
    }

    info!(
        "TFTP 开始传输: {} ({} bytes, blksize={}) -> {}",
        filename,
        data.len(),
        blksize,
        peer
    );
    state
        .record_event(
            "tftp",
            "tftp_send",
            format!("{} ({} bytes) -> {}", filename, data.len(), peer),
        )
        .await;

    let mut recv_buf = [0u8; 512];

    if !oack_opts.is_empty() {
        let mut oack = Vec::new();
        oack.extend_from_slice(&OP_OACK.to_be_bytes());
        for (k, v) in &oack_opts {
            oack.extend_from_slice(k.as_bytes());
            oack.push(0);
            oack.extend_from_slice(v.as_bytes());
            oack.push(0);
        }
        let mut ok = false;
        for _attempt in 0..5 {
            let _ = sock.send_to(&oack, peer).await;
            if let Ok(Ok((n, _))) = timeout(ack_timeout, sock.recv_from(&mut recv_buf)).await {
                if n >= 4 && u16::from_be_bytes([recv_buf[0], recv_buf[1]]) == OP_ACK {
                    let ack_blk = u16::from_be_bytes([recv_buf[2], recv_buf[3]]);
                    if ack_blk == 0 {
                        ok = true;
                        break;
                    }
                } else if n >= 4 && u16::from_be_bytes([recv_buf[0], recv_buf[1]]) == OP_ERROR {
                    debug!("TFTP 客户端中止 OACK: {}", peer);
                    return;
                }
            }
        }
        if !ok {
            warn!("TFTP OACK 等待确认超时: {} -> {}", filename, peer);
            return;
        }
    }

    let mut block_num: u16 = 1;
    let mut offset: usize = 0;

    loop {
        let end = (offset + blksize).min(data.len());
        let chunk = &data[offset..end];
        let mut pkt = Vec::with_capacity(4 + chunk.len());
        pkt.extend_from_slice(&OP_DATA.to_be_bytes());
        pkt.extend_from_slice(&block_num.to_be_bytes());
        pkt.extend_from_slice(chunk);

        let mut acked = false;
        for _attempt in 0..5 {
            if let Err(e) = sock.send_to(&pkt, peer).await {
                warn!("TFTP 发送 block {} 失败: {}", block_num, e);
                return;
            }
            match timeout(ack_timeout, sock.recv_from(&mut recv_buf)).await {
                Ok(Ok((n, _))) if n >= 4 => {
                    let op = u16::from_be_bytes([recv_buf[0], recv_buf[1]]);
                    if op == OP_ACK {
                        let ack_blk = u16::from_be_bytes([recv_buf[2], recv_buf[3]]);
                        if ack_blk == block_num {
                            acked = true;
                            break;
                        }
                    } else if op == OP_ERROR {
                        debug!("TFTP 客户端返回 ERROR (block {}): {}", block_num, peer);
                        return;
                    }
                }
                _ => {}
            }
        }

        if !acked {
            warn!(
                "TFTP 传输超时中止: {} block={} to {}",
                filename, block_num, peer
            );
            return;
        }

        if chunk.len() < blksize {
            info!("TFTP 传输完成: {} -> {} ({} bytes)", filename, peer, data.len());
            break;
        }
        offset = end;
        block_num = block_num.wrapping_add(1);
    }
}

pub async fn run_tftp_server(state: AppState) {
    let cfg = state.config.read().await.clone();
    if !cfg.tftp.enabled {
        info!("TFTP 已在配置中禁用");
        return;
    }

    let bind_addr: SocketAddr = format!("{}:{}", cfg.tftp.bind_ip, cfg.tftp.port)
        .parse()
        .unwrap_or_else(|_| "0.0.0.0:69".parse().unwrap());

    let socket = match UdpSocket::bind(bind_addr).await {
        Ok(s) => s,
        Err(e) => {
            let msg = format!("绑定 TFTP 端口 {} 失败: {}", bind_addr, e);
            error!("{}", msg);
            let mut st = state.service_status.write().await;
            st.tftp_running = false;
            st.tftp_error = Some(msg);
            return;
        }
    };

    {
        let mut st = state.service_status.write().await;
        st.tftp_running = true;
        st.tftp_error = None;
    }
    let tftp_dir = cfg.tftp_dir();
    let _ = std::fs::create_dir_all(&tftp_dir);
    info!("TFTP 服务已启动监听 {} (目录: {})", bind_addr, tftp_dir.display());

    let mut buf = vec![0u8; 2048];
    loop {
        let (len, peer) = match socket.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(e) => {
                warn!("TFTP 接收异常: {}", e);
                continue;
            }
        };

        let Some((filename, mode, opts)) = parse_rrq(&buf[..len]) else {
            continue;
        };
        debug!("TFTP RRQ: file={} mode={} opts={:?} from={}", filename, mode, opts, peer);

        let dir = state.config.read().await.tftp_dir();
        let st = state.clone();
        tokio::spawn(async move {
            handle_rrq(peer, filename, opts, dir, st).await;
        });
    }
}
