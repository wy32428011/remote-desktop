mod helper_worker;
mod updater;

use rd_core::{
    AppConfig, CapabilityManifest, DeviceIdentity, DisplayInfo, SessionPermissions, TrustStatus,
};
use rd_network::LanPeer;
use rd_platform_windows::system_service::{self, SystemServiceStatus};
use rd_security::{ConnectionInvite, InviteSummary};
use rd_session::{
    ConnectOptions, DiagnosticsSummary, RemoteDesktopNode, SessionEvent, SessionSnapshot,
    TransferUiItem,
};
use rd_storage::{
    FileTransferRecord, QualityProfileRow, RelayConfigRow, SecurityAuditRow, SessionHistoryRow,
    TrustedDeviceRow,
};
use rd_telemetry::{init_logging, TelemetrySnapshot};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, State};
use tracing::{info, warn};
use updater::{
    parse_release_version, validate_release_page_url, UpdateManager, UpdateStateSnapshot,
    DEFAULT_RELEASES_PAGE_URL,
};

struct AppState {
    node: Arc<RemoteDesktopNode>,
    updater: Arc<UpdateManager>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InviteIssueResponse {
    pub invite: ConnectionInvite,
    pub compact_link: String,
    pub json_pretty: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct BootstrapState {
    pub identity: Option<DeviceIdentity>,
    pub displays: Vec<DisplayInfo>,
    pub capabilities: CapabilityManifest,
    pub session: SessionSnapshot,
    pub telemetry: TelemetrySnapshot,
    pub config: AppConfig,
    pub has_host_password: bool,
    pub is_elevated: bool,
    pub system_service: SystemServiceStatus,
    pub quality_profiles: Vec<QualityProfileRow>,
    pub relay_configs: Vec<RelayConfigRow>,
}

/// Handles headless Windows Service / SYSTEM Session Helper / SCM management CLI flags
/// BEFORE initializing Tauri or WebView2. Returns `Some(exit_code)` if a service mode ran.
pub fn try_run_service_cli_mode() -> Option<i32> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let first = args.first()?.as_str();
    match first {
        "--service" => match system_service::run_windows_service_main() {
            Ok(()) => Some(0),
            Err(_) => Some(1),
        },
        "--session-helper" => {
            let mut parent_pid: Option<u32> = None;
            let mut session_id: u32 = 0;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--parent-pid" if i + 1 < args.len() => {
                        parent_pid = args[i + 1].parse().ok();
                        i += 2;
                    }
                    "--session-id" if i + 1 < args.len() => {
                        session_id = args[i + 1].parse().unwrap_or(0);
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            match helper_worker::run_session_helper_main(parent_pid, session_id) {
                Ok(()) => Some(0),
                Err(_) => Some(1),
            }
        }
        "--install-service" => match system_service::install_and_start_system_service_elevated() {
            Ok(()) => Some(0),
            Err(_) => Some(1),
        },
        "--install-service-if-elevated" => {
            if rd_platform_windows::sysinfo::is_process_elevated() {
                let _ = system_service::install_and_start_system_service_elevated();
            }
            Some(0)
        }
        "--uninstall-service" => {
            match system_service::stop_and_uninstall_system_service_elevated() {
                Ok(()) => Some(0),
                Err(_) => Some(1),
            }
        }
        "--uninstall-service-if-elevated" => {
            if rd_platform_windows::sysinfo::is_process_elevated() {
                let _ = system_service::stop_and_uninstall_system_service_elevated();
            }
            Some(0)
        }
        "--stop-service" => {
            let _ = system_service::stop_system_service_if_running();
            Some(0)
        }
        _ => None,
    }
}

fn map_err(e: impl std::fmt::Display) -> String {
    e.to_string()
}

#[tauri::command]
fn get_bootstrap_state(state: State<'_, AppState>) -> Result<BootstrapState, String> {
    let node = &state.node;
    Ok(BootstrapState {
        identity: node.identity(),
        displays: node.displays(),
        capabilities: node.capabilities(),
        session: node.session_snapshot(),
        telemetry: node.telemetry_snapshot(),
        config: node.get_config(),
        has_host_password: node.has_host_password(),
        is_elevated: rd_platform_windows::sysinfo::is_process_elevated(),
        system_service: system_service::query_system_service_status(),
        quality_profiles: node.quality_profiles().unwrap_or_default(),
        relay_configs: node.relay_configs().unwrap_or_default(),
    })
}

#[tauri::command]
fn relaunch_as_admin(app: AppHandle) -> Result<(), String> {
    rd_platform_windows::sysinfo::relaunch_elevated().map_err(map_err)?;
    app.exit(0);
    Ok(())
}

#[tauri::command]
async fn get_system_service_status() -> SystemServiceStatus {
    tokio::task::spawn_blocking(system_service::query_system_service_status)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn install_system_service() -> Result<SystemServiceStatus, String> {
    tokio::task::spawn_blocking(system_service::install_and_start_system_service)
        .await
        .map_err(map_err)?
        .map_err(map_err)
}

#[tauri::command]
async fn uninstall_system_service() -> Result<SystemServiceStatus, String> {
    tokio::task::spawn_blocking(system_service::stop_and_uninstall_system_service)
        .await
        .map_err(map_err)?
        .map_err(map_err)
}

#[tauri::command]
fn send_system_shortcut(state: State<'_, AppState>, shortcut: u32) -> Result<(), String> {
    state.node.send_system_shortcut(shortcut).map_err(map_err)
}

#[tauri::command]
fn get_local_address(state: State<'_, AppState>) -> Result<String, String> {
    state.node.local_address().map_err(map_err)
}

#[tauri::command]
fn list_lan_peers(state: State<'_, AppState>) -> Vec<LanPeer> {
    state.node.lan_peers()
}

#[tauri::command]
fn create_invite(
    state: State<'_, AppState>,
    ttl_seconds: Option<u64>,
) -> Result<InviteIssueResponse, String> {
    let inv = state.node.create_invite(ttl_seconds).map_err(map_err)?;
    let compact_link = inv.to_compact_link().map_err(map_err)?;
    let json_pretty = inv.to_json_pretty().map_err(map_err)?;
    Ok(InviteIssueResponse {
        invite: inv,
        compact_link,
        json_pretty,
    })
}

#[tauri::command]
fn parse_invite_input(
    state: State<'_, AppState>,
    raw: String,
) -> Result<ConnectionInvite, String> {
    let cfg = state.node.get_config();
    ConnectionInvite::parse_and_filter(&raw, cfg.network.mode, &cfg.network.relay.custom_urls)
        .map_err(map_err)
}

#[tauri::command]
fn revoke_all_invites(state: State<'_, AppState>) {
    state.node.revoke_all_invites();
}

#[tauri::command]
fn list_active_invites(state: State<'_, AppState>) -> Vec<InviteSummary> {
    state.node.list_active_invites()
}

#[tauri::command]
fn set_host_password(state: State<'_, AppState>, password: String) -> Result<(), String> {
    state.node.set_host_password(&password).map_err(map_err)
}

#[tauri::command]
fn clear_host_password(state: State<'_, AppState>) -> Result<(), String> {
    state.node.clear_host_password().map_err(map_err)
}

#[tauri::command]
fn list_trusted_devices(state: State<'_, AppState>) -> Result<Vec<TrustedDeviceRow>, String> {
    state.node.trusted_devices().map_err(map_err)
}

#[tauri::command]
fn upsert_trusted_device(
    state: State<'_, AppState>,
    endpoint_id: String,
    alias: String,
    trust_level: TrustStatus,
    favorite: bool,
    platform: String,
    permissions: SessionPermissions,
) -> Result<(), String> {
    state
        .node
        .upsert_trusted_device(&endpoint_id, &alias, trust_level, favorite, &platform, permissions)
        .map_err(map_err)
}

#[tauri::command]
fn remove_trusted_device(state: State<'_, AppState>, endpoint_id: String) -> Result<(), String> {
    state.node.remove_trusted_device(&endpoint_id).map_err(map_err)
}

#[tauri::command]
async fn connect_peer(state: State<'_, AppState>, options: ConnectOptions) -> Result<(), String> {
    state.node.connect(options).await.map_err(map_err)
}

#[tauri::command]
fn disconnect_session(state: State<'_, AppState>) {
    state.node.disconnect();
}

#[tauri::command]
fn approve_auth_prompt(
    state: State<'_, AppState>,
    request_id: String,
    permissions: SessionPermissions,
) -> Result<(), String> {
    state
        .node
        .approve_auth_prompt(&request_id, permissions)
        .map_err(map_err)
}

#[tauri::command]
fn reject_auth_prompt(
    state: State<'_, AppState>,
    request_id: String,
    reason: String,
) -> Result<(), String> {
    state
        .node
        .reject_auth_prompt(&request_id, &reason)
        .map_err(map_err)
}

#[tauri::command]
fn update_active_permissions(
    state: State<'_, AppState>,
    permissions: SessionPermissions,
) -> Result<(), String> {
    state
        .node
        .update_active_permissions(permissions)
        .map_err(map_err)
}

#[tauri::command]
fn emergency_stop(state: State<'_, AppState>, reason: Option<String>) {
    state
        .node
        .emergency_stop(reason.as_deref().unwrap_or("用户在控制台触发紧急停止"));
}

#[tauri::command]
async fn switch_display(
    state: State<'_, AppState>,
    display_id: String,
    numeric_id: u32,
) -> Result<(), String> {
    state
        .node
        .switch_display(&display_id, numeric_id)
        .await
        .map_err(map_err)
}

#[tauri::command]
fn set_quality_preset(
    state: State<'_, AppState>,
    preset_id: Option<String>,
    preset: Option<String>,
    adaptive: Option<bool>,
    session_id: Option<String>,
) -> Result<(), String> {
    let _ = session_id;
    let resolved = preset_id
        .or(preset)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "缺少画质预设标识 (preset_id / preset)".to_string())?;
    state
        .node
        .set_quality_preset(&resolved, adaptive.unwrap_or(true))
        .map_err(map_err)
}

#[tauri::command]
fn set_session_audio_enabled(
    state: State<'_, AppState>,
    enabled: bool,
    session_id: Option<String>,
) -> Result<(), String> {
    let _ = session_id;
    state
        .node
        .set_session_audio_enabled(enabled)
        .map_err(map_err)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn set_video_params(
    state: State<'_, AppState>,
    max_width: u32,
    max_height: u32,
    target_fps: u32,
    max_bitrate_kbps: u32,
    adaptive: bool,
    resolution_mode: Option<String>,
    quality_level: Option<String>,
    degradation_policy: Option<String>,
) -> Result<(), String> {
    state
        .node
        .set_video_params_with_policy(
            max_width,
            max_height,
            target_fps,
            max_bitrate_kbps,
            adaptive,
            resolution_mode.as_deref(),
            quality_level.as_deref(),
            None,
            degradation_policy.as_deref(),
        )
        .map_err(map_err)
}

#[tauri::command]
fn set_viewport_options(
    state: State<'_, AppState>,
    fit_mode: String,
    cas_sharpening: f32,
    view_only: bool,
) -> Result<(), String> {
    state
        .node
        .set_viewport_options(&fit_mode, cas_sharpening, view_only)
        .map_err(map_err)
}

#[tauri::command]
fn focus_native_viewport(state: State<'_, AppState>) -> Result<(), String> {
    state.node.focus_native_viewport().map_err(map_err)
}

#[tauri::command]
fn toggle_native_fullscreen(state: State<'_, AppState>) -> Result<(), String> {
    state.node.toggle_native_fullscreen().map_err(map_err)
}

#[tauri::command]
async fn pick_local_file() -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "windows")]
        {
            use windows::core::{PCWSTR, PWSTR};
            use windows::Win32::UI::Controls::Dialogs::{
                GetOpenFileNameW, OPENFILENAMEW, OFN_FILEMUSTEXIST, OFN_NOCHANGEDIR,
                OFN_PATHMUSTEXIST,
            };

            let mut file_buf = vec![0u16; 1024];
            let title: Vec<u16> = "选择要传输的本地文件"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let filter: Vec<u16> = "所有文件 (*.*)\0*.*\0\0".encode_utf16().collect();
            let mut ofn = OPENFILENAMEW {
                lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
                lpstrFilter: PCWSTR(filter.as_ptr()),
                lpstrFile: PWSTR(file_buf.as_mut_ptr()),
                nMaxFile: file_buf.len() as u32,
                lpstrTitle: PCWSTR(title.as_ptr()),
                Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR,
                ..Default::default()
            };
            let ok = unsafe { GetOpenFileNameW(&mut ofn).as_bool() };
            if ok {
                let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
                let path = String::from_utf16_lossy(&file_buf[..end]);
                if path.trim().is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(path))
                }
            } else {
                Ok(None)
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(None)
        }
    })
    .await
    .map_err(map_err)?
}

