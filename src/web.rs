use crate::config::AppConfig;
use crate::disk::{command_exists, convert_disk, inspect_disk, is_supported_extension};
use crate::iscsi::{prepare_ephemeral_session, should_use_tgtd, teardown_session};
use crate::network::{normalize_mac, resolve_advertise_ip};
use crate::state::{AppState, ClientRecord, DiskImage};
use crate::wol::send_wol;
use axum::extract::{DefaultBodyLimit, Multipart, Path as AxumPath, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tower_http::cors::CorsLayer;
use tracing::{error, info, warn};
use uuid::Uuid;

const WEBUI_HTML: &str = include_str!("webui.html");

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_webui))
        .route("/api/health", get(api_health))
        .route("/api/dashboard", get(api_dashboard))
        .route("/api/images", get(api_list_images))
        .route("/api/images/import", post(api_import_image))
        .route("/api/images/upload", post(api_upload_image))
        .route("/api/images/:id/default", post(api_set_default_image))
        .route("/api/images/:id/convert", post(api_convert_image))
        .route("/api/images/:id", delete(api_delete_image))
        .route("/api/clients", get(api_list_clients).post(api_add_client))
        .route("/api/clients/:mac", put(api_update_client).delete(api_delete_client))
        .route("/api/clients/:mac/reset", post(api_reset_client))
        .route("/api/clients/:mac/wol", post(api_wol_client))
        .route("/api/sessions", get(api_list_sessions))
        .route("/api/sessions/reset-all", post(api_reset_all_sessions))
        .route("/api/settings", get(api_get_settings).put(api_update_settings))
        .route("/api/logs", get(api_get_logs).delete(api_clear_logs))
        .route("/api/logs/level", post(api_set_log_level))
        .route("/api/bootfiles", get(api_list_bootfiles))
        .route("/api/bootfiles/upload", post(api_upload_bootfile))
        .route("/api/bootfiles/:name", delete(api_delete_bootfile))
        .route("/api/diagnostics", get(api_diagnostics))
        // iPXE 动态引导脚本（同时兼容 /boot/auto.ipxe 与 /boot/<mac>.ipxe）
        .route("/boot/auto.ipxe", get(ipxe_auto_script))
        .route("/boot/:mac_param", get(ipxe_mac_script))
        .layer(DefaultBodyLimit::disable())
        .layer(CorsLayer::permissive())
        .with_state(state)
}

async fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let pwd = state.config.read().await.server.admin_password.clone();
    if pwd.trim().is_empty() {
        return Ok(());
    }
    let header_pwd = headers
        .get("x-admin-password")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.strip_prefix("Bearer "))
                .map(|s| s.to_string())
        });

    if header_pwd.as_deref() == Some(pwd.as_str()) {
        Ok(())
    } else {
        Err((
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({ "error": "需要管理密码认证 (admin_password)" })),
        )
            .into_response())
    }
}

fn json_err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(serde_json::json!({ "error": msg.into() }))).into_response()
}

async fn serve_webui() -> Html<&'static str> {
    Html(WEBUI_HTML)
}

async fn api_health() -> impl IntoResponse {
    Json(serde_json::json!({ "ok": true, "service": "rust-diskless" }))
}

async fn api_dashboard(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let cfg = state.config.read().await.clone();
    let store = state.store.read().await.clone();
    let sessions: Vec<_> = state.sessions.read().await.values().cloned().collect();
    let status = state.service_status.read().await.clone();
    let adv_ip = resolve_advertise_ip(&cfg.server.advertise_ip).to_string();

    let shm_free_bytes = read_dir_free_space("/dev/shm");
    let data_free_bytes = read_dir_free_space(&cfg.server.data_dir);

    Json(serde_json::json!({
        "advertise_ip": adv_ip,
        "max_clients": cfg.server.max_clients,
        "client_count": store.clients.len(),
        "active_session_count": sessions.len(),
        "image_count": store.images.len(),
        "overlay_dir": cfg.effective_overlay_dir().to_string_lossy(),
        "shm_free_bytes": shm_free_bytes,
        "data_free_bytes": data_free_bytes,
        "started_at": state.started_at,
        "service_status": status,
        "recent_events": store.recent_events.iter().take(30).cloned().collect::<Vec<_>>(),
        "log_level": cfg.logging.level,
        "log_to_file": cfg.logging.log_to_file,
        "auto_reset_on_boot": cfg.iscsi.auto_reset_on_boot,
    }))
    .into_response()
}

