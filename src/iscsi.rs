use crate::disk::{command_exists, create_ephemeral_overlay};
use crate::state::{ActiveSession, AppState, DiskImage};
use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use std::path::Path;
use tokio::process::Command;
use tracing::{debug, info, warn};

/// 检测当前后端模式：返回 true 表示使用真实 tgtd + qemu-nbd，false 表示 mock 模拟模式
pub async fn should_use_tgtd(state: &AppState) -> bool {
    let mode = state.config.read().await.server.backend_mode.clone();
    match mode.to_ascii_lowercase().as_str() {
        "mock" => false,
        "tgtd" => true,
        _ => command_exists("tgtadm").await && command_exists("qemu-img").await,
    }
}

/// 销毁客户机旧会话（卸载 iSCSI target、断开 NBD、删除临时差分层）
pub async fn teardown_session(state: &AppState, mac: &str) -> Result<()> {
    let removed = {
        let mut sessions = state.sessions.write().await;
        sessions.remove(mac)
    };

    let Some(session) = removed else {
        return Ok(());
    };

    info!(
        "正在回收客户机 {} 的旧会话 (tid={}, nbd={:?}, overlay={}, mock={})",
        mac, session.tid, session.nbd_dev, session.overlay_path, session.mock
    );

    if !session.mock {
        // 1. 删除 tgtd target
        let tid_str = session.tid.to_string();
        let out = Command::new("tgtadm")
            .args([
                "--lld", "iscsi", "--mode", "target", "--op", "delete", "--force", "--tid",
                &tid_str,
            ])
            .output()
            .await;
        match out {
            Ok(o) if o.status.success() => debug!("已删除 iSCSI target tid={}", session.tid),
            Ok(o) => warn!(
                "删除 iSCSI target tid={} 警告: {}",
                session.tid,
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => warn!("调用 tgtadm 删除 target 失败: {}", e),
        }

        // 2. 断开 qemu-nbd
        if let Some(ref nbd) = session.nbd_dev {
            let out = Command::new("qemu-nbd").args(["-d", nbd]).output().await;
            match out {
                Ok(o) if o.status.success() => debug!("已断开 NBD 设备 {}", nbd),
                Ok(o) => warn!(
                    "断开 NBD 设备 {} 警告: {}",
                    nbd,
                    String::from_utf8_lossy(&o.stderr).trim()
                ),
                Err(e) => warn!("调用 qemu-nbd -d 失败: {}", e),
            }
        }
    }

    // 3. 删除差分层文件，确保下次启动绝对干净
    let overlay_path = Path::new(&session.overlay_path);
    if overlay_path.exists() {
        if let Err(e) = std::fs::remove_file(overlay_path) {
            warn!("删除临时差分层失败 {}: {}", session.overlay_path, e);
        } else {
            info!("已清理临时差分层: {}", session.overlay_path);
        }
    }

    Ok(())
}

/// 为指定客户机准备全新的干净差分层与 iSCSI Target
pub async fn prepare_ephemeral_session(
    state: &AppState,
    mac: &str,
    image: &DiskImage,
    client_ip: Option<String>,
    overlay_storage: &str,
) -> Result<ActiveSession> {
    // 若已存在旧会话，先彻底销毁
    teardown_session(state, mac).await?;

    let cfg = state.config.read().await.clone();
    let use_tgtd = should_use_tgtd(state).await;
    let mock = !use_tgtd;

    let mac_slug = mac.replace(':', "").to_ascii_lowercase();
    let iqn = format!("{}:client-{}", cfg.iscsi.iqn_prefix, mac_slug);

    // 分配独立的 tid 与 nbd index（最多支持少量客户机，基于当前活跃会话查找空闲槽位）
    let (tid, nbd_idx) = {
        let sessions = state.sessions.read().await;
        let used_tids: Vec<u32> = sessions.values().map(|s| s.tid).collect();
        let mut chosen = 1u32;
        while used_tids.contains(&chosen) {
            chosen += 1;
        }
        let nbd_i = cfg.iscsi.nbd_start_index + (chosen - 1);
        (chosen, nbd_i)
    };

    // 决定差分层目录
    let overlay_dir = if overlay_storage == "disk" {
        cfg.data_path().join("overlays")
    } else {
        cfg.effective_overlay_dir()
    };
    std::fs::create_dir_all(&overlay_dir)
        .with_context(|| format!("创建差分层目录失败: {}", overlay_dir.display()))?;
    let overlay_path = overlay_dir.join(format!("{}.cow.qcow2", mac_slug));

    // 创建基于原始 VHDX/VMDK/QCOW2/VDI/RAW 的干净差分层
    create_ephemeral_overlay(
        Path::new(&image.path),
        &image.format,
        &overlay_path,
        mock,
    )
    .await?;

    let mut nbd_dev: Option<String> = None;

    if use_tgtd {
        let has_nbd_tool = command_exists("qemu-nbd").await;
        let backing_for_tgt = if has_nbd_tool {
            // 确保 nbd 设备节点存在
            let dev_path = format!("/dev/nbd{}", nbd_idx);
            if !Path::new(&dev_path).exists() {
                warn!("设备节点 {} 不存在，尝试执行 modprobe nbd", dev_path);
                let _ = Command::new("modprobe")
                    .args(["nbd", "max_part=16"])
                    .output()
                    .await;
            }
            // 先尝试断开可能残留的旧连接
            let _ = Command::new("qemu-nbd").args(["-d", &dev_path]).output().await;

            let out = Command::new("qemu-nbd")
                .args(["-c", &dev_path, "--discard=unmap"])
                .arg(&overlay_path)
                .output()
                .await
                .context("执行 qemu-nbd 连接差分层失败")?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(anyhow!("qemu-nbd 连接失败 ({}): {}", dev_path, stderr.trim()));
            }
            // 等待内核完成 /dev/nbdX 容量探测，避免 tgtd 创建出 Size: 0 MB 的 LUN
            let mut ready_bytes: u64 = 0;
            let sys_size_path = format!("/sys/block/nbd{}/size", nbd_idx);
            for attempt in 0..100 {
                if let Ok(s) = std::fs::read_to_string(&sys_size_path) {
                    if let Ok(sectors) = s.trim().parse::<u64>() {
                        if sectors > 0 {
                            ready_bytes = sectors * 512;
                            debug!(
                                "NBD 容量探测完成: {} = {} bytes (第 {} 次检查)",
                                dev_path, ready_bytes, attempt + 1
                            );
                            break;
                        }
                    }
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
            if ready_bytes == 0 {
                if let Ok(out_sz) = Command::new("blockdev")
                    .args(["--getsize64", &dev_path])
                    .output()
                    .await
                {
                    if let Ok(sz) = String::from_utf8_lossy(&out_sz.stdout).trim().parse::<u64>() {
                        ready_bytes = sz;
                    }
                }
            }
            if ready_bytes == 0 {
                return Err(anyhow!(
                    "qemu-nbd 已连接 {} 但等待 5 秒后设备容量仍为 0，请检查镜像格式或 dmesg 日志",
                    dev_path
                ));
            }
            info!(
                "qemu-nbd 已挂载 {} -> {} ({} bytes)",
                overlay_path.display(),
                dev_path,
                ready_bytes
            );
            nbd_dev = Some(dev_path.clone());
            dev_path
        } else {
            return Err(anyhow!(
                "未检测到 qemu-nbd，无法将 {} 格式差分层挂载为块设备。请在 Alpine 中运行: apk add qemu-tools",
                image.format
            ));
        };

        // 配置 tgtd iSCSI target
        let tid_str = tid.to_string();
        run_tgtadm(&[
            "--lld", "iscsi", "--mode", "target", "--op", "new", "--tid", &tid_str, "--targetname",
            &iqn,
        ])
        .await?;

        run_tgtadm(&[
            "--lld",
            "iscsi",
            "--mode",
            "logicalunit",
            "--op",
            "new",
            "--tid",
            &tid_str,
            "--lun",
            "1",
            "-b",
            &backing_for_tgt,
        ])
        .await?;

        // 限制 ACL：若已知客户机 IP，可精确绑定；否则允许 ALL 方便首次无盘启动
        let acl_target = client_ip.clone().unwrap_or_else(|| "ALL".to_string());
        run_tgtadm(&[
            "--lld",
            "iscsi",
            "--mode",
            "target",
            "--op",
            "bind",
            "--tid",
            &tid_str,
            "-I",
            &acl_target,
        ])
        .await?;

        info!(
            "iSCSI Target 已就绪: tid={} iqn={} backing={} acl={}",
            tid, iqn, backing_for_tgt, acl_target
        );
    } else {
        info!(
            "[Mock模式] 已登记模拟 iSCSI Target: tid={} iqn={} image={}",
            tid, iqn, image.name
        );
    }

    let session = ActiveSession {
        mac: mac.to_string(),
        image_id: image.id.clone(),
        image_name: image.name.clone(),
        iqn,
        tid,
        nbd_dev,
        overlay_path: overlay_path.to_string_lossy().to_string(),
        client_ip,
        started_at: Utc::now(),
        mock,
    };

    state
        .sessions
        .write()
        .await
        .insert(mac.to_string(), session.clone());

    Ok(session)
}

async fn run_tgtadm(args: &[&str]) -> Result<()> {
    debug!("执行命令: tgtadm {}", args.join(" "));
    let out = Command::new("tgtadm")
        .args(args)
        .output()
        .await
        .context("执行 tgtadm 失败")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!(
            "tgtadm 执行失败 ({}): {}",
            args.join(" "),
            stderr.trim()
        ));
    }
    Ok(())
}