#[tauri::command]
async fn save_sanitized_diagnostics_file(
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let json = state
        .node
        .export_sanitized_diagnostics()
        .map_err(map_err)?;
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "windows")]
        {
            use windows::core::{PCWSTR, PWSTR};
            use windows::Win32::UI::Controls::Dialogs::{
                GetSaveFileNameW, OPENFILENAMEW, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
            };

            let default_name = "remote-desktop-diagnostics.json";
            let mut file_buf = vec![0u16; 1024];
            for (i, ch) in default_name.encode_utf16().enumerate() {
                if i + 1 < file_buf.len() {
                    file_buf[i] = ch;
                }
            }
            let title: Vec<u16> = "保存脱敏诊断报告"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let filter: Vec<u16> = "JSON 报告 (*.json)\0*.json\0\0".encode_utf16().collect();
            let def_ext: Vec<u16> = "json\0".encode_utf16().collect();
            let mut ofn = OPENFILENAMEW {
                lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
                lpstrFilter: PCWSTR(filter.as_ptr()),
                lpstrFile: PWSTR(file_buf.as_mut_ptr()),
                nMaxFile: file_buf.len() as u32,
                lpstrTitle: PCWSTR(title.as_ptr()),
                lpstrDefExt: PCWSTR(def_ext.as_ptr()),
                Flags: OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR,
                ..Default::default()
            };
            let ok = unsafe { GetSaveFileNameW(&mut ofn).as_bool() };
            if ok {
                let end = file_buf.iter().position(|&c| c == 0).unwrap_or(file_buf.len());
                let path = String::from_utf16_lossy(&file_buf[..end]);
                std::fs::write(&path, json).map_err(map_err)?;
                Ok(Some(path))
            } else {
                Ok(None)
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = json;
            Ok(None)
        }
    })
    .await
    .map_err(map_err)?
}