fn read_dir_free_space(path: &str) -> Option<u64> {
    let out = std::process::Command::new("df")
        .args(["-Pk", path])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let cols: Vec<&str> = line.split_whitespace().collect();
    let avail_kb = cols.get(3)?.parse::<u64>().ok()?;
    Some(avail_kb * 1024)
}

async fn api_list_images(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let images = state.store.read().await.images.clone();
    Json(images).into_response()
}

#[derive(Debug, Deserialize)]
struct ImportImageReq {
    path: String,
    name: Option<String>,
    firmware_hint: Option<String>,
    notes: Option<String>,
    set_default: Option<bool>,
}

async fn api_import_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ImportImageReq>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let src = PathBuf::from(req.path.trim());
    if !src.exists() {
        return json_err(StatusCode::BAD_REQUEST, format!("文件不存在: {}", src.display()));
    }
    if !is_supported_extension(&src) {
        return json_err(
            StatusCode::BAD_REQUEST,
            "不支持的镜像扩展名，支持: vhdx, vhd, vmdk, qcow2, vdi, raw, img, iso",
        );
    }

    let info = match inspect_disk(&src).await {
        Ok(i) => i,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let filename = src
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("disk.img")
        .to_string();
    let display_name = req
        .name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| filename.clone());

    let mut store = state.store.write().await;
    let should_default = req.set_default.unwrap_or(store.images.is_empty());
    if should_default {
        for img in &mut store.images {
            img.is_default = false;
        }
    }

    let image = DiskImage {
        id: Uuid::new_v4().to_string(),
        name: display_name,
        filename,
        path: src.to_string_lossy().to_string(),
        format: info.format,
        virtual_size: info.virtual_size,
        actual_size: info.actual_size,
        is_default: should_default,
        firmware_hint: req.firmware_hint.unwrap_or_else(|| "both".to_string()),
        notes: req.notes.unwrap_or_default(),
        created_at: Utc::now(),
    };

    info!(
        "已导入本地镜像: name={} format={} path={} virtual_size={} actual_size={}",
        image.name, image.format, image.path, image.virtual_size, image.actual_size
    );
    store.images.push(image.clone());
    drop(store);
    let _ = state.persist().await;
    state
        .record_event("system", "image_import", format!("导入镜像 {} ({})", image.name, image.format))
        .await;

    Json(image).into_response()
}

