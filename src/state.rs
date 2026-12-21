use crate::config::AppConfig;
use crate::logging::LogHub;
use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::RwLock;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskImage {
    pub id: String,
    pub name: String,
    pub filename: String,
    pub path: String,
    pub format: String,
    pub virtual_size: u64,
    pub actual_size: u64,
    pub is_default: bool,
    /// "both" | "uefi" | "bios"
    pub firmware_hint: String,
    pub notes: String,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientRecord {
    pub mac: String,
    pub name: String,
    /// "auto" | "uefi" | "bios"
    pub firmware_mode: String,
    pub image_id: Option<String>,
    /// "tmpfs" | "disk"
    pub overlay_storage: String,
    pub auto_reset_on_boot: bool,
    pub keep_san: bool,
    pub notes: String,
    pub last_seen: Option<DateTime<Utc>>,
    pub last_ip: Option<String>,
    pub last_arch: Option<String>,
    pub last_boot_at: Option<DateTime<Utc>>,
    pub boot_count: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSession {
    pub mac: String,
    pub image_id: String,
    pub image_name: String,
    pub iqn: String,
    pub tid: u32,
    pub nbd_dev: Option<String>,
    pub overlay_path: String,
    pub client_ip: Option<String>,
    pub started_at: DateTime<Utc>,
    pub mock: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootEvent {
    pub timestamp: DateTime<Utc>,
    pub mac: String,
    pub event_type: String,
    pub detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistentState {
    pub images: Vec<DiskImage>,
    pub clients: Vec<ClientRecord>,
    pub recent_events: Vec<BootEvent>,
}

#[derive(Clone)]
pub struct AppState {
    pub config_path: PathBuf,
    pub config: Arc<RwLock<AppConfig>>,
    pub store: Arc<RwLock<PersistentState>>,
    pub sessions: Arc<RwLock<HashMap<String, ActiveSession>>>,
    pub log_hub: LogHub,
    pub started_at: DateTime<Utc>,
    pub service_status: Arc<RwLock<ServiceStatus>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub proxydhcp_running: bool,
    pub proxydhcp_error: Option<String>,
    pub pxe_boot_running: bool,
    pub pxe_boot_error: Option<String>,
    pub tftp_running: bool,
    pub tftp_error: Option<String>,
    pub iscsi_backend: String,
}

impl AppState {
    pub fn new(config_path: PathBuf, config: AppConfig, log_hub: LogHub) -> Result<Self> {
        let store = load_state(&config.state_file())?;
        Ok(Self {
            config_path,
            config: Arc::new(RwLock::new(config)),
            store: Arc::new(RwLock::new(store)),
            sessions: Arc::new(RwLock::new(HashMap::new())),
            log_hub,
            started_at: Utc::now(),
            service_status: Arc::new(RwLock::new(ServiceStatus::default())),
        })
    }

    pub async fn persist(&self) -> Result<()> {
        let path = self.config.read().await.state_file();
        let data = self.store.read().await.clone();
        save_state(&path, &data)
    }

    pub async fn record_event(&self, mac: &str, event_type: &str, detail: String) {
        let mut store = self.store.write().await;
        store.recent_events.insert(
            0,
            BootEvent {
                timestamp: Utc::now(),
                mac: mac.to_string(),
                event_type: event_type.to_string(),
                detail,
            },
        );
        if store.recent_events.len() > 200 {
            store.recent_events.truncate(200);
        }
        drop(store);
        let _ = self.persist().await;
    }
}

fn load_state(path: &Path) -> Result<PersistentState> {
    if path.exists() {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取状态文件失败: {}", path.display()))?;
        let state: PersistentState = serde_json::from_str(&text)
            .with_context(|| format!("解析状态文件失败: {}", path.display()))?;
        Ok(state)
    } else {
        Ok(PersistentState::default())
    }
}

fn save_state(path: &Path, state: &PersistentState) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(state).context("序列化状态失败")?;
    std::fs::write(path, json)
        .with_context(|| format!("写入状态文件失败: {}", path.display()))?;
    Ok(())
}
