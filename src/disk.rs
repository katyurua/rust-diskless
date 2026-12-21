use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::{debug, info, warn};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiskInspectInfo {
    pub format: String,
    pub virtual_size: u64,
    pub actual_size: u64,
    pub backing_filename: Option<String>,
}

pub fn is_supported_extension(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        "vhdx" | "vhd" | "vmdk" | "qcow2" | "qcow" | "vdi" | "raw" | "img" | "iso"
    )
}

pub fn guess_format_from_path(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "vhdx" => "vhdx".to_string(),
        "vhd" => "vpc".to_string(),
        "vmdk" => "vmdk".to_string(),
        "qcow2" | "qcow" => "qcow2".to_string(),
        "vdi" => "vdi".to_string(),
        "iso" => "raw".to_string(),
        "raw" | "img" => "raw".to_string(),
        _ => "raw".to_string(),
    }
}

pub async fn command_exists(name: &str) -> bool {
    Command::new("which")
        .arg(name)
        .output()
        .await
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// 调用 qemu-img info 获取虚拟磁盘格式、虚拟大小、实际占用大小
pub async fn inspect_disk(path: &Path) -> Result<DiskInspectInfo> {
    if !path.exists() {
        return Err(anyhow!("镜像文件不存在: {}", path.display()));
    }

    let file_size = std::fs::metadata(path)
        .map(|m| m.len())
        .unwrap_or(0);

    if !command_exists("qemu-img").await {
        let fmt = guess_format_from_path(path);
        warn!(
            "未检测到 qemu-img，将按扩展名推断格式 ({})，文件大小 {} 字节",
            fmt, file_size
        );
        return Ok(DiskInspectInfo {
            format: fmt,
            virtual_size: file_size,
            actual_size: file_size,
            backing_filename: None,
        });
    }

    let output = Command::new("qemu-img")
        .args(["info", "--output=json"])
        .arg(path)
        .output()
        .await
        .context("执行 qemu-img info 失败")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        warn!("qemu-img info 返回非零状态: {}，回退为扩展名推断", stderr.trim());
        return Ok(DiskInspectInfo {
            format: guess_format_from_path(path),
            virtual_size: file_size,
            actual_size: file_size,
            backing_filename: None,
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    debug!("qemu-img info output for {}: {}", path.display(), stdout.trim());

    let val: serde_json::Value =
        serde_json::from_str(&stdout).context("解析 qemu-img JSON 输出失败")?;
    let format = val
        .get("format")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .unwrap_or_else(|| guess_format_from_path(path));
    let virtual_size = val
        .get("virtual-size")
        .and_then(|v| v.as_u64())
        .unwrap_or(file_size);
    let actual_size = val
        .get("actual-size")
        .and_then(|v| v.as_u64())
        .unwrap_or(file_size);
    let backing_filename = val
        .get("backing-filename")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());

    Ok(DiskInspectInfo {
        format,
        virtual_size,
        actual_size,
        backing_filename,
    })
}

/// 为客户机创建基于原盘的临时 CoW 差分层（每次重启销毁重建，保证干净系统）
pub async fn create_ephemeral_overlay(
    base_path: &Path,
    base_format: &str,
    overlay_path: &Path,
    mock: bool,
) -> Result<()> {
    if let Some(parent) = overlay_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建差分层目录失败: {}", parent.display()))?;
    }

    if overlay_path.exists() {
        let _ = std::fs::remove_file(overlay_path);
    }

    if mock || !command_exists("qemu-img").await {
        info!(
            "[模拟/无qemu-img] 创建差分层占位文件: {} -> {}",
            overlay_path.display(),
            base_path.display()
        );
        std::fs::write(overlay_path, b"mock-overlay")
            .with_context(|| format!("写入模拟差分层失败: {}", overlay_path.display()))?;
        return Ok(());
    }

    let output = Command::new("qemu-img")
        .args([
            "create",
            "-f",
            "qcow2",
            "-F",
            base_format,
            "-b",
        ])
        .arg(base_path)
        .arg(overlay_path)
        .output()
        .await
        .context("执行 qemu-img create 失败")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("创建差分层失败: {}", stderr.trim()));
    }

    info!(
        "已创建干净差分层: {} (backing={} format={})",
        overlay_path.display(),
        base_path.display(),
        base_format
    );
    Ok(())
}

/// 转换虚拟磁盘格式（如 VHDX/VMDK -> QCOW2 或 RAW）
pub async fn convert_disk(
    src_path: &Path,
    src_format: &str,
    dst_path: &Path,
    dst_format: &str,
) -> Result<PathBuf> {
    if !command_exists("qemu-img").await {
        return Err(anyhow!("未安装 qemu-img，无法执行格式转换"));
    }

    info!(
        "开始转换镜像: {} ({}) -> {} ({})",
        src_path.display(),
        src_format,
        dst_path.display(),
        dst_format
    );

    let output = Command::new("qemu-img")
        .args(["convert", "-f", src_format, "-O", dst_format])
        .arg(src_path)
        .arg(dst_path)
        .output()
        .await
        .context("执行 qemu-img convert 失败")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(anyhow!("镜像转换失败: {}", stderr.trim()));
    }

    info!("镜像转换完成: {}", dst_path.display());
    Ok(dst_path.to_path_buf())
}
