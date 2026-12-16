//! Pure-Rust headless unattended host daemon (`rd-desktop --headless-host`),
//! CLI flag dispatcher, and shared runtime policies for Windows anti-sleep (`PowerAwakeGuard`)
//! and close-to-background residency protection.

use anyhow::{Context, Result};
use rd_core::AppConfig;
use rd_platform_windows::power::{PowerAwakeGuard, PowerAwakeStatus};
use rd_platform_windows::system_service;
use rd_session::{RemoteDesktopNode, SessionEvent, SessionFsmState, SessionRole, SessionSnapshot};
use rd_telemetry::init_logging;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tracing::{info, warn};

pub const APP_IDENTIFIER: &str = "com.remotedesktop.iroh";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliLaunchAction {
    WindowsService,
    SessionHelper {
        parent_pid: Option<u32>,
        session_id: u32,
    },
    InstallService,
    InstallServiceIfElevated,
    UninstallService,
    UninstallServiceIfElevated,
    StopService,
    HeadlessHost {
        data_dir: Option<PathBuf>,
    },
    Help,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuiLaunchOptions {
    pub minimized: bool,
    pub data_dir: Option<PathBuf>,
}

fn extract_data_dir_arg(args: &[String]) -> Option<PathBuf> {
    let mut i = 0usize;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--data-dir" {
            if let Some(val) = args.get(i + 1) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return Some(PathBuf::from(trimmed));
                }
            }
            i += 2;
            continue;
        }
        if let Some(rest) = a.strip_prefix("--data-dir=") {
            let trimmed = rest.trim().trim_matches('"');
            if !trimmed.is_empty() {
                return Some(PathBuf::from(trimmed));
            }
        }
        i += 1;
    }
    None
}

/// Parses CLI arguments before Tauri/WebView2 initialization.
/// Returns `Some(CliLaunchAction)` when the process was invoked in a non-GUI service/headless/help mode.
pub fn parse_cli_launch_action(args: &[String]) -> Option<CliLaunchAction> {
    if args.is_empty() {
        return None;
    }

    if args.iter().any(|a| a == "--help" || a == "-h") {
        return Some(CliLaunchAction::Help);
    }

    if args.iter().any(|a| a == "--headless-host") {
        return Some(CliLaunchAction::HeadlessHost {
            data_dir: extract_data_dir_arg(args),
        });
    }

    let first = args.first()?.as_str();
    match first {
        "--service" => Some(CliLaunchAction::WindowsService),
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
            Some(CliLaunchAction::SessionHelper {
                parent_pid,
                session_id,
            })
        }
        "--install-service" => Some(CliLaunchAction::InstallService),
        "--install-service-if-elevated" => Some(CliLaunchAction::InstallServiceIfElevated),
        "--uninstall-service" => Some(CliLaunchAction::UninstallService),
        "--uninstall-service-if-elevated" => Some(CliLaunchAction::UninstallServiceIfElevated),
        "--stop-service" => Some(CliLaunchAction::StopService),
        _ => None,
    }
}

/// Parses desktop GUI launch flags (such as `--minimized` from Windows `Run` autostart).
pub fn parse_gui_launch_options(args: &[String]) -> GuiLaunchOptions {
    let minimized = args
        .iter()
        .any(|a| a == "--minimized" || a == "--silent" || a == "--background");
    let data_dir = extract_data_dir_arg(args);
    GuiLaunchOptions {
        minimized,
        data_dir,
    }
}

/// Resolves the default user-local data directory matching Tauri's `app_local_data_dir()`
/// (`%LOCALAPPDATA%\com.remotedesktop.iroh` on Windows) so `--headless-host` and the desktop GUI
/// seamlessly share the same device identity, DPAPI key, Argon2id host password, and `config.toml`.
pub fn resolve_default_desktop_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local_appdata) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local_appdata).join(APP_IDENTIFIER);
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join(APP_IDENTIFIER);
        }
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join(APP_IDENTIFIER);
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".local")
                .join("share")
                .join(APP_IDENTIFIER);
        }
    }
    rd_platform_windows::sysinfo::default_data_dir()
}

/// Computes `(unattended_prevent_sleep, has_active_session, keep_display_for_session)`
/// from authoritative node config, host-password presence, and live session FSM state.
pub fn compute_runtime_power_policy(
    cfg: &AppConfig,
    has_host_password: bool,
    snap: &SessionSnapshot,
) -> (bool, bool, bool) {
    let unattended_prevent_sleep = cfg.security.unattended_access
        && has_host_password
        && cfg.application.prevent_sleep_when_unattended;
    let has_active_session = snap.state.is_connected_or_active();
    let keep_display_for_session = match snap.role {
        SessionRole::Host => cfg.application.wake_display_on_connect,
        SessionRole::Controller => true,
        SessionRole::None => false,
    };
    (
        unattended_prevent_sleep,
        has_active_session,
        keep_display_for_session,
    )
}