async fn api_upload_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let images_dir = state.config.read().await.images_dir();
    if let Err(e) = std::fs::create_dir_all(&images_dir) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let mut saved_path: Option<PathBuf> = None;
    let mut orig_name = String::new();
    let mut display_name = String::new();
    let mut firmware_hint = "both".to_string();
    let mut notes = String::new();

    while let Ok(Some(mut field)) = multipart.next_field().await {
        let name = field.name().unwrap_or("").to_string();
        if name == "file" {
            let raw_fn = field.file_name().unwrap_or("uploaded.vhdx").to_string();
            let safe_fn = Path::new(&raw_fn)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("uploaded.vhdx")
                .to_string();
            orig_name = safe_fn.clone();
            let dst = images_dir.join(&safe_fn);
            if !is_supported_extension(&dst) {
                return json_err(
                    StatusCode::BAD_REQUEST,
                    "不支持的镜像扩展名，支持: vhdx, vhd, vmdk, qcow2, vdi, raw, img, iso",
                );
            }
            let mut file = match tokio::fs::File::create(&dst).await {
                Ok(f) => f,
                Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            while let Ok(Some(chunk)) = field.chunk().await {
                if let Err(e) = file.write_all(&chunk).await {
                    return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
                }
            }
            let _ = file.flush().await;
            saved_path = Some(dst);
        } else if name == "name" {
            if let Ok(t) = field.text().await {
                display_name = t;
            }
        } else if name == "firmware_hint" {
            if let Ok(t) = field.text().await {
                if !t.is_empty() {
                    firmware_hint = t;
                }
            }
        } else if name == "notes" {
            if let Ok(t) = field.text().await {
                notes = t;
            }
        }
    }

    let Some(dst) = saved_path else {
        return json_err(StatusCode::BAD_REQUEST, "未收到镜像文件字段 (file)");
    };

    let info = match inspect_disk(&dst).await {
        Ok(i) => i,
        Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut store = state.store.write().await;
    let is_default = store.images.is_empty();
    let image = DiskImage {
        id: Uuid::new_v4().to_string(),
        name: if display_name.trim().is_empty() {
            orig_name.clone()
        } else {
            display_name
        },
        filename: orig_name,
        path: dst.to_string_lossy().to_string(),
        format: info.format,
        virtual_size: info.virtual_size,
        actual_size: info.actual_size,
        is_default,
        firmware_hint,
        notes,
        created_at: Utc::now(),
    };
    info!("已上传镜像: name={} format={} path={}", image.name, image.format, image.path);
    store.images.push(image.clone());
    drop(store);
    let _ = state.persist().await;

    Json(image).into_response()
}

async fn api_set_default_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let mut store = state.store.write().await;
    let mut found = false;
    for img in &mut store.images {
        if img.id == id {
            img.is_default = true;
            found = true;
        } else {
            img.is_default = false;
        }
    }
    if !found {
        return json_err(StatusCode::NOT_FOUND, "未找到镜像");
    }
    drop(store);
    let _ = state.persist().await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Debug, Deserialize)]
struct ConvertReq {
    target_format: String,
}

async fn api_convert_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<ConvertReq>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let target_fmt = req.target_format.to_ascii_lowercase();
    if !matches!(target_fmt.as_str(), "qcow2" | "raw") {
        return json_err(StatusCode::BAD_REQUEST, "仅支持转换为 qcow2 或 raw");
    }
    let src_img = {
        let store = state.store.read().await;
        store.images.iter().find(|i| i.id == id).cloned()
    };
    let Some(img) = src_img else {
        return json_err(StatusCode::NOT_FOUND, "未找到镜像");
    };

    let images_dir = state.config.read().await.images_dir();
    let stem = Path::new(&img.filename)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("converted");
    let dst_filename = format!("{}.{}.{}", stem, Utc::now().format("%H%M%S"), target_fmt);
    let dst_path = images_dir.join(&dst_filename);

    if let Err(e) = convert_disk(Path::new(&img.path), &img.format, &dst_path, &target_fmt).await {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let info = inspect_disk(&dst_path).await.ok();
    let new_img = DiskImage {
        id: Uuid::new_v4().to_string(),
        name: format!("{} ({})", img.name, target_fmt.to_uppercase()),
        filename: dst_filename,
        path: dst_path.to_string_lossy().to_string(),
        format: target_fmt,
        virtual_size: info.as_ref().map(|i| i.virtual_size).unwrap_or(img.virtual_size),
        actual_size: info.as_ref().map(|i| i.actual_size).unwrap_or(img.actual_size),
        is_default: false,
        firmware_hint: img.firmware_hint,
        notes: format!("由 {} 转换生成", img.name),
        created_at: Utc::now(),
    };
    state.store.write().await.images.push(new_img.clone());
    let _ = state.persist().await;
    Json(new_img).into_response()
}

#[derive(Debug, Deserialize)]
struct DeleteImgQuery {
    delete_file: Option<bool>,
}