#[tauri::command]
async fn send_file(state: State<'_, AppState>, file_path: String) -> Result<u64, String> {
    state
        .node
        .send_file(std::path::Path::new(&file_path))
        .await
        .map_err(map_err)
}

#[tauri::command]
async fn respond_incoming_file_offer(
    state: State<'_, AppState>,
    transfer_id: u64,
    accept: bool,
) -> Result<(), String> {
    state
        .node
        .respond_incoming_file_offer(transfer_id, accept)
        .await
        .map_err(map_err)
}

#[tauri::command]
fn list_transfers(state: State<'_, AppState>) -> Vec<TransferUiItem> {
    state.node.list_transfers()
}

#[tauri::command]
fn list_file_transfer_history(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<FileTransferRecord>, String> {
    state
        .node
        .file_transfer_history(limit.unwrap_or(100))
        .map_err(map_err)
}

#[tauri::command]
fn list_session_history(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<SessionHistoryRow>, String> {
    state
        .node
        .session_history(limit.unwrap_or(100))
        .map_err(map_err)
}

#[tauri::command]
fn list_security_audit(
    state: State<'_, AppState>,
    limit: Option<usize>,
) -> Result<Vec<SecurityAuditRow>, String> {
    state
        .node
        .security_audit(limit.unwrap_or(100))
        .map_err(map_err)
}

#[tauri::command]
fn get_diagnostics_summary(state: State<'_, AppState>) -> DiagnosticsSummary {
    state.node.diagnostics_summary()
}

#[tauri::command]
fn export_sanitized_diagnostics(state: State<'_, AppState>) -> Result<String, String> {
    state.node.export_sanitized_diagnostics().map_err(map_err)
}

#[tauri::command]
fn get_config(state: State<'_, AppState>) -> AppConfig {
    state.node.get_config()
}

#[tauri::command]
async fn update_config(state: State<'_, AppState>, config: AppConfig) -> Result<AppConfig, String> {
    state.node.update_config(config).await.map_err(map_err)
}

#[tauri::command]
async fn reset_device_identity(state: State<'_, AppState>) -> Result<DeviceIdentity, String> {
    state.node.reset_device_identity().await.map_err(map_err)
}

#[tauri::command]
fn get_update_state(state: State<'_, AppState>) -> UpdateStateSnapshot {
    state.updater.snapshot()
}

#[tauri::command]
async fn check_for_updates(
    app: AppHandle,
    state: State<'_, AppState>,
    manual: Option<bool>,
) -> Result<UpdateStateSnapshot, String> {
    let cfg = state.node.get_config();
    state
        .updater
        .check_for_updates(&app, &cfg, manual.unwrap_or(true))
        .await
}

#[tauri::command]
async fn download_and_install_update(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    state
        .updater
        .download_and_install(&app, &state.node)
        .await
}

#[tauri::command]
async fn skip_update_version(
    app: AppHandle,
    state: State<'_, AppState>,
    version: String,
) -> Result<UpdateStateSnapshot, String> {
    let normalized = if version.trim().is_empty() {
        String::new()
    } else {
        parse_release_version(&version)
            .map_err(map_err)?
            .to_string()
    };
    let mut cfg = state.node.get_config();
    cfg.application.skipped_update_version = normalized;
    let saved = state.node.update_config(cfg).await.map_err(map_err)?;
    Ok(state
        .updater
        .sync_skipped_version(Some(&app), &saved.application.skipped_update_version))
}

#[tauri::command]
fn open_release_page(url: Option<String>) -> Result<(), String> {
    let target = url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_RELEASES_PAGE_URL);
    let validated = validate_release_page_url(target).map_err(map_err)?;
    rd_platform_windows::sysinfo::open_https_url(validated.as_str()).map_err(map_err)
}

fn emit_session_snapshot(app: &AppHandle, snap: SessionSnapshot) {
    let _ = app.emit("session:snapshot", snap);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .setup(|app| {
            let data_dir = app
                .path()
                .app_local_data_dir()
                .unwrap_or_else(|_| PathBuf::from("./data"));
            let _ = std::fs::create_dir_all(&data_dir);

            let node = Arc::new(RemoteDesktopNode::open(&data_dir, None)?);
            let updater = Arc::new(UpdateManager::new(data_dir.clone()));
            let cfg = node.get_config();
            init_logging(
                &data_dir.join("logs"),
                &cfg.logging.level,
                cfg.logging.max_file_size_mb,
                cfg.logging.max_files,
            );
            let proxy_report = rd_network::apply_process_proxy_policy(cfg.network.proxy_mode);
            info!(
                data_dir = %data_dir.display(),
                proxy_mode = ?proxy_report.mode,
                env_proxy_detected = proxy_report.env_proxy_detected_originally,
                cleared_proxy_vars = ?proxy_report.env_vars_cleared,
                "RemoteDesktop desktop console starting"
            );

            // If already running elevated and the user previously installed the SYSTEM helper service,
            // quietly ensure it is running and aligned with the current executable path.
            tauri::async_runtime::spawn_blocking(|| {
                system_service::sync_existing_service_if_elevated();
            });

            let app_handle = app.handle().clone();
            let node_start = Arc::clone(&node);
            tauri::async_runtime::spawn(async move {
                match node_start.start().await {
                    Ok(id) => {
                        info!(endpoint_id = %id.endpoint_id, "Iroh node started");
                        let _ = app_handle.emit(
                            "session:event",
                            SessionEvent::NodeStarted {
                                endpoint_id: id.endpoint_id,
                                device_name: id.device_name,
                            },
                        );
                    }
                    Err(e) => {
                        warn!(error = %e, "failed to start Iroh node");
                        let _ = app_handle.emit(
                            "session:event",
                            SessionEvent::Notice {
                                level: "error".into(),
                                message: format!("本地 Iroh 节点启动失败: {e}"),
                            },
                        );
                    }
                }
            });

            // 500ms Telemetry & Session snapshot pump (never emits video frames or keys)
            let app_tele = app.handle().clone();
            let node_tele = Arc::clone(&node);
            tauri::async_runtime::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
                loop {
                    interval.tick().await;
                    let tsnap = node_tele.telemetry_snapshot();
                    let _ = app_tele.emit("telemetry:snapshot", tsnap);
                    emit_session_snapshot(&app_tele, node_tele.session_snapshot());
                }
            });

            // Event forwarder (recovers cleanly from broadcast::RecvError::Lagged instead of terminating)
            let app_ev = app.handle().clone();
            let mut rx = node.subscribe_events();
            tauri::async_runtime::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let _ = app_ev.emit("session:event", ev);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            warn!(skipped, "session:event broadcast receiver lagged; continuing");
                            continue;
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            // Background startup update check (silent, honors lan_only and auto_check_updates)
            if cfg.application.auto_check_updates && cfg.network.mode != rd_core::NetworkMode::LanOnly
            {
                let app_upd = app.handle().clone();
                let node_upd = Arc::clone(&node);
                let updater_bg = Arc::clone(&updater);
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(4)).await;
                    let current_cfg = node_upd.get_config();
                    if current_cfg.application.auto_check_updates
                        && current_cfg.network.mode != rd_core::NetworkMode::LanOnly
                    {
                        let _ = updater_bg
                            .check_for_updates(&app_upd, &current_cfg, false)
                            .await;
                    }
                });
            }

            app.manage(AppState { node, updater });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_bootstrap_state,
            relaunch_as_admin,
            get_system_service_status,
            install_system_service,
            uninstall_system_service,
            send_system_shortcut,
            get_local_address,
            list_lan_peers,
            create_invite,
            parse_invite_input,
            revoke_all_invites,
            list_active_invites,
            set_host_password,
            clear_host_password,
            list_trusted_devices,
            upsert_trusted_device,
            remove_trusted_device,
            connect_peer,
            disconnect_session,
            approve_auth_prompt,
            reject_auth_prompt,
            update_active_permissions,
            emergency_stop,
            switch_display,
            set_quality_preset,
            set_session_audio_enabled,
            set_video_params,
            set_viewport_options,
            focus_native_viewport,
            toggle_native_fullscreen,
            pick_local_file,
            save_sanitized_diagnostics_file,
            send_file,
            respond_incoming_file_offer,
            list_transfers,
            list_file_transfer_history,
            list_session_history,
            list_security_audit,
            get_diagnostics_summary,
            export_sanitized_diagnostics,
            get_config,
            update_config,
            reset_device_identity,
            get_update_state,
            check_for_updates,
            download_and_install_update,
            skip_update_version,
            open_release_page,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RemoteDesktop Tauri application");
}