/// Applies the authoritative power-awake policy to `PowerAwakeGuard`.
pub fn sync_runtime_power_guard(
    node: &RemoteDesktopNode,
    power_guard: &PowerAwakeGuard,
) -> PowerAwakeStatus {
    let cfg = node.get_config();
    let has_pwd = node.has_host_password();
    let snap = node.session_snapshot();
    let (unattended_prevent, active_session, keep_display) =
        compute_runtime_power_policy(&cfg, has_pwd, &snap);
    power_guard.sync_for_runtime(unattended_prevent, active_session, keep_display)
}

/// Determines whether closing the main GUI window (`CloseRequested`) must hide the window
/// into background residency rather than terminating the process.
///
/// Intercepts close when:
/// 1. `explicit_quit` is `false`, AND
/// 2. Either a remote session is currently active/connecting/reconnecting (prevents accidental mid-session kill),
///    OR unattended access is active (`unattended_access && has_host_password`) with `close_to_background` enabled.
pub fn should_intercept_close_to_background(
    explicit_quit: bool,
    cfg: &AppConfig,
    has_host_password: bool,
    snap: &SessionSnapshot,
) -> bool {
    if explicit_quit {
        return false;
    }
    let session_in_progress = matches!(
        snap.state,
        SessionFsmState::Connecting
            | SessionFsmState::Authenticating
            | SessionFsmState::Active
            | SessionFsmState::Degraded
            | SessionFsmState::Reconnecting
    );
    if session_in_progress {
        return true;
    }
    let unattended_ready = cfg.security.unattended_access && has_host_password;
    unattended_ready && cfg.application.close_to_background
}

pub fn print_cli_help() {
    rd_platform_windows::sysinfo::attach_parent_console_if_available();
    println!(
        "\
RemoteDesktop v{ver} — Iroh + QUIC 高性能原生远程桌面

用法:
  rd-desktop.exe [选项]

桌面与守护运行选项:
  --minimized              静默后台启动（隐藏主窗口，适用于开机自启与无人值守待命）
  --headless-host          纯 Rust 无头被控端守护模式（不初始化 WebView2/GUI，低内存常驻监听）
  --data-dir <PATH>        指定自定义配置与身份密钥数据目录（默认使用当前用户本地应用数据目录）
  -h, --help               显示本帮助说明并退出

Windows 系统安全桌面服务管理选项（需管理员权限）:
  --install-service        安装并启动 RemoteDesktopSystemHelper (LocalSystem) 锁屏/UAC 权限服务
  --uninstall-service      停止并卸载 RemoteDesktopSystemHelper 系统服务
  --stop-service           停止正在运行的系统服务",
        ver = env!("CARGO_PKG_VERSION")
    );
}

