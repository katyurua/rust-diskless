mod config;
mod disk;
mod iscsi;
mod logging;
mod network;
mod proxydhcp;
mod state;
mod tftp;
mod web;
mod wol;

use crate::config::AppConfig;
use crate::iscsi::should_use_tgtd;
use crate::logging::init_logging;
use crate::network::resolve_advertise_ip;
use crate::state::AppState;
use anyhow::Result;
use std::path::PathBuf;
use tracing::{error, info};

fn parse_config_path() -> PathBuf {
    let args: Vec<String> = std::env::args().collect();
    let mut i = 1;
    while i < args.len() {
        if (args[i] == "--config" || args[i] == "-c") && i + 1 < args.len() {
            return PathBuf::from(&args[i + 1]);
        }
        i += 1;
    }
    PathBuf::from("config.toml")
}

#[tokio::main]
async fn main() -> Result<()> {
    let config_path = parse_config_path();
    let cfg = AppConfig::load_or_create(&config_path)?;

    // 确保所需目录存在
    let _ = std::fs::create_dir_all(cfg.images_dir());
    let _ = std::fs::create_dir_all(cfg.tftp_dir());
    let _ = std::fs::create_dir_all(cfg.logs_dir());
    let _ = std::fs::create_dir_all(cfg.effective_overlay_dir());

    let log_file = if cfg.logging.log_to_file {
        Some(cfg.logs_dir().join("rust-diskless.log"))
    } else {
        None
    };
    let log_hub = init_logging(
        &cfg.logging.level,
        cfg.logging.log_to_file,
        cfg.logging.memory_ring_capacity,
        log_file,
    );

    let adv_ip = resolve_advertise_ip(&cfg.server.advertise_ip);
    info!("==========================================");
    info!("rust-diskless 无盘系统服务端 启动中...");
    info!("配置文件: {}", config_path.display());
    info!("数据目录: {}", cfg.data_path().display());
    info!("差分层目录: {}", cfg.effective_overlay_dir().display());
    info!("对外广播 IP: {}", adv_ip);
    info!("最大客户机数量: {}", cfg.server.max_clients);
    info!("==========================================");

    let state = AppState::new(config_path, cfg.clone(), log_hub)?;

    let use_tgtd = should_use_tgtd(&state).await;
    {
        let mut st = state.service_status.write().await;
        st.iscsi_backend = if use_tgtd {
            "tgtd + qemu-nbd".to_string()
        } else {
            "mock (未检测到 tgtd/qemu-img 或手动设置 mock)".to_string()
        };
    }
    info!(
        "iSCSI 后端模式: {}",
        if use_tgtd { "tgtd + qemu-nbd" } else { "mock" }
    );

    // 启动 ProxyDHCP (67) / PXE (4011) / TFTP (69)
    let st1 = state.clone();
    tokio::spawn(async move {
        proxydhcp::run_proxydhcp(st1).await;
    });

    let st2 = state.clone();
    tokio::spawn(async move {
        proxydhcp::run_pxe_boot_server(st2).await;
    });

    let st3 = state.clone();
    tokio::spawn(async move {
        tftp::run_tftp_server(st3).await;
    });

    // 启动 WebUI + iPXE HTTP 服务
    let web_addr = format!("{}:{}", cfg.server.web_bind, cfg.server.web_port);
    let listener = tokio::net::TcpListener::bind(&web_addr).await?;
    info!("WebUI 与 iPXE HTTP 服务已启动: http://{}/ (对外访问: http://{}:{}/)", web_addr, adv_ip, cfg.server.web_port);

    let router = web::build_router(state.clone());
    if let Err(e) = axum::serve(listener, router).await {
        error!("Web 服务异常退出: {}", e);
    }

    Ok(())
}
