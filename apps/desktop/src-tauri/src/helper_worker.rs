//! Active-console-session `NT AUTHORITY\SYSTEM` helper runtime (`rd-desktop.exe --session-helper`).
//!
//! Spawned exclusively by the Session 0 `RemoteDesktopSystemHelper` Windows Service using
//! `CreateProcessAsUserW` with `TokenSessionId = WTSGetActiveConsoleSessionId()`.
//! Runs completely headless (no Tauri / no WebView2 / no HWND) so capture and input threads
//! can freely call `OpenInputDesktop` + `SetThreadDesktop` across `Default` and `Winlogon`
//! (Lock Screen / Windows Login Password screen / UAC Secure Desktop).

#[cfg(target_os = "windows")]
mod win {
    use anyhow::Result;
    use rd_capture::dxgi_windows::SystemHelperCaptureEngine;
    use rd_capture::CaptureError;
    use rd_input::windows::DirectSystemInputWorker;
    use rd_platform_windows::dpi::{
        active_input_desktop_name, current_thread_desktop_name, is_running_as_system,
    };
    use rd_platform_windows::system_service::{
        request_service_send_sas, run_helper_pipe_server, HelperClientIdentity,
        HelperConnectionHandler, HelperRequest, HelperResponse, ShmFrameWriter,
        MAX_INPUT_BATCH_ITEMS,
    };
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use tracing::warn;

    struct ActiveCaptureState {
        engine: SystemHelperCaptureEngine,
        shm: ShmFrameWriter,
    }

    struct SessionHelperConnHandler {
        client: HelperClientIdentity,
        session_id: u32,
        input_worker: Arc<DirectSystemInputWorker>,
        capture: Option<ActiveCaptureState>,
    }

    impl SessionHelperConnHandler {
        fn start_capture(&mut self, display_id: Option<String>) -> HelperResponse {
            self.capture = None;
            let (engine, display, desktop_name) = match SystemHelperCaptureEngine::start(display_id)
            {
                Ok(v) => v,
                Err(e) => {
                    return HelperResponse::Error {
                        message: format!("SYSTEM 助手初始化采集失败: {e}"),
                    };
                }
            };
            let byte_size = (display.width as usize)
                .saturating_mul(display.height as usize)
                .saturating_mul(4)
                .max(4096);
            let shm = match ShmFrameWriter::create(byte_size, self.client.user_sid.as_deref()) {
                Ok(s) => s,
                Err(e) => {
                    return HelperResponse::Error {
                        message: format!("创建系统助手共享内存失败: {e}"),
                    };
                }
            };
            let shm_name = shm.name().to_string();
            let shm_size = shm.size() as u64;
            self.capture = Some(ActiveCaptureState { engine, shm });
            HelperResponse::CaptureStarted {
                shm_name,
                shm_size,
                display,
                desktop_name,
            }
        }

        fn capture_frame(&mut self, force: bool, timeout_ms: u32) -> HelperResponse {
            let Some(cap) = self.capture.as_mut() else {
                return HelperResponse::Error {
                    message: "采集会话尚未启动".into(),
                };
            };

            let mut remapped_shm: Option<(String, u64)> = None;
            let res = match cap.engine.capture_into_shm(cap.shm.as_mut_slice(), force, timeout_ms) {
                Ok(v) => Ok(v),
                Err(CaptureError::ResolutionChanged) => {
                    let disp = cap.engine.active_display();
                    let new_size = (disp.width as usize)
                        .saturating_mul(disp.height as usize)
                        .saturating_mul(4)
                        .max(4096);
                    match ShmFrameWriter::create(new_size, self.client.user_sid.as_deref()) {
                        Ok(new_shm) => {
                            remapped_shm = Some((new_shm.name().to_string(), new_shm.size() as u64));
                            cap.shm = new_shm;
                            cap.engine
                                .capture_into_shm(cap.shm.as_mut_slice(), true, timeout_ms)
                        }
                        Err(e) => {
                            return HelperResponse::Error {
                                message: format!("重建共享内存失败: {e}"),
                            };
                        }
                    }
                }
                Err(e) => Err(e),
            };

            match res {
                Ok(Some(meta)) => HelperResponse::CaptureFrameResult {
                    has_frame: true,
                    desktop_is_default: meta.desktop_is_default,
                    desktop_name: meta.desktop_name,
                    width: meta.width,
                    height: meta.height,
                    stride: meta.stride,
                    timestamp_us: meta.timestamp_us,
                    display_numeric_id: meta.display_numeric_id,
                    dirty_area_ratio: meta.dirty_area_ratio,
                    shm_name: remapped_shm.as_ref().map(|(n, _)| n.clone()),
                    shm_size: remapped_shm
                        .as_ref()
                        .map(|(_, s)| *s)
                        .unwrap_or(cap.shm.size() as u64),
                },
                Ok(None) => {
                    let desktop_name = cap.engine.current_desktop_name();
                    let desktop_is_default = desktop_name.eq_ignore_ascii_case("Default");
                    HelperResponse::CaptureFrameResult {
                        has_frame: false,
                        desktop_is_default,
                        desktop_name,
                        width: cap.engine.active_display().width,
                        height: cap.engine.active_display().height,
                        stride: cap.engine.active_display().width * 4,
                        timestamp_us: 0,
                        display_numeric_id: cap.engine.active_display().numeric_id,
                        dirty_area_ratio: 0.0,
                        shm_name: remapped_shm.as_ref().map(|(n, _)| n.clone()),
                        shm_size: remapped_shm
                            .as_ref()
                            .map(|(_, s)| *s)
                            .unwrap_or(cap.shm.size() as u64),
                    }
                }
                Err(e) => {
                    warn!(error = %e, "SYSTEM helper capture_into_shm error");
                    HelperResponse::Error {
                        message: e.to_string(),
                    }
                }
            }
        }
    }