async fn api_delete_image(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(id): AxumPath<String>,
    Query(q): Query<DeleteImgQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let mut store = state.store.write().await;
    let Some(pos) = store.images.iter().position(|i| i.id == id) else {
        return json_err(StatusCode::NOT_FOUND, "未找到镜像");
    };
    let removed = store.images.remove(pos);
    for c in &mut store.clients {
        if c.image_id.as_deref() == Some(id.as_str()) {
            c.image_id = None;
        }
    }
    drop(store);
    let _ = state.persist().await;

    if q.delete_file.unwrap_or(false) {
        let _ = std::fs::remove_file(&removed.path);
    }
    info!("已移除镜像: {} (delete_file={})", removed.name, q.delete_file.unwrap_or(false));
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_list_clients(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let clients = state.store.read().await.clients.clone();
    Json(clients).into_response()
}

#[derive(Debug, Deserialize)]
struct ClientUpsertReq {
    mac: Option<String>,
    name: String,
    firmware_mode: Option<String>,
    image_id: Option<String>,
    overlay_storage: Option<String>,
    auto_reset_on_boot: Option<bool>,
    keep_san: Option<bool>,
    notes: Option<String>,
}

async fn api_add_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<ClientUpsertReq>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let max_clients = state.config.read().await.server.max_clients;
    let Some(mac_raw) = req.mac else {
        return json_err(StatusCode::BAD_REQUEST, "MAC 地址不能为空");
    };
    let Some(mac) = normalize_mac(&mac_raw) else {
        return json_err(StatusCode::BAD_REQUEST, "无效的 MAC 地址格式");
    };

    let mut store = state.store.write().await;
    if store.clients.iter().any(|c| c.mac == mac) {
        return json_err(StatusCode::CONFLICT, format!("客户机 {} 已存在", mac));
    }
    if store.clients.len() >= max_clients {
        return json_err(
            StatusCode::BAD_REQUEST,
            format!("已达到最大客户机数量限制 ({} 台)", max_clients),
        );
    }

    let client = ClientRecord {
        mac: mac.clone(),
        name: req.name,
        firmware_mode: req.firmware_mode.unwrap_or_else(|| "auto".to_string()),
        image_id: req.image_id.filter(|s| !s.is_empty()),
        overlay_storage: req.overlay_storage.unwrap_or_else(|| "tmpfs".to_string()),
        auto_reset_on_boot: req.auto_reset_on_boot.unwrap_or(true),
        keep_san: req.keep_san.unwrap_or(false),
        notes: req.notes.unwrap_or_default(),
        last_seen: None,
        last_ip: None,
        last_arch: None,
        last_boot_at: None,
        boot_count: 0,
    };
    store.clients.push(client.clone());
    drop(store);
    let _ = state.persist().await;
    info!("已添加客户机: {} ({})", client.name, client.mac);
    Json(client).into_response()
}

async fn api_update_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(mac_param): AxumPath<String>,
    Json(req): Json<ClientUpsertReq>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let Some(mac) = normalize_mac(&mac_param) else {
        return json_err(StatusCode::BAD_REQUEST, "无效的 MAC 地址");
    };
    let mut store = state.store.write().await;
    let Some(c) = store.clients.iter_mut().find(|c| c.mac == mac) else {
        return json_err(StatusCode::NOT_FOUND, "未找到客户机");
    };
    c.name = req.name;
    if let Some(fw) = req.firmware_mode {
        c.firmware_mode = fw;
    }
    c.image_id = req.image_id.filter(|s| !s.is_empty());
    if let Some(ov) = req.overlay_storage {
        c.overlay_storage = ov;
    }
    if let Some(ar) = req.auto_reset_on_boot {
        c.auto_reset_on_boot = ar;
    }
    if let Some(ks) = req.keep_san {
        c.keep_san = ks;
    }
    if let Some(notes) = req.notes {
        c.notes = notes;
    }
    let updated = c.clone();
    drop(store);
    let _ = state.persist().await;
    Json(updated).into_response()
}

