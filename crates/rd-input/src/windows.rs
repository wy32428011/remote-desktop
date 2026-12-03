use rd_core::{DisplayInfo, RdError, Result};

use crate::{
    map_normalized_to_virtual_desktop, DesktopRect, InputInjector, MouseBtn,
    PressedStateTracker, SystemShortcut,
};

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use rd_platform_windows::dpi::{attach_active_input_desktop, ThreadDpiGuard};
    use rd_platform_windows::sysinfo::check_foreground_uipi_blocked;
    use std::mem::size_of;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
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
        Shutdown,
    }

    // SAFETY: `INPUT` is a plain POD Win32 struct containing integer coordinates/scancodes/flags.
    unsafe impl Send for InputWorkerCmd {}

    pub struct WindowsInputInjector {
        tracker: PressedStateTracker,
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
                restricted: false,
                tx: worker.as_ref().map(|_| tx),
                worker,
            }
        }

        fn worker_loop(rx: mpsc::Receiver<InputWorkerCmd>) {
            let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
            attach_active_input_desktop();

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
                        let res = Self::exec_send_inputs(
                            &inputs,
                            check_uipi,
                            &mut last_fg_hwnd,
                            &mut last_uipi_check,
                            &mut cached_uipi_reason,
                        );
                        let _ = reply.send(res);
                    }
                    InputWorkerCmd::VirtualDesktop { reply } => {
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
                    InputWorkerCmd::LockWorkstation { reply } => {
                        let res = unsafe { LockWorkStation() }
                            .map_err(|e| RdError::Input(format!("LockWorkStation 失败: {e}")));
                        let _ = reply.send(res);
                    }
                    InputWorkerCmd::Shutdown => break,
                }
            }
        }

        fn exec_send_inputs(
            inputs: &[INPUT],
            check_uipi: bool,
            last_fg_hwnd: &mut isize,
            last_uipi_check: &mut Instant,
            cached_uipi_reason: &mut Option<String>,
        ) -> Result<()> {
            if inputs.is_empty() {
                return Ok(());
            }

            if check_uipi {
                let fg = unsafe { GetForegroundWindow() }.0 as isize;
                if fg != *last_fg_hwnd || last_uipi_check.elapsed() >= Duration::from_millis(500) {
                    *last_fg_hwnd = fg;
                    *last_uipi_check = Instant::now();
                    *cached_uipi_reason = check_foreground_uipi_blocked();
                }
            }

            let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
            if sent > 0 {
                if check_uipi {
                    if let Some(reason) = cached_uipi_reason.as_ref() {
                        return Err(RdError::Input(reason.clone()));
                    }
                }
                return Ok(());
            }

            // Retry once after re-attaching the dedicated OS input thread to the active input desktop
            attach_active_input_desktop();
            let retry = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
            if retry > 0 {
                if check_uipi {
                    if let Some(reason) = cached_uipi_reason.as_ref() {
                        return Err(RdError::Input(reason.clone()));
                    }
                }
                return Ok(());
            }

            if let Some(reason) = check_foreground_uipi_blocked() {
                *cached_uipi_reason = Some(reason.clone());
                return Err(RdError::Input(reason));
            }
            let err = unsafe { GetLastError() };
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

        fn virtual_desktop_rect(&self) -> DesktopRect {
            if let Some(tx) = &self.tx {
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
                let mut fg = 0isize;
                let mut ts = Instant::now() - Duration::from_secs(5);
                let mut cached = None;
                Self::exec_send_inputs(inputs, check_uipi, &mut fg, &mut ts, &mut cached)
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
            let vdesk = self.virtual_desktop_rect();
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
                let vdesk = self.virtual_desktop_rect();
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
            self.tracker.record_key(scancode, extended, pressed);
            self.send_raw_inputs(&[Self::make_key_scancode_input(scancode, extended, pressed)])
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
            let (keys, btns) = self.tracker.drain_all();
            let mut inputs = Vec::with_capacity(keys.len() + btns.len());
            for (scancode, extended) in keys {
                inputs.push(Self::make_key_scancode_input(scancode, extended, false));
            }
            for btn_id in btns {
                let (flags, data) = match btn_id {
                    0 => (MOUSEEVENTF_LEFTUP.0, 0),
                    1 => (MOUSEEVENTF_RIGHTUP.0, 0),
                    2 => (MOUSEEVENTF_MIDDLEUP.0, 0),
                    3 => (MOUSEEVENTF_XUP.0, 1),
                    4 => (MOUSEEVENTF_XUP.0, 2),
                    _ => continue,
                };
                inputs.push(Self::make_mouse_input(0, 0, data, flags));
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
            }
            Ok(())
        }

        fn is_restricted(&self) -> bool {
            self.restricted
        }

        fn active_pressed_count(&self) -> usize {
            self.tracker.pressed_count()
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use super::*;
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
    }
}

#[cfg(target_os = "windows")]
pub use imp::WindowsInputInjector;
#[cfg(not(target_os = "windows"))]
pub use imp::StubInputInjector;