    impl HelperConnectionHandler for SessionHelperConnHandler {
        fn handle(&mut self, req: HelperRequest) -> HelperResponse {
            match req {
                HelperRequest::Ping => {
                    let desktop_name = active_input_desktop_name()
                        .ok()
                        .or_else(current_thread_desktop_name)
                        .unwrap_or_else(|| "Unknown".to_string());
                    HelperResponse::Pong {
                        session_id: self.session_id,
                        running_as_system: is_running_as_system(),
                        desktop_name,
                        pid: std::process::id(),
                    }
                }
                HelperRequest::GetVirtualDesktop => {
                    let r = self.input_worker.virtual_desktop();
                    HelperResponse::VirtualDesktop {
                        x: r.x,
                        y: r.y,
                        width: r.width,
                        height: r.height,
                    }
                }
                HelperRequest::SendInputs { items } => {
                    if items.len() > MAX_INPUT_BATCH_ITEMS {
                        return HelperResponse::Error {
                            message: format!("输入批处理项超限 ({})", items.len()),
                        };
                    }
                    match self.input_worker.send_items(items) {
                        Ok(()) => HelperResponse::Ok,
                        Err(e) => HelperResponse::Error {
                            message: e.to_string(),
                        },
                    }
                }
                HelperRequest::LockWorkstation => match self.input_worker.lock_workstation() {
                    Ok(()) => HelperResponse::Ok,
                    Err(e) => HelperResponse::Error {
                        message: e.to_string(),
                    },
                },
                HelperRequest::SendSas => match request_service_send_sas() {
                    Ok(()) => HelperResponse::Ok,
                    Err(e) => HelperResponse::Error {
                        message: e.to_string(),
                    },
                },
                HelperRequest::WakeDisplay => match self.input_worker.wake_display() {
                    Ok(()) => HelperResponse::Ok,
                    Err(e) => HelperResponse::Error {
                        message: e.to_string(),
                    },
                },
                HelperRequest::CaptureStart { display_id } => self.start_capture(display_id),
                HelperRequest::CaptureFrame { force, timeout_ms } => {
                    self.capture_frame(force, timeout_ms)
                }
                HelperRequest::CaptureSwitchDisplay { display_id } => {
                    self.start_capture(Some(display_id))
                }
                HelperRequest::CaptureStop => {
                    self.capture = None;
                    HelperResponse::Ok
                }
            }
        }
    }

    pub fn run_session_helper_main(parent_pid: Option<u32>, session_id: u32) -> Result<()> {
        let stop = Arc::new(AtomicBool::new(false));
        let input_worker = Arc::new(DirectSystemInputWorker::start());
        run_helper_pipe_server(stop, parent_pid, move |client| {
            Box::new(SessionHelperConnHandler {
                client,
                session_id,
                input_worker: Arc::clone(&input_worker),
                capture: None,
            })
        })
    }
}

#[cfg(target_os = "windows")]
pub use win::run_session_helper_main;

#[cfg(not(target_os = "windows"))]
pub fn run_session_helper_main(_parent_pid: Option<u32>, _session_id: u32) -> anyhow::Result<()> {
    Err(anyhow::anyhow!("仅 Windows 支持系统权限会话助手"))
}