async fn api_delete_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(mac_param): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let Some(mac) = normalize_mac(&mac_param) else {
        return json_err(StatusCode::BAD_REQUEST, "无效的 MAC 地址");
    };
    let _ = teardown_session(&state, &mac).await;
    let mut store = state.store.write().await;
    store.clients.retain(|c| c.mac != mac);
    drop(store);
    let _ = state.persist().await;
    info!("已删除客户机: {}", mac);
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_reset_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(mac_param): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let Some(mac) = normalize_mac(&mac_param) else {
        return json_err(StatusCode::BAD_REQUEST, "无效的 MAC 地址");
    };
    match teardown_session(&state, &mac).await {
        Ok(()) => {
            state
                .record_event(&mac, "reset", "手动重置还原点，已销毁临时差分层".to_string())
                .await;
            Json(serde_json::json!({ "ok": true, "message": "已销毁临时差分层，下次启动即为干净系统" })).into_response()
        }
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_wol_client(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(mac_param): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let Some(mac) = normalize_mac(&mac_param) else {
        return json_err(StatusCode::BAD_REQUEST, "无效的 MAC 地址");
    };
    match send_wol(&mac, None) {
        Ok(()) => {
            state.record_event(&mac, "wol", "发送 Wake-on-LAN 唤醒包".to_string()).await;
            Json(serde_json::json!({ "ok": true })).into_response()
        }
        Err(e) => json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn api_list_sessions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let sessions: Vec<_> = state.sessions.read().await.values().cloned().collect();
    Json(sessions).into_response()
}

async fn api_reset_all_sessions(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let macs: Vec<String> = state.sessions.read().await.keys().cloned().collect();
    for mac in macs {
        let _ = teardown_session(&state, &mac).await;
    }
    state
        .record_event("system", "reset_all", "已清空全部活跃会话与临时差分层".to_string())
        .await;
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_get_settings(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let cfg = state.config.read().await.clone();
    Json(cfg).into_response()
}

async fn api_update_settings(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(new_cfg): Json<AppConfig>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    if let Err(e) = new_cfg.save(&state.config_path) {
        return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let _ = state.log_hub.set_level(&new_cfg.logging.level);
    state.log_hub.set_log_to_file(new_cfg.logging.log_to_file);
    *state.config.write().await = new_cfg.clone();

    let use_tgtd = should_use_tgtd(&state).await;
    state.service_status.write().await.iscsi_backend = if use_tgtd {
        "tgtd + qemu-nbd".to_string()
    } else {
        "mock (未检测到 tgtd/qemu-img 或手动设置 mock)".to_string()
    };

    info!("系统设置已更新并保存到 {} (部分网络端口更改需重启服务生效)", state.config_path.display());
    Json(serde_json::json!({ "ok": true, "config": new_cfg })).into_response()
}

#[derive(Debug, Deserialize)]
struct LogQuery {
    since_id: Option<u64>,
    level: Option<String>,
    q: Option<String>,
}

async fn api_get_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<LogQuery>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let entries = state
        .log_hub
        .list(query.since_id, query.level.as_deref(), query.q.as_deref());
    Json(entries).into_response()
}

async fn api_clear_logs(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    state.log_hub.clear();
    Json(serde_json::json!({ "ok": true })).into_response()
}

#[derive(Debug, Deserialize)]
struct LogLevelReq {
    level: String,
    log_to_file: Option<bool>,
}

async fn api_set_log_level(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(req): Json<LogLevelReq>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    if let Err(e) = state.log_hub.set_level(&req.level) {
        return json_err(StatusCode::BAD_REQUEST, format!("无效日志级别: {}", e));
    }
    {
        let mut cfg = state.config.write().await;
        cfg.logging.level = req.level.clone();
        if let Some(f) = req.log_to_file {
            cfg.logging.log_to_file = f;
            state.log_hub.set_log_to_file(f);
        }
        let _ = cfg.save(&state.config_path);
    }
    info!("日志级别已动态调整为: {}", req.level);
    Json(serde_json::json!({ "ok": true, "level": req.level })).into_response()
}

#[derive(Debug, Serialize)]
struct BootfileInfo {
    name: String,
    size: u64,
    role: String,
}

async fn api_list_bootfiles(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let cfg = state.config.read().await.clone();
    let dir = cfg.tftp_dir();
    let _ = std::fs::create_dir_all(&dir);
    let mut files = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let role = if name == cfg.proxydhcp.bios_bootfile {
                        "Legacy BIOS 引导".to_string()
                    } else if name == cfg.proxydhcp.uefi_x64_bootfile {
                        "UEFI x64 引导".to_string()
                    } else if name == cfg.proxydhcp.uefi_arm64_bootfile {
                        "UEFI ARM64 引导".to_string()
                    } else {
                        "其他文件".to_string()
                    };
                    files.push(BootfileInfo {
                        name,
                        size: meta.len(),
                        role,
                    });
                }
            }
        }
    }
    files.sort_by(|a, b| a.name.cmp(&b.name));
    Json(serde_json::json!({
        "tftp_dir": dir.to_string_lossy(),
        "expected": {
            "bios": cfg.proxydhcp.bios_bootfile,
            "uefi_x64": cfg.proxydhcp.uefi_x64_bootfile,
            "uefi_arm64": cfg.proxydhcp.uefi_arm64_bootfile,
        },
        "files": files,
    }))
    .into_response()
}

