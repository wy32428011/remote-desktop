use rd_core::{DisplayInfo, RdError, Result};

use crate::{
    map_normalized_to_virtual_desktop, DesktopRect, InputInjector, MouseBtn,
    PressedStateTracker, SystemShortcut,
};

#[cfg(target_os = "windows")]
mod imp {
    use super::*;
    use rd_platform_windows::dpi::{attach_active_input_desktop, ThreadDpiGuard};
    use std::mem::size_of;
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
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };

    pub struct WindowsInputInjector {
        tracker: PressedStateTracker,
        restricted: bool,
    }

    impl WindowsInputInjector {
        pub fn new() -> Self {
            Self {
                tracker: PressedStateTracker::default(),
                restricted: false,
            }
        }

        fn virtual_desktop_rect() -> DesktopRect {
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
            if inputs.is_empty() {
                return Ok(());
            }
            let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
            if sent > 0 {
                self.restricted = false;
                return Ok(());
            }
            attach_active_input_desktop();
            let retry = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
            if retry > 0 {
                self.restricted = false;
                return Ok(());
            }
            self.restricted = true;
            let err = unsafe { GetLastError() };
            Err(RdError::Input(format!(
                "SendInput 返回 0 (last_error={err:?})，前景窗口可能处于较高权限级别 (UIPI)"
            )))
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
        }
    }

    impl InputInjector for WindowsInputInjector {
        fn move_mouse_abs(
            &mut self,
            display: &DisplayInfo,
            x_norm: f32,
            y_norm: f32,
        ) -> Result<()> {
            let vdesk = Self::virtual_desktop_rect();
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
                let vdesk = Self::virtual_desktop_rect();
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
            self.send_raw_inputs(&inputs)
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
                SystemShortcut::LockScreen => unsafe {
                    let _ = LockWorkStation();
                },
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
