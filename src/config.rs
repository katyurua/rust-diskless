use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub logging: LoggingConfig,
    pub proxydhcp: ProxyDhcpConfig,
    pub tftp: TftpConfig,
    pub iscsi: IscsiConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub advertise_ip: String,
    pub data_dir: String,
    pub overlay_dir: String,
    pub max_clients: usize,
    pub web_bind: String,
    pub web_port: u16,
    pub admin_password: String,
    /// "auto" | "tgtd" | "mock"
    pub backend_mode: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LoggingConfig {
    pub level: String,
    pub log_to_file: bool,
    pub memory_ring_capacity: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ProxyDhcpConfig {
    pub enabled: bool,
    pub bind_ip: String,
    pub dhcp_port: u16,
    pub pxe_port: u16,
    pub bios_bootfile: String,
    pub uefi_x64_bootfile: String,
    pub uefi_arm64_bootfile: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct TftpConfig {
    pub enabled: bool,
    pub bind_ip: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IscsiConfig {
    pub port: u16,
    pub iqn_prefix: String,
    pub auto_reset_on_boot: bool,
    pub prefer_tmpfs: bool,
    pub nbd_start_index: u32,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            server: ServerConfig::default(),
            logging: LoggingConfig::default(),
            proxydhcp: ProxyDhcpConfig::default(),
            tftp: TftpConfig::default(),
            iscsi: IscsiConfig::default(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            advertise_ip: String::new(),
            data_dir: "./data".to_string(),
            overlay_dir: "/dev/shm/rust-diskless".to_string(),
            max_clients: 2,
            web_bind: "0.0.0.0".to_string(),
            web_port: 8080,
            admin_password: String::new(),
            backend_mode: "auto".to_string(),
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "debug".to_string(),
            log_to_file: true,
            memory_ring_capacity: 5000,
        }
    }
}

impl Default for ProxyDhcpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_ip: "0.0.0.0".to_string(),
            dhcp_port: 67,
            pxe_port: 4011,
            bios_bootfile: "undionly.kpxe".to_string(),
            uefi_x64_bootfile: "snponly.efi".to_string(),
            uefi_arm64_bootfile: "ipxe-arm64.efi".to_string(),
        }
    }
}

impl Default for TftpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            bind_ip: "0.0.0.0".to_string(),
            port: 69,
        }
    }
}

impl Default for IscsiConfig {
    fn default() -> Self {
        Self {
            port: 3260,
            iqn_prefix: "iqn.2026-12.local.diskless".to_string(),
            auto_reset_on_boot: true,
            prefer_tmpfs: true,
            nbd_start_index: 0,
        }
    }
}

impl AppConfig {
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            let content = std::fs::read_to_string(path)
                .with_context(|| format!("读取配置文件失败: {}", path.display()))?;
            let cfg: AppConfig = toml::from_str(&content)
                .with_context(|| format!("解析配置文件失败: {}", path.display()))?;
            Ok(cfg)
        } else {
            let cfg = AppConfig::default();
            cfg.save(path)?;
            Ok(cfg)
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let content = toml::to_string_pretty(self).context("序列化配置失败")?;
        std::fs::write(path, content)
            .with_context(|| format!("写入配置文件失败: {}", path.display()))?;
        Ok(())
    }

    pub fn data_path(&self) -> PathBuf {
        PathBuf::from(&self.server.data_dir)
    }

    pub fn images_dir(&self) -> PathBuf {
        self.data_path().join("images")
    }

    pub fn tftp_dir(&self) -> PathBuf {
        self.data_path().join("tftp")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.data_path().join("logs")
    }

    pub fn state_file(&self) -> PathBuf {
        self.data_path().join("state.json")
    }

    pub fn effective_overlay_dir(&self) -> PathBuf {
        if self.iscsi.prefer_tmpfs && Path::new("/dev/shm").exists() {
            PathBuf::from(&self.server.overlay_dir)
        } else {
            self.data_path().join("overlays")
        }
    }
}