async fn api_upload_bootfile(
    State(state): State<AppState>,
    headers: HeaderMap,
    mut multipart: Multipart,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let dir = state.config.read().await.tftp_dir();
    let _ = std::fs::create_dir_all(&dir);

    while let Ok(Some(mut field)) = multipart.next_field().await {
        if field.name() == Some("file") {
            let raw = field.file_name().unwrap_or("bootfile").to_string();
            let safe = Path::new(&raw)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("bootfile")
                .to_string();
            let dst = dir.join(&safe);
            let mut file = match tokio::fs::File::create(&dst).await {
                Ok(f) => f,
                Err(e) => return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            };
            while let Ok(Some(chunk)) = field.chunk().await {
                if let Err(e) = file.write_all(&chunk).await {
                    return json_err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
                }
            }
            info!("已上传 TFTP 引导文件: {}", dst.display());
            return Json(serde_json::json!({ "ok": true, "name": safe })).into_response();
        }
    }
    json_err(StatusCode::BAD_REQUEST, "未收到引导文件 (file)")
}

async fn api_delete_bootfile(
    State(state): State<AppState>,
    headers: HeaderMap,
    AxumPath(name): AxumPath<String>,
) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let safe = Path::new(&name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if safe.is_empty() {
        return json_err(StatusCode::BAD_REQUEST, "无效文件名");
    }
    let path = state.config.read().await.tftp_dir().join(safe);
    if path.exists() {
        let _ = std::fs::remove_file(&path);
    }
    Json(serde_json::json!({ "ok": true })).into_response()
}

