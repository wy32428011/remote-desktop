#[cfg(target_os = "windows")]
use rd_core::RdError;
use rd_core::{DisplayInfo, Result};

#[cfg(target_os = "windows")]
use crate::{map_normalized_to_virtual_desktop, DesktopRect, VirtualDesktopCache};
use crate::{
    normalize_scancode, InputInjector, MouseBtn, PressedInputItem, PressedStateTracker,
    SystemShortcut,
};

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use rd_platform_windows::dpi::{
        attach_active_input_desktop_if_changed, is_running_as_system,
        is_secure_desktop_likely_active, wake_display_if_asleep, ThreadDpiGuard,
    };
    use rd_platform_windows::sysinfo::check_foreground_uipi_blocked;
    use rd_platform_windows::system_service::{
        request_service_send_sas, HelperInputItem, HelperRequest, HelperResponse,
        SystemHelperClient, MAX_INPUT_BATCH_ITEMS,
    };
    use std::mem::size_of;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};
    use windows::Win32::Foundation::GetLastError;
    use windows::Win32::System::Shutdown::LockWorkStation;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYBD_EVENT_FLAGS,
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE,
        MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN,
        MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEEVENTF_XDOWN,
        MOUSEEVENTF_XUP, MOUSEINPUT, MOUSE_EVENT_FLAGS, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
        SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
    };

    fn helper_items_from_inputs(inputs: &[INPUT]) -> Vec<HelperInputItem> {
        let mut out = Vec::with_capacity(inputs.len());
        for inp in inputs {
            unsafe {
                if inp.r#type == INPUT_MOUSE {
                    let mi = inp.Anonymous.mi;
                    out.push(HelperInputItem::Mouse {
                        dx: mi.dx,
                        dy: mi.dy,
                        mouse_data: mi.mouseData,
                        flags: mi.dwFlags.0,
                    });
                } else if inp.r#type == INPUT_KEYBOARD {
                    let ki = inp.Anonymous.ki;
                    out.push(HelperInputItem::Key {
                        vk: ki.wVk.0,
                        scan: ki.wScan,
                        flags: ki.dwFlags.0,
                    });
                }
            }
        }
        out
    }

    fn inputs_from_helper_items(items: &[HelperInputItem]) -> Vec<INPUT> {
        let mut out = Vec::with_capacity(items.len());
        for item in items {
            match *item {
                HelperInputItem::Mouse {
                    dx,
                    dy,
                    mouse_data,
                    flags,
                } => out.push(INPUT {
                    r#type: INPUT_MOUSE,
                    Anonymous: INPUT_0 {
                        mi: MOUSEINPUT {
                            dx,
                            dy,
                            mouseData: mouse_data,
                            dwFlags: MOUSE_EVENT_FLAGS(flags),
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                }),
                HelperInputItem::Key { vk, scan, flags } => out.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: scan,
                            dwFlags: KEYBD_EVENT_FLAGS(flags),
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                }),
            }
        }
        out
    }

    enum DirectSysCmd {
        SendItems {
            items: Vec<HelperInputItem>,
            reply: mpsc::SyncSender<Result<()>>,
        },
        VirtualDesktop {
            reply: mpsc::SyncSender<DesktopRect>,
        },
        LockWorkstation {
            reply: mpsc::SyncSender<Result<()>>,
        },
        WakeDisplay {
            reply: mpsc::SyncSender<Result<()>>,
        },
        Shutdown,
    }

    /// Dedicated OS input thread used inside `rd-desktop.exe --session-helper` (running as
    /// `NT AUTHORITY\SYSTEM` in the active console session). Owns no windows/hooks so
    /// `SetThreadDesktop` can freely switch between `Default` and `Winlogon` (Lock Screen / UAC).
    pub struct DirectSystemInputWorker {
        tx: Option<mpsc::SyncSender<DirectSysCmd>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl DirectSystemInputWorker {
        pub fn start() -> Self {
            let (tx, rx) = mpsc::sync_channel::<DirectSysCmd>(128);
            let worker = std::thread::Builder::new()
                .name("rd-helper-input".into())
                .spawn(move || {
                    let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
                    let _ = attach_active_input_desktop_if_changed(true);
                    let mut last_desktop_sync = Instant::now();

                    while let Ok(cmd) = rx.recv() {
                        if last_desktop_sync.elapsed() >= Duration::from_millis(80) {
                            let _ = attach_active_input_desktop_if_changed(false);
                            last_desktop_sync = Instant::now();
                        }
                        match cmd {
                            DirectSysCmd::SendItems { items, reply } => {
                                let raw = inputs_from_helper_items(&items);
                                let mut res = Ok(());
                                for chunk in raw.chunks(MAX_INPUT_BATCH_ITEMS.max(1)) {
                                    let expected = chunk.len() as u32;
                                    let sent = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) };
                                    if sent == expected {
                                        continue;
                                    }
                                    let _ = attach_active_input_desktop_if_changed(true);
                                    last_desktop_sync = Instant::now();
                                    let rem = &chunk[(sent as usize).min(chunk.len())..];
                                    let retry = unsafe { SendInput(rem, size_of::<INPUT>() as i32) };
                                    if retry == rem.len() as u32 {
                                        continue;
                                    }
                                    let err = unsafe { GetLastError() };
                                    res = Err(RdError::Input(format!(
                                        "SYSTEM 助手 SendInput 返回 {retry}/{} (last_error={err:?})",
                                        rem.len()
                                    )));
                                    break;
                                }
                                let _ = reply.send(res);
                            }
                            DirectSysCmd::VirtualDesktop { reply } => {
                                let _ = attach_active_input_desktop_if_changed(false);
                                let rect = unsafe {
                                    DesktopRect {
                                        x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                                        y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                                        width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                                        height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
                                    }
                                };
                                let _ = reply.send(rect);
                            }
                            DirectSysCmd::LockWorkstation { reply } => {
                                let _ = attach_active_input_desktop_if_changed(false);
                                let res = unsafe { LockWorkStation() }
                                    .map_err(|e| RdError::Input(format!("LockWorkStation 失败: {e}")));
                                let _ = reply.send(res);
                            }
                            DirectSysCmd::WakeDisplay { reply } => {
                                wake_display_if_asleep();
                                let _ = attach_active_input_desktop_if_changed(true);
                                let wake_move = [WindowsInputInjector::make_mouse_input(
                                    0,
                                    0,
                                    0,
                                    MOUSEEVENTF_MOVE.0,
                                )];
                                unsafe {
                                    let _ = SendInput(&wake_move, size_of::<INPUT>() as i32);
                                }
                                let _ = reply.send(Ok(()));
                            }
                            DirectSysCmd::Shutdown => break,
                        }
                    }
                })
                .ok();
            Self {
                tx: worker.as_ref().map(|_| tx),
                worker,
            }
        }

        pub fn send_items(&self, items: Vec<HelperInputItem>) -> Result<()> {
            let tx = self
                .tx
                .as_ref()
                .ok_or_else(|| RdError::Input("SYSTEM 输入工作线程不可用".into()))?;
            let (rtx, rrx) = mpsc::sync_channel(1);
            tx.send(DirectSysCmd::SendItems { items, reply: rtx })
                .map_err(|_| RdError::Input("SYSTEM 输入工作线程已退出".into()))?;
            rrx.recv_timeout(Duration::from_secs(2))
                .map_err(|_| RdError::Input("SYSTEM 输入工作线程响应超时".into()))?
        }

        pub fn virtual_desktop(&self) -> DesktopRect {
            if let Some(tx) = &self.tx {
                let (rtx, rrx) = mpsc::sync_channel(1);
                if tx.send(DirectSysCmd::VirtualDesktop { reply: rtx }).is_ok() {
                    if let Ok(rect) = rrx.recv_timeout(Duration::from_millis(500)) {
                        return rect;
                    }
                }
            }
            DesktopRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        }

        pub fn lock_workstation(&self) -> Result<()> {
            let tx = self
                .tx
                .as_ref()
                .ok_or_else(|| RdError::Input("SYSTEM 输入工作线程不可用".into()))?;
            let (rtx, rrx) = mpsc::sync_channel(1);
            tx.send(DirectSysCmd::LockWorkstation { reply: rtx })
                .map_err(|_| RdError::Input("SYSTEM 输入工作线程已退出".into()))?;
            rrx.recv_timeout(Duration::from_secs(2))
                .map_err(|_| RdError::Input("SYSTEM 锁屏请求超时".into()))?
        }

        pub fn wake_display(&self) -> Result<()> {
            let tx = self
                .tx
                .as_ref()
                .ok_or_else(|| RdError::Input("SYSTEM 输入工作线程不可用".into()))?;
            let (rtx, rrx) = mpsc::sync_channel(1);
            tx.send(DirectSysCmd::WakeDisplay { reply: rtx })
                .map_err(|_| RdError::Input("SYSTEM 输入工作线程已退出".into()))?;
            rrx.recv_timeout(Duration::from_secs(2))
                .map_err(|_| RdError::Input("SYSTEM 唤醒显示请求超时".into()))?
        }
    }

    impl Drop for DirectSystemInputWorker {
        fn drop(&mut self) {
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(DirectSysCmd::Shutdown);
            }
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }

    enum InputWorkerCmd {
        SendInputs {
            inputs: Vec<INPUT>,
            check_uipi: bool,
            reply: mpsc::SyncSender<Result<()>>,
        },
        VirtualDesktop {
            reply: mpsc::SyncSender<DesktopRect>,
        },
        LockWorkstation {
            reply: mpsc::SyncSender<Result<()>>,
        },
        SendSas {
            reply: mpsc::SyncSender<Result<()>>,
        },
        Shutdown,
    }

    // SAFETY: `INPUT` is a plain POD Win32 struct containing integer coordinates/scancodes/flags.
    unsafe impl Send for InputWorkerCmd {}

    pub struct WindowsInputInjector {
        tracker: PressedStateTracker,
        vdesk_cache: VirtualDesktopCache,
        restricted: bool,
        tx: Option<mpsc::SyncSender<InputWorkerCmd>>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl WindowsInputInjector {
        pub fn new() -> Self {
            let (tx, rx) = mpsc::sync_channel::<InputWorkerCmd>(64);
            let worker = std::thread::Builder::new()
                .name("rd-host-input".into())
                .spawn(move || Self::worker_loop(rx))
                .ok();
            Self {
                tracker: PressedStateTracker::default(),
                vdesk_cache: VirtualDesktopCache::default(),
                restricted: false,
                tx: worker.as_ref().map(|_| tx),
                worker,
            }
        }

        fn ensure_helper_client<'a>(
            helper: &'a mut Option<SystemHelperClient>,
            last_probe: &mut Instant,
            force_probe: bool,
        ) -> Option<&'a mut SystemHelperClient> {
            if is_running_as_system() {
                return None;
            }
            if helper.is_none()
                && (force_probe || last_probe.elapsed() >= Duration::from_millis(400))
            {
                *last_probe = Instant::now();
                let timeout_ms = if force_probe { 220 } else { 120 };
                match SystemHelperClient::connect(timeout_ms) {
                    Ok(c) => {
                        info!("WindowsInputInjector connected to SYSTEM helper service");
                        *helper = Some(c);
                    }
                    Err(first_err) => {
                        if force_probe {
                            std::thread::sleep(Duration::from_millis(30));
                            if let Ok(c) = SystemHelperClient::connect(220) {
                                info!("WindowsInputInjector reconnected to SYSTEM helper service on retry");
                                *helper = Some(c);
                            } else {
                                debug!(error = %first_err, "SYSTEM helper service not connected for input");
                            }
                        } else {
                            debug!(error = %first_err, "SYSTEM helper service not connected for input");
                        }
                    }
                }
            }
            helper.as_mut()
        }

        fn send_batches_via_helper(
            inputs: &[INPUT],
            helper: &mut Option<SystemHelperClient>,
            last_helper_probe: &mut Instant,
            force_probe: bool,
        ) -> Option<Result<()>> {
            let all_items = helper_items_from_inputs(inputs);
            if all_items.is_empty() {
                return Some(Ok(()));
            }
            Self::ensure_helper_client(helper, last_helper_probe, force_probe)?;

            for chunk in all_items.chunks(MAX_INPUT_BATCH_ITEMS.max(1)) {
                let req = HelperRequest::SendInputs {
                    items: chunk.to_vec(),
                };
                let first_try = helper
                    .as_mut()
                    .unwrap()
                    .request_with_timeout(&req, 1500);
                match first_try {
                    Ok(HelperResponse::Ok) => continue,
                    Ok(HelperResponse::Error { message }) => {
                        warn!(error = %message, "SYSTEM helper input execution returned error");
                        return Some(Err(RdError::Input(message)));
                    }
                    Ok(_) => continue,
                    Err(e) => {
                        warn!(error = %e, "SYSTEM helper input pipe dropped; reconnecting on-demand");
                        *helper = None;
                        // Immediate on-demand reconnect if the pipe transiently dropped or session helper restarted
                        if let Some(reconnected) =
                            Self::ensure_helper_client(helper, last_helper_probe, true)
                        {
                            match reconnected.request_with_timeout(&req, 1500) {
                                Ok(HelperResponse::Ok) => continue,
                                Ok(HelperResponse::Error { message }) => {
                                    return Some(Err(RdError::Input(message)));
                                }
                                Ok(_) => continue,
                                Err(e2) => {
                                    warn!(error = %e2, "SYSTEM helper on-demand reconnect request failed");
                                    *helper = None;
                                    return None;
                                }
                            }
                        }
                        return None;
                    }
                }
            }
            Some(Ok(()))
        }

        fn worker_loop(rx: mpsc::Receiver<InputWorkerCmd>) {
            let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
            let _ = attach_active_input_desktop_if_changed(true);

            let mut helper: Option<SystemHelperClient> = None;
            let mut last_helper_probe = Instant::now() - Duration::from_secs(10);
            let mut elevated_route_active = false;

            let mut last_fg_hwnd: isize = 0;
            let mut last_uipi_check = Instant::now() - Duration::from_secs(5);
            let mut cached_uipi_reason: Option<String> = None;

            while let Ok(cmd) = rx.recv() {
                match cmd {
                    InputWorkerCmd::SendInputs {
                        inputs,
                        check_uipi,
                        reply,
                    } => {
                        let res = Self::exec_send_inputs_with_helper(
                            &inputs,
                            check_uipi,
                            &mut helper,
                            &mut last_helper_probe,
                            &mut elevated_route_active,
                            &mut last_fg_hwnd,
                            &mut last_uipi_check,
                            &mut cached_uipi_reason,
                        );
                        let _ = reply.send(res);
                    }
                    InputWorkerCmd::VirtualDesktop { reply } => {
                        let rect = if is_secure_desktop_likely_active() {
                            if let Some(client) =
                                Self::ensure_helper_client(&mut helper, &mut last_helper_probe, false)
                            {
                                match client.request_with_timeout(&HelperRequest::GetVirtualDesktop, 400)
                                {
                                    Ok(HelperResponse::VirtualDesktop {
                                        x,
                                        y,
                                        width,
                                        height,
                                    }) if width > 0 && height > 0 => DesktopRect {
                                        x,
                                        y,
                                        width,
                                        height,
                                    },
                                    Err(_) => {
                                        helper = None;
                                        Self::local_virtual_desktop()
                                    }
                                    _ => Self::local_virtual_desktop(),
                                }
                            } else {
                                Self::local_virtual_desktop()
                            }
                        } else {
                            Self::local_virtual_desktop()
                        };
                        let _ = reply.send(rect);
                    }
                    InputWorkerCmd::LockWorkstation { reply } => {
                        let res = if let Some(client) =
                            Self::ensure_helper_client(&mut helper, &mut last_helper_probe, true)
                        {
                            match client.request_with_timeout(&HelperRequest::LockWorkstation, 1500)
                            {
                                Ok(HelperResponse::Ok) => Ok(()),
                                Ok(HelperResponse::Error { message }) => {
                                    Err(RdError::Input(message))
                                }
                                _ => {
                                    helper = None;
                                    unsafe { LockWorkStation() }.map_err(|e| {
                                        RdError::Input(format!("LockWorkStation 失败: {e}"))
                                    })
                                }
                            }
                        } else {
                            unsafe { LockWorkStation() }
                                .map_err(|e| RdError::Input(format!("LockWorkStation 失败: {e}")))
                        };
                        let _ = reply.send(res);
                    }
                    InputWorkerCmd::SendSas { reply } => {
                        let res = if is_running_as_system() {
                            request_service_send_sas()
                                .map_err(|e| RdError::Input(format!("SendSAS 失败: {e}")))
                        } else if let Some(client) =
                            Self::ensure_helper_client(&mut helper, &mut last_helper_probe, true)
                        {
                            match client.request_with_timeout(&HelperRequest::SendSas, 2000) {
                                Ok(HelperResponse::Ok) => Ok(()),
                                Ok(HelperResponse::Error { message }) => {
                                    Err(RdError::Input(message))
                                }
                                Err(e) => {
                                    helper = None;
                                    Err(RdError::Input(format!("调用系统服务发送 Ctrl+Alt+Del 失败: {e}")))
                                }
                                _ => Err(RdError::Input("发送 Ctrl+Alt+Del 返回异常响应".into())),
                            }
                        } else {
                            Err(RdError::Input(
                                "发送 Ctrl+Alt+Del 需要被控端启用「系统权限服务」（LocalSystem）。请在被控端主页或安全中心点击「一键启用系统权限服务」。".into(),
                            ))
                        };
                        let _ = reply.send(res);
                    }
                    InputWorkerCmd::Shutdown => break,
                }
            }
        }

        fn local_virtual_desktop() -> DesktopRect {
            unsafe {
                DesktopRect {
                    x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                    y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                    width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
                }
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn exec_send_inputs_with_helper(
            inputs: &[INPUT],
            check_uipi: bool,
            helper: &mut Option<SystemHelperClient>,
            last_helper_probe: &mut Instant,
            elevated_route_active: &mut bool,
            last_fg_hwnd: &mut isize,
            last_uipi_check: &mut Instant,
            cached_uipi_reason: &mut Option<String>,
        ) -> Result<()> {
            if inputs.is_empty() {
                return Ok(());
            }

            // 1. Refresh foreground UIPI & secure-desktop detection to decide whether we need
            //    SYSTEM helper elevation or can run ultra-low-latency user-mode `SendInput`.
            let secure_desktop = !is_running_as_system() && is_secure_desktop_likely_active();
            if !secure_desktop && check_uipi {
                let fg = unsafe { GetForegroundWindow() }.0 as isize;
                if fg != *last_fg_hwnd || last_uipi_check.elapsed() >= Duration::from_millis(250) {
                    *last_fg_hwnd = fg;
                    *last_uipi_check = Instant::now();
                    *cached_uipi_reason = check_foreground_uipi_blocked();
                }
            }

            // For `release_all_inputs` (`check_uipi == false`), also route through helper if we were
            // already elevated or on secure desktop so held keys on an admin/UAC window release cleanly.
            let need_helper = secure_desktop
                || cached_uipi_reason.is_some()
                || (!check_uipi && (*elevated_route_active || helper.is_some()));

            if need_helper {
                let newly_elevating = !*elevated_route_active;
                if let Some(helper_res) = Self::send_batches_via_helper(
                    inputs,
                    helper,
                    last_helper_probe,
                    newly_elevating,
                ) {
                    *elevated_route_active = true;
                    return helper_res;
                }
                // Helper unavailable: if this is an unconditional release (`!check_uipi`), still best-effort
                // release on the local thread desktop so user-mode queues never retain stuck keys.
                if !check_uipi {
                    let _ = Self::exec_local_send_inputs(inputs);
                    return Ok(());
                }
            } else if *elevated_route_active {
                debug!("Windows returned to standard desktop/window; downgrading input path back to direct user-mode SendInput");
                *elevated_route_active = false;
            }

            // 2. Direct user-mode `SendInput` (when not pre-flagged as UIPI-blocked or when helper is absent).
            if cached_uipi_reason.is_none()
                && !secure_desktop
                && Self::exec_local_send_inputs(inputs).is_ok()
            {
                return Ok(());
            }

            // 3. User-mode `SendInput` failed (e.g. `ERROR_ACCESS_DENIED` / UIPI / sudden switch to
            //    `Winlogon` Lock Screen or UAC) -> immediately auto-elevate to `RemoteDesktopSystemHelper`!
            if let Some(helper_res) =
                Self::send_batches_via_helper(inputs, helper, last_helper_probe, true)
            {
                *elevated_route_active = true;
                return helper_res;
            }

            // 4. Both user-mode and SYSTEM helper failed: build an accurate, actionable diagnostic error.
            if let Some(reason) = check_foreground_uipi_blocked().or_else(|| cached_uipi_reason.clone())
            {
                *cached_uipi_reason = Some(reason.clone());
                return Err(RdError::Input(reason));
            }
            let err = unsafe { GetLastError() };
            if secure_desktop || is_secure_desktop_likely_active() {
                return Err(RdError::Input(format!(
                    "SendInput 返回 0 (last_error={err:?})，被控端当前正处于 Windows 锁屏/登录密码界面或 UAC 安全桌面 (Winlogon)，普通管理员权限无法跨桌面注入。请在被控端启用「系统权限服务」以支持锁屏画面显示与密码输入"
                )));
            }
            if rd_platform_windows::sysinfo::is_process_elevated() {
                Err(RdError::Input(format!(
                    "SendInput 返回 0 (last_error={err:?})，被控端已为管理员权限，可能处于安全桌面/锁屏/受保护进程或被安全策略拦截"
                )))
            } else {
                Err(RdError::Input(format!(
                    "SendInput 返回 0 (last_error={err:?})，前景窗口可能处于较高权限级别 (UIPI)"
                )))
            }
        }

        fn exec_local_send_inputs(inputs: &[INPUT]) -> Result<()> {
            if inputs.is_empty() {
                return Ok(());
            }
            for chunk in inputs.chunks(MAX_INPUT_BATCH_ITEMS.max(1)) {
                let expected = chunk.len() as u32;
                let sent = unsafe { SendInput(chunk, size_of::<INPUT>() as i32) };
                if sent == expected {
                    continue;
                }
                // Retry remaining items once after re-attaching the dedicated OS input thread to the active desktop
                let _ = attach_active_input_desktop_if_changed(true);
                let rem = &chunk[(sent as usize).min(chunk.len())..];
                let retry = unsafe { SendInput(rem, size_of::<INPUT>() as i32) };
                if retry == rem.len() as u32 {
                    continue;
                }
                let err = unsafe { GetLastError() };
                return Err(RdError::Input(format!(
                    "SendInput 返回 {retry}/{} (last_error={err:?})",
                    rem.len()
                )));
            }
            Ok(())
        }

        fn query_virtual_desktop_rect_via(tx: &Option<mpsc::SyncSender<InputWorkerCmd>>) -> DesktopRect {
            if let Some(tx) = tx {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                if tx.send(InputWorkerCmd::VirtualDesktop { reply: reply_tx }).is_ok() {
                    if let Ok(rect) = reply_rx.recv_timeout(Duration::from_millis(500)) {
                        return rect;
                    }
                }
            }
            let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
            unsafe {
                DesktopRect {
                    x: GetSystemMetrics(SM_XVIRTUALSCREEN),
                    y: GetSystemMetrics(SM_YVIRTUALSCREEN),
                    width: GetSystemMetrics(SM_CXVIRTUALSCREEN),
                    height: GetSystemMetrics(SM_CYVIRTUALSCREEN),
                }
            }
        }

        fn virtual_desktop_rect(&mut self, display: Option<&DisplayInfo>) -> DesktopRect {
            let tx_ref = &self.tx;
            self.vdesk_cache
                .get_or_refresh(display, || Self::query_virtual_desktop_rect_via(tx_ref))
        }

        fn send_raw_inputs(&mut self, inputs: &[INPUT]) -> Result<()> {
            self.send_raw_inputs_inner(inputs, true)
        }

        fn send_raw_inputs_inner(&mut self, inputs: &[INPUT], check_uipi: bool) -> Result<()> {
            if inputs.is_empty() {
                return Ok(());
            }
            let res = if let Some(tx) = &self.tx {
                let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                tx.send(InputWorkerCmd::SendInputs {
                    inputs: inputs.to_vec(),
                    check_uipi,
                    reply: reply_tx,
                })
                .map_err(|_| RdError::Input("输入注入工作线程已退出".into()))?;
                reply_rx
                    .recv_timeout(Duration::from_secs(2))
                    .map_err(|_| RdError::Input("等待输入注入工作线程响应超时".into()))?
            } else {
                Self::exec_local_send_inputs(inputs)
            };

            self.restricted = res.is_err();
            res
        }

        fn make_mouse_input(dx: i32, dy: i32, mouse_data: u32, flags: u32) -> INPUT {
            INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: mouse_data,
                        dwFlags: MOUSE_EVENT_FLAGS(flags),
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        }

        fn make_key_scancode_input(scancode: u16, extended: bool, pressed: bool) -> INPUT {
            let mut flags = KEYEVENTF_SCANCODE;
            if extended {
                flags |= KEYEVENTF_EXTENDEDKEY;
            }
            if !pressed {
                flags |= KEYEVENTF_KEYUP;
            }
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(0),
                        wScan: scancode,
                        dwFlags: flags,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            }
        }

        fn send_vk_scancode_combo(&mut self, keys: &[(u16, u16, bool)]) -> Result<()> {
            let mut inputs = Vec::with_capacity(keys.len() * 2);
            for &(vk, scan, extended) in keys {
                let mut flags = KEYBD_EVENT_FLAGS(0);
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: scan,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            for &(vk, scan, extended) in keys.iter().rev() {
                let mut flags = KEYEVENTF_KEYUP;
                if extended {
                    flags |= KEYEVENTF_EXTENDEDKEY;
                }
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: scan,
                            dwFlags: flags,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            self.send_raw_inputs(&inputs)
        }
    }

    impl Default for WindowsInputInjector {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for WindowsInputInjector {
        fn drop(&mut self) {
            let _ = self.release_all_inputs();
            if let Some(tx) = self.tx.take() {
                let _ = tx.send(InputWorkerCmd::Shutdown);
            }
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }

    impl InputInjector for WindowsInputInjector {
        fn move_mouse_abs(
            &mut self,
            display: &DisplayInfo,
            x_norm: f32,
            y_norm: f32,
        ) -> Result<()> {
            let vdesk = self.virtual_desktop_rect(Some(display));
            let (vx, vy) = map_normalized_to_virtual_desktop(x_norm, y_norm, display, vdesk);
            let flags = (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0;
            self.send_raw_inputs(&[Self::make_mouse_input(vx, vy, 0, flags)])
        }

        fn move_mouse_rel(&mut self, dx: i32, dy: i32) -> Result<()> {
            self.send_raw_inputs(&[Self::make_mouse_input(dx, dy, 0, MOUSEEVENTF_MOVE.0)])
        }

        fn mouse_button_at(
            &mut self,
            display: Option<&DisplayInfo>,
            coords: Option<(f32, f32)>,
            button: MouseBtn,
            pressed: bool,
        ) -> Result<()> {
            self.tracker.record_mouse(button, pressed);
            let (btn_flag, data) = match (button, pressed) {
                (MouseBtn::Left, true) => (MOUSEEVENTF_LEFTDOWN.0, 0),
                (MouseBtn::Left, false) => (MOUSEEVENTF_LEFTUP.0, 0),
                (MouseBtn::Right, true) => (MOUSEEVENTF_RIGHTDOWN.0, 0),
                (MouseBtn::Right, false) => (MOUSEEVENTF_RIGHTUP.0, 0),
                (MouseBtn::Middle, true) => (MOUSEEVENTF_MIDDLEDOWN.0, 0),
                (MouseBtn::Middle, false) => (MOUSEEVENTF_MIDDLEUP.0, 0),
                (MouseBtn::X1, true) => (MOUSEEVENTF_XDOWN.0, 1),
                (MouseBtn::X1, false) => (MOUSEEVENTF_XUP.0, 1),
                (MouseBtn::X2, true) => (MOUSEEVENTF_XDOWN.0, 2),
                (MouseBtn::X2, false) => (MOUSEEVENTF_XUP.0, 2),
            };

            // Atomic batch of coordinate positioning + button click per spec section 9.1
            if let (Some(disp), Some((xn, yn))) = (display, coords) {
                let vdesk = self.virtual_desktop_rect(Some(disp));
                let (vx, vy) = map_normalized_to_virtual_desktop(xn, yn, disp, vdesk);
                let move_flags =
                    (MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK).0;
                self.send_raw_inputs(&[
                    Self::make_mouse_input(vx, vy, 0, move_flags),
                    Self::make_mouse_input(0, 0, data, btn_flag),
                ])
            } else {
                self.send_raw_inputs(&[Self::make_mouse_input(0, 0, data, btn_flag)])
            }
        }

        fn mouse_wheel(&mut self, dx: i16, dy: i16) -> Result<()> {
            let mut inputs = Vec::with_capacity(2);
            if dy != 0 {
                inputs.push(Self::make_mouse_input(0, 0, dy as i32 as u32, MOUSEEVENTF_WHEEL.0));
            }
            if dx != 0 {
                inputs.push(Self::make_mouse_input(0, 0, dx as i32 as u32, MOUSEEVENTF_HWHEEL.0));
            }
            self.send_raw_inputs(&inputs)
        }

        fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<()> {
            let (sc, ext) = normalize_scancode(scancode, extended);
            if sc == 0 {
                return Ok(());
            }
            self.tracker.record_key(sc, ext, pressed);
            self.send_raw_inputs(&[Self::make_key_scancode_input(sc, ext, pressed)])
        }

        fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
            let mut inputs = Vec::new();
            for unit in text.encode_utf16() {
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
                inputs.push(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(0),
                            wScan: unit,
                            dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                            time: 0,
                            dwExtraInfo: 0,
                        },
                    },
                });
            }
            self.send_raw_inputs(&inputs)
        }

        fn release_all_inputs(&mut self) -> Result<()> {
            let lifo_items = self.tracker.drain_lifo();
            let mut inputs = Vec::with_capacity(lifo_items.len());
            for item in lifo_items {
                match item {
                    PressedInputItem::Key { scancode, extended } => {
                        inputs.push(Self::make_key_scancode_input(scancode, extended, false));
                    }
                    PressedInputItem::Mouse(btn) => {
                        let (flags, data) = match btn {
                            MouseBtn::Left => (MOUSEEVENTF_LEFTUP.0, 0),
                            MouseBtn::Right => (MOUSEEVENTF_RIGHTUP.0, 0),
                            MouseBtn::Middle => (MOUSEEVENTF_MIDDLEUP.0, 0),
                            MouseBtn::X1 => (MOUSEEVENTF_XUP.0, 1),
                            MouseBtn::X2 => (MOUSEEVENTF_XUP.0, 2),
                        };
                        inputs.push(Self::make_mouse_input(0, 0, data, flags));
                    }
                }
            }
            self.send_raw_inputs_inner(&inputs, false)
        }

        fn send_shortcut(&mut self, kind: SystemShortcut) -> Result<()> {
            let _ = self.release_all_inputs();
            match kind {
                SystemShortcut::ShowDesktop => {
                    self.send_vk_scancode_combo(&[(0x5B, 0x5B, true), (0x44, 0x20, false)])?
                }
                SystemShortcut::TaskManager => self.send_vk_scancode_combo(&[
                    (0xA2, 0x1D, false),
                    (0xA0, 0x2A, false),
                    (0x1B, 0x01, false),
                ])?,
                SystemShortcut::AltTab => {
                    self.send_vk_scancode_combo(&[(0xA4, 0x38, false), (0x09, 0x0F, false)])?
                }
                SystemShortcut::LockScreen => {
                    if let Some(tx) = &self.tx {
                        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                        let _ = tx.send(InputWorkerCmd::LockWorkstation { reply: reply_tx });
                        let _ = reply_rx.recv_timeout(Duration::from_secs(2));
                    } else {
                        unsafe {
                            let _ = LockWorkStation();
                        }
                    }
                }
                SystemShortcut::CtrlAltDel => {
                    if let Some(tx) = &self.tx {
                        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
                        tx.send(InputWorkerCmd::SendSas { reply: reply_tx })
                            .map_err(|_| RdError::Input("输入注入工作线程已退出".into()))?;
                        reply_rx
                            .recv_timeout(Duration::from_secs(3))
                            .map_err(|_| RdError::Input("等待 Ctrl+Alt+Del (SendSAS) 响应超时".into()))??;
                    } else {
                        request_service_send_sas()
                            .map_err(|e| RdError::Input(format!("SendSAS 失败: {e}")))?;
                    }
                }
            }
            Ok(())
        }

        fn is_restricted(&self) -> bool {
            self.restricted
        }

        fn active_pressed_count(&self) -> usize {
            self.tracker.pressed_count()
        }

        fn set_topology_epoch(&mut self, topology_epoch: u32) {
            self.vdesk_cache.set_topology_epoch(topology_epoch);
        }

        fn invalidate_virtual_desktop_cache(&mut self) {
            self.vdesk_cache.invalidate();
        }

        fn has_pressed_inputs(&self) -> bool {
            self.tracker.has_pressed_inputs()
        }

        fn held_input_duration(&self) -> Option<Duration> {
            self.tracker.held_duration()
        }

        fn idle_held_duration(&self) -> Option<Duration> {
            self.tracker.idle_since_last_change()
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;
    use std::time::Duration;
    #[derive(Default)]
    pub struct StubInputInjector {
        tracker: PressedStateTracker,
    }
    impl InputInjector for StubInputInjector {
        fn move_mouse_abs(&mut self, _d: &DisplayInfo, _x: f32, _y: f32) -> Result<()> {
            Ok(())
        }
        fn move_mouse_rel(&mut self, _dx: i32, _dy: i32) -> Result<()> {
            Ok(())
        }
        fn mouse_button_at(
            &mut self,
            _d: Option<&DisplayInfo>,
            _c: Option<(f32, f32)>,
            button: MouseBtn,
            pressed: bool,
        ) -> Result<()> {
            self.tracker.record_mouse(button, pressed);
            Ok(())
        }
        fn mouse_wheel(&mut self, _dx: i16, _dy: i16) -> Result<()> {
            Ok(())
        }
        fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> Result<()> {
            self.tracker.record_key(scancode, extended, pressed);
            Ok(())
        }
        fn inject_unicode_text(&mut self, _text: &str) -> Result<()> {
            Ok(())
        }
        fn release_all_inputs(&mut self) -> Result<()> {
            self.tracker.drain_all();
            Ok(())
        }
        fn send_shortcut(&mut self, _kind: SystemShortcut) -> Result<()> {
            Ok(())
        }
        fn is_restricted(&self) -> bool {
            false
        }
        fn active_pressed_count(&self) -> usize {
            self.tracker.pressed_count()
        }
        fn has_pressed_inputs(&self) -> bool {
            self.tracker.has_pressed_inputs()
        }
        fn held_input_duration(&self) -> Option<Duration> {
            self.tracker.held_duration()
        }
        fn idle_held_duration(&self) -> Option<Duration> {
            self.tracker.idle_since_last_change()
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{DirectSystemInputWorker, WindowsInputInjector};
#[cfg(not(target_os = "windows"))]
pub use imp::StubInputInjector;