/// Runs the pure-Rust headless unattended host daemon without starting Tauri or WebView2.
pub fn run_headless_host(custom_data_dir: Option<PathBuf>) -> Result<()> {
    rd_platform_windows::sysinfo::attach_parent_console_if_available();

    let data_dir = custom_data_dir.unwrap_or_else(resolve_default_desktop_data_dir);
    std::fs::create_dir_all(&data_dir)
        .with_context(|| format!("创建数据目录失败: {}", data_dir.display()))?;

    let node = Arc::new(
        RemoteDesktopNode::open(&data_dir, None)
            .map_err(|e| anyhow::anyhow!("初始化被控端节点失败: {e}"))?,
    );
    let cfg = node.get_config();
    init_logging(
        &data_dir.join("logs"),
        &cfg.logging.level,
        cfg.logging.max_file_size_mb,
        cfg.logging.max_files,
    );
    let proxy_report = rd_network::apply_process_proxy_policy(cfg.network.proxy_mode);
    system_service::sync_existing_service_if_elevated();

    let power_guard = Arc::new(PowerAwakeGuard::new());
    let initial_power = sync_runtime_power_guard(&node, &power_guard);

    info!(
        data_dir = %data_dir.display(),
        proxy_mode = ?proxy_report.mode,
        power_awake = initial_power.active,
        power_reason = %initial_power.reason,
        "starting pure-Rust headless RemoteDesktop host (--headless-host)"
    );

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("rd-headless-rt")
        .build()
        .context("创建 Tokio 异步运行时失败")?;

    rt.block_on(async move {
        let identity = match node.start().await {
            Ok(id) => id,
            Err(e) => {
                power_guard.release();
                return Err(anyhow::anyhow!("启动本地 Iroh QUIC 节点失败: {e}"));
            }
        };

        let has_pwd = node.has_host_password();
        let cur_cfg = node.get_config();
        let unattended_ready = cur_cfg.security.unattended_access && has_pwd;
        let svc_status = system_service::query_system_service_status();
        let power_now = sync_runtime_power_guard(&node, &power_guard);
        let dc_status = node.dedicated_channel_status();

        info!(
            endpoint_id = %identity.endpoint_id,
            device_name = %identity.device_name,
            network_mode = ?cur_cfg.network.mode,
            unattended_ready,
            has_host_password = has_pwd,
            power_awake = power_now.active,
            system_service_helper = svc_status.helper_connected,
            embedded_relay_enabled = dc_status.enabled,
            embedded_relay_running = dc_status.embedded_relay.running,
            "headless host online and listening for incoming QUIC sessions (press Ctrl+C to stop)"
        );

        println!("============================================================");
        println!("RemoteDesktop 纯 Rust 无头被控端守护模式已启动");
        println!("设备名称      : {}", identity.device_name);
        println!("固定节点 ID   : {}", identity.endpoint_id);
        println!("网络隔离模式  : {:?}", cur_cfg.network.mode);
        if dc_status.enabled {
            println!(
                "内置专用通道  : 内嵌 Relay={} | 隧道={:?} | 公网域名={}",
                dc_status
                    .embedded_relay
                    .listen_addr
                    .as_deref()
                    .unwrap_or("未监听"),
                dc_status.tunnel.phase,
                if dc_status.public_url.is_empty() {
                    "未配置"
                } else {
                    dc_status.public_url.as_str()
                }
            );
        }
        println!(
            "无人值守状态  : {}",
            if unattended_ready {
                "已就绪（Argon2id 口令保护）"
            } else if !has_pwd {
                "未就绪（尚未设置本机连接密码，请先在桌面端设置密码）"
            } else {
                "未开启（当前配置 unattended_access = false）"
            }
        );
        println!("防休眠守卫    : {}", power_now.reason);
        println!("锁屏系统服务  : {}", svc_status.message);
        println!("按 Ctrl+C 可优雅释放所有输入与网络资源并退出。");
        println!("============================================================");

        if !unattended_ready {
            warn!(
                has_host_password = has_pwd,
                unattended_access = cur_cfg.security.unattended_access,
                "headless host is running with unattended access disabled; interactive popup prompts will be auto-rejected"
            );
        }

        let node_ev = Arc::clone(&node);
        let power_ev = Arc::clone(&power_guard);
        let mut rx = node.subscribe_events();
        let ev_task = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => match ev {
                        SessionEvent::SessionStateChanged {
                            state,
                            role,
                            ref session_id,
                            session_epoch,
                            ..
                        } => {
                            let p = sync_runtime_power_guard(&node_ev, &power_ev);
                            info!(
                                ?state,
                                ?role,
                                session_id = %session_id,
                                session_epoch,
                                power_awake = p.active,
                                keep_display = p.keep_display_awake,
                                "headless host session state updated"
                            );
                        }
                        SessionEvent::EmergencyStopped { ref reason } => {
                            let _ = sync_runtime_power_guard(&node_ev, &power_ev);
                            warn!(reason = %reason, "headless host emergency stop executed");
                        }
                        SessionEvent::AuthPromptRequested(prompt) => {
                            warn!(
                                request_id = %prompt.request_id,
                                peer = %prompt.peer_endpoint_id,
                                "auto-rejecting interactive popup auth request in --headless-host mode"
                            );
                            let _ = node_ev.reject_auth_prompt(
                                &prompt.request_id,
                                "被控端当前运行于纯无头守护模式 (--headless-host)，不支持人工点击确认弹窗，请通过无人值守密码或有效邀请连接",
                            );
                        }
                        SessionEvent::FileOfferReceived(offer)
                            if node_ev.get_config().file_transfer.require_confirmation =>
                        {
                            warn!(
                                transfer_id = offer.transfer_id,
                                "auto-declining manual-confirmation file offer in --headless-host mode"
                            );
                            let n = Arc::clone(&node_ev);
                            tokio::spawn(async move {
                                let _ = n
                                    .respond_incoming_file_offer(offer.transfer_id, false)
                                    .await;
                            });
                        }
                        _ => {}
                    },
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        warn!(skipped, "headless event listener lagged; resyncing power guard");
                        let _ = sync_runtime_power_guard(&node_ev, &power_ev);
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        let node_periodic = Arc::clone(&node);
        let power_periodic = Arc::clone(&power_guard);
        let periodic_task = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_secs(5));
            loop {
                ticker.tick().await;
                let _ = sync_runtime_power_guard(&node_periodic, &power_periodic);
            }
        });

        match tokio::signal::ctrl_c().await {
            Ok(()) => {
                info!("received Ctrl+C termination signal; shutting down headless host cleanly");
            }
            Err(e) => {
                warn!(error = %e, "ctrl_c signal wait failed; shutting down headless host");
            }
        }

        periodic_task.abort();
        ev_task.abort();
        power_guard.release();
        node.emergency_stop("无头被控端收到终止信号安全退出");
        node.shutdown().await;
        info!("headless host shutdown complete; all remote inputs, power requests and QUIC sockets released");
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_args(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_cli_service_headless_and_help_flags() {
        assert_eq!(parse_cli_launch_action(&[]), None);
        assert_eq!(parse_cli_launch_action(&vec_args(&["--minimized"])), None);
        assert_eq!(
            parse_cli_launch_action(&vec_args(&["--help"])),
            Some(CliLaunchAction::Help)
        );
        assert_eq!(
            parse_cli_launch_action(&vec_args(&["--headless-host", "--help"])),
            Some(CliLaunchAction::Help)
        );
        assert_eq!(
            parse_cli_launch_action(&vec_args(&["--headless-host"])),
            Some(CliLaunchAction::HeadlessHost { data_dir: None })
        );
        assert_eq!(
            parse_cli_launch_action(&vec_args(&[
                "--headless-host",
                "--data-dir",
                r"C:\ProgramData\RemoteDesktopHost"
            ])),
            Some(CliLaunchAction::HeadlessHost {
                data_dir: Some(PathBuf::from(r"C:\ProgramData\RemoteDesktopHost"))
            })
        );
        assert_eq!(
            parse_cli_launch_action(&vec_args(&[
                r"--data-dir=D:\RD_Data",
                "--headless-host"
            ])),
            Some(CliLaunchAction::HeadlessHost {
                data_dir: Some(PathBuf::from(r"D:\RD_Data"))
            })
        );
        assert_eq!(
            parse_cli_launch_action(&vec_args(&[
                "--session-helper",
                "--parent-pid",
                "4242",
                "--session-id",
                "2"
            ])),
            Some(CliLaunchAction::SessionHelper {
                parent_pid: Some(4242),
                session_id: 2,
            })
        );
    }

    #[test]
    fn parses_gui_minimized_and_data_dir_flags() {
        let opts = parse_gui_launch_options(&vec_args(&[
            "--minimized",
            "--data-dir",
            r"C:\Users\Test\RD",
        ]));
        assert!(opts.minimized);
        assert_eq!(opts.data_dir, Some(PathBuf::from(r"C:\Users\Test\RD")));
    }

    #[test]
    fn close_to_background_and_power_policies_enforce_safety_invariants() {
        let mut cfg = AppConfig::default();
        let mut snap = SessionSnapshot::default();

        // Default config (unattended OFF, idle): closing window exits normally & power guard stays OFF
        assert!(!cfg.security.unattended_access);
        assert!(!should_intercept_close_to_background(
            false, &cfg, false, &snap
        ));
        assert_eq!(
            compute_runtime_power_policy(&cfg, false, &snap),
            (false, false, false)
        );

        // Unattended enabled in config WITHOUT host password: MUST NOT intercept or hold power lock
        cfg.security.unattended_access = true;
        assert!(!should_intercept_close_to_background(
            false, &cfg, false, &snap
        ));
        assert_eq!(
            compute_runtime_power_policy(&cfg, false, &snap),
            (false, false, false)
        );

        // Unattended enabled WITH host password: intercepts close to background & keeps system awake (display allowed to sleep)
        assert!(should_intercept_close_to_background(
            false, &cfg, true, &snap
        ));
        assert_eq!(
            compute_runtime_power_policy(&cfg, true, &snap),
            (true, false, false)
        );

        // Explicit quit always bypasses close interception
        assert!(!should_intercept_close_to_background(
            true, &cfg, true, &snap
        ));

        // Active host session intercepts close even when unattended is OFF, and wakes display
        cfg.security.unattended_access = false;
        snap.state = SessionFsmState::Active;
        snap.role = SessionRole::Host;
        assert!(should_intercept_close_to_background(
            false, &cfg, false, &snap
        ));
        assert_eq!(
            compute_runtime_power_policy(&cfg, false, &snap),
            (false, true, true)
        );
    }
}