async fn api_diagnostics(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(resp) = check_auth(&state, &headers).await {
        return resp;
    }
    let cfg = state.config.read().await.clone();
    let has_qemu_img = command_exists("qemu-img").await;
    let has_qemu_nbd = command_exists("qemu-nbd").await;
    let has_tgtd = command_exists("tgtd").await;
    let has_tgtadm = command_exists("tgtadm").await;
    let nbd0_exists = Path::new("/dev/nbd0").exists();
    let shm_exists = Path::new("/dev/shm").exists();
    let status = state.service_status.read().await.clone();
    let tftp_dir = cfg.tftp_dir();

    let bios_ok = tftp_dir.join(&cfg.proxydhcp.bios_bootfile).exists();
    let uefi_x64_ok = tftp_dir.join(&cfg.proxydhcp.uefi_x64_bootfile).exists();
    let uefi_arm64_ok = tftp_dir.join(&cfg.proxydhcp.uefi_arm64_bootfile).exists();

    let checks = serde_json::json!([
        { "name": "qemu-img 工具", "ok": has_qemu_img, "detail": if has_qemu_img { "已安装，支持 VHDX/VMDK/QCOW2/VDI 解析与差分层创建" } else { "未安装，请执行: apk add qemu-img" } },
        { "name": "qemu-nbd 工具", "ok": has_qemu_nbd, "detail": if has_qemu_nbd { "已安装，可将虚拟磁盘差分层挂载为块设备" } else { "未安装，请执行: apk add qemu-tools" } },
        { "name": "nbd 内核模块 (/dev/nbd0)", "ok": nbd0_exists, "detail": if nbd0_exists { "/dev/nbd0 可用" } else { "未检测到 /dev/nbd0，请执行: modprobe nbd max_part=16" } },
        { "name": "tgtd / tgtadm (iSCSI)", "ok": has_tgtd && has_tgtadm, "detail": if has_tgtd && has_tgtadm { "已安装，支持真实 iSCSI 引导" } else { "未安装，请执行: apk add scsi-tgt scsi-tgt-openrc && rc-service tgtd start" } },
        { "name": "tmpfs (/dev/shm)", "ok": shm_exists, "detail": if shm_exists { "可用，支持纯内存差分层（重启即清空）" } else { "不可用，将回退到磁盘 overlays 目录" } },
        { "name": "ProxyDHCP (UDP 67)", "ok": status.proxydhcp_running, "detail": status.proxydhcp_error.unwrap_or_else(|| "运行中（不分配 IP）".to_string()) },
        { "name": "PXE Boot Server (UDP 4011)", "ok": status.pxe_boot_running, "detail": status.pxe_boot_error.unwrap_or_else(|| "运行中".to_string()) },
        { "name": "TFTP (UDP 69)", "ok": status.tftp_running, "detail": status.tftp_error.unwrap_or_else(|| "运行中".to_string()) },
        { "name": format!("BIOS 引导文件 ({})", cfg.proxydhcp.bios_bootfile), "ok": bios_ok, "detail": if bios_ok { "已就绪" } else { "缺失，请放入 tftp 目录或在“引导文件”页上传" } },
        { "name": format!("UEFI x64 引导文件 ({})", cfg.proxydhcp.uefi_x64_bootfile), "ok": uefi_x64_ok, "detail": if uefi_x64_ok { "已就绪" } else { "缺失，请放入 tftp 目录或在“引导文件”页上传" } },
        { "name": format!("UEFI ARM64 引导文件 ({})", cfg.proxydhcp.uefi_arm64_bootfile), "ok": uefi_arm64_ok, "detail": if uefi_arm64_ok { "已就绪" } else { "可选缺失（仅 ARM64 客户机需要）" } },
    ]);

    Json(serde_json::json!({ "checks": checks })).into_response()
}

/// iPXE 自动引导脚本（未指定 MAC）
async fn ipxe_auto_script(State(state): State<AppState>) -> Response {
    let cfg = state.config.read().await.clone();
    let adv_ip = resolve_advertise_ip(&cfg.server.advertise_ip);
    let script = format!(
        "#!ipxe\necho rust-diskless: 正在请求专属启动脚本...\nchain --replace --autofree http://{}:{}/boot/${{net0/mac}}.ipxe || echo 启动失败，3秒后返回 shell && sleep 3 && shell\n",
        adv_ip, cfg.server.web_port
    );
    (StatusCode::OK, [("content-type", "text/plain; charset=utf-8")], script).into_response()
}

/// iPXE 按 MAC 动态生成引导脚本，并在每次启动时自动重建干净差分层
async fn ipxe_mac_script(
    State(state): State<AppState>,
    AxumPath(mac_param): AxumPath<String>,
) -> Response {
    let raw = mac_param.trim_end_matches(".ipxe");
    let Some(mac) = normalize_mac(raw) else {
        let body = "#!ipxe\necho 无效的 MAC 地址参数\nsleep 5\n";
        return (StatusCode::BAD_REQUEST, [("content-type", "text/plain; charset=utf-8")], body).into_response();
    };

    let cfg = state.config.read().await.clone();
    let adv_ip = resolve_advertise_ip(&cfg.server.advertise_ip);

    let (client_opt, chosen_image_opt) = {
        let mut store = state.store.write().await;
        // 自动注册新客户机（若未超过 max_clients）
        let exists = store.clients.iter().any(|c| c.mac == mac);
        if !exists && store.clients.len() < cfg.server.max_clients {
            info!("检测到新客户机 {}，自动登记到客户机列表", mac);
            store.clients.push(ClientRecord {
                mac: mac.clone(),
                name: format!("客户机-{}", &mac[mac.len().saturating_sub(5)..]),
                firmware_mode: "auto".to_string(),
                image_id: None,
                overlay_storage: if cfg.iscsi.prefer_tmpfs { "tmpfs".to_string() } else { "disk".to_string() },
                auto_reset_on_boot: cfg.iscsi.auto_reset_on_boot,
                keep_san: false,
                notes: "iPXE 启动时自动发现".to_string(),
                last_seen: Some(Utc::now()),
                last_ip: None,
                last_arch: None,
                last_boot_at: Some(Utc::now()),
                boot_count: 1,
            });
        } else if let Some(c) = store.clients.iter_mut().find(|c| c.mac == mac) {
            c.last_seen = Some(Utc::now());
            c.last_boot_at = Some(Utc::now());
            c.boot_count += 1;
        } else {
            let msg = format!("客户机 {} 超出最大允许数量 ({} 台)，拒绝无盘引导", mac, cfg.server.max_clients);
            warn!("{}", msg);
            let script = format!("#!ipxe\necho {}\nsleep 5\nexit\n", msg);
            return (StatusCode::FORBIDDEN, [("content-type", "text/plain; charset=utf-8")], script).into_response();
        }

        let client = store.clients.iter().find(|c| c.mac == mac).cloned();
        let img = client
            .as_ref()
            .and_then(|c| c.image_id.as_ref())
            .and_then(|id| store.images.iter().find(|i| &i.id == id))
            .or_else(|| store.images.iter().find(|i| i.is_default))
            .or_else(|| store.images.first())
            .cloned();
        (client, img)
    };
    let _ = state.persist().await;

    let Some(image) = chosen_image_opt else {
        let script = "#!ipxe\necho [rust-diskless] 尚未导入任何虚拟磁盘镜像，请先打开 WebUI 导入 VHDX/VMDK/QCOW2。\nsleep 5\nshell\n";
        return (StatusCode::OK, [("content-type", "text/plain; charset=utf-8")], script).into_response();
    };

    let overlay_storage = client_opt
        .as_ref()
        .map(|c| c.overlay_storage.as_str())
        .unwrap_or("tmpfs");
    let keep_san = client_opt.as_ref().map(|c| c.keep_san).unwrap_or(false);
    let client_ip = client_opt.as_ref().and_then(|c| c.last_ip.clone());

    let session = match prepare_ephemeral_session(&state, &mac, &image, client_ip, overlay_storage).await {
        Ok(s) => s,
        Err(e) => {
            error!("为客户机 {} 准备临时差分层/iSCSI 失败: {}", mac, e);
            let script = format!(
                "#!ipxe\necho [rust-diskless] 准备无盘会话失败: {}\nsleep 6\nshell\n",
                e
            );
            return (StatusCode::INTERNAL_SERVER_ERROR, [("content-type", "text/plain; charset=utf-8")], script).into_response();
        }
    };

    state
        .record_event(
            &mac,
            "ipxe_boot",
            format!("下发干净还原点引导: 镜像={} IQN={}", image.name, session.iqn),
        )
        .await;

    let san_root = format!("iscsi:{}::{}:1:{}", adv_ip, cfg.iscsi.port, session.iqn);
    let keep_flag = if keep_san { "set keep-san 1\n" } else { "set keep-san 0\n" };
    let script = format!(
        "#!ipxe\n\
        echo ===============================================\n\
        echo   rust-diskless Ephemeral Diskless Boot\n\
        echo   Client MAC : {}\n\
        echo   Base Image : {} ({})\n\
        echo   Overlay    : {} (auto-reset on reboot)\n\
        echo   iSCSI Root : {}\n\
        echo ===============================================\n\
        {}sanboot --drive 0x80 {} || echo iSCSI boot failed, dropping to shell && sleep 5 && shell\n",
        mac, image.name, image.format, overlay_storage, san_root, keep_flag, san_root
    );

    (StatusCode::OK, [("content-type", "text/plain; charset=utf-8")], script).into_response()
}
