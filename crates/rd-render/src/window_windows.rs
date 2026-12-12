//! Native Win32 Per-Monitor V2 DPI-aware high-refresh viewport window with `WM_INPUT` Raw Input,
//! UTF-16 `WM_CHAR` IME support, monotonic pointer sequencing, and event-driven `MsgWaitForMultipleObjectsEx`.

use anyhow::{anyhow, Context, Result};
use parking_lot::{Mutex, RwLock};
use rd_core::VideoCodec;
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, ClientToScreen, CreateSolidBrush, EndPaint, GetMonitorInfoW, MonitorFromPoint,
    MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
    PAINTSTRUCT,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::UI::HiDpi::{
    AdjustWindowRectExForDpi, GetDpiForMonitor, SetThreadDpiAwarenessContext,
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, MapVirtualKeyW, ReleaseCapture, SetCapture, SetFocus, MAPVK_VK_TO_VSC_EX,
    VK_CONTROL, VK_MENU, VK_PROCESSKEY,
};
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE,
    RAWINPUTHEADER, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AdjustWindowRectEx, ClipCursor, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GetClientRect, GetWindowLongPtrW, GetWindowLongW, GetWindowRect,
    LoadCursorW, MsgWaitForMultipleObjectsEx, PeekMessageW, PostMessageW, RegisterClassW,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowLongW, SetWindowPos, SetWindowTextW,
    ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, CW_USEDEFAULT, GWLP_USERDATA,
    GWL_EXSTYLE, GWL_STYLE, HWND_TOP, IDC_ARROW, MSG, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    SWP_FRAMECHANGED, SWP_NOOWNERZORDER, SWP_NOZORDER, SW_SHOW, WM_ACTIVATE, WM_CAPTURECHANGED,
    WM_CHAR, WM_CLOSE, WM_DESTROY, WM_ERASEBKGND, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDBLCLK, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_PAINT,
    WM_RBUTTONDBLCLK, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SIZE, WM_SYSKEYDOWN, WM_SYSKEYUP,
    WM_XBUTTONDBLCLK, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSW, WS_EX_APPWINDOW,
    WS_OVERLAPPEDWINDOW, WS_POPUP, WS_VISIBLE,
};

use crate::decoder_windows::MfHardwareDecoder;
use crate::renderer_d3d11::{
    compute_video_rect_with_logical, create_d3d11_video_device, D3D11ZeroCopyRenderer,
    VideoViewportRect,
};
use crate::{
    translate_win32_key_scancode, NativeDisplayFit, NativeFrameQueue, NativeViewportConfig,
    NativeViewportHandle, NativeViewportStats, RelMouseCoalescer, SharedViewportState,
    ViewportInputEvent,
};

const HID_USAGE_PAGE_GENERIC: u16 = 0x01;
const HID_USAGE_GENERIC_MOUSE: u16 = 0x02;
const XBUTTON1_ID: u16 = 0x0001;
const XBUTTON2_ID: u16 = 0x0002;
const WM_DPICHANGED_MSG: u32 = 0x02E0;

struct SendHandle(usize);
impl SendHandle {
    fn as_handle(&self) -> HANDLE {
        HANDLE(self.0 as *mut c_void)
    }
    fn as_hwnd(&self) -> HWND {
        HWND(self.0 as *mut c_void)
    }
}

struct WindowUserState {
    shared: Arc<SharedViewportState>,
    on_input: Arc<dyn Fn(ViewportInputEvent) + Send + Sync>,
    pointer_seq: AtomicU64,
    pending_high_surrogate: Mutex<Option<u16>>,
    client_size: Mutex<(u32, u32)>,
    video_rect: RwLock<VideoViewportRect>,
    last_norm_pos: Mutex<(f32, f32)>,
    pending_abs_norm: Mutex<Option<(f32, f32)>>,
    relative_mode: AtomicBool,
    fullscreen: AtomicBool,
    saved_window_rect: Mutex<RECT>,
    saved_style: Mutex<u32>,
    saved_ex_style: Mutex<u32>,
    pending_resize: Mutex<Option<(u32, u32)>>,
    needs_paint: AtomicBool,
    closed: AtomicBool,
    base_title: String,
    hwnd: HWND,
    last_abs_move_at: Mutex<Instant>,
    rel_coalescer: Mutex<RelMouseCoalescer>,
    captured_buttons: AtomicU32,
    has_active_remote_inputs: AtomicBool,
}

impl WindowUserState {
    fn is_ctrl_alt_down() -> bool {
        unsafe {
            (GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 & 0x8000) != 0
                && (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0
        }
    }

    fn is_alt_down() -> bool {
        unsafe { (GetAsyncKeyState(VK_MENU.0 as i32) as u16 & 0x8000) != 0 }
    }

    fn next_pointer_seq(&self) -> u64 {
        self.pointer_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn lparam_to_client_px(lparam: LPARAM) -> (f32, f32) {
        let x = (lparam.0 & 0xFFFF) as i16 as f32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
        (x, y)
    }

    /// Recomputes `video_rect` immediately whenever client size, fit mode, or logical display size
    /// changes so mouse mapping stays pixel-accurate without waiting for a new video frame or reconnect.
    fn sync_video_rect_now(&self) {
        let (cw, ch) = *self.client_size.lock();
        if cw == 0 || ch == 0 {
            return;
        }
        let fit = *self.shared.fit_mode.read();
        let (lw, lh) = *self.shared.logical_size.read();
        let (vw, vh) = {
            let st = self.shared.stats.read();
            if st.width > 0 && st.height > 0 {
                (st.width, st.height)
            } else {
                (lw.max(64), lh.max(64))
            }
        };
        *self.video_rect.write() =
            compute_video_rect_with_logical(cw, ch, vw, vh, lw, lh, fit);
    }

    fn client_lparam_to_norm_clamped(&self, lparam: LPARAM) -> (f32, f32) {
        let (x, y) = Self::lparam_to_client_px(lparam);
        let rect = *self.video_rect.read();
        let norm = rect.client_to_norm(x, y);
        *self.last_norm_pos.lock() = norm;
        norm
    }

    fn client_lparam_to_norm_checked(&self, lparam: LPARAM) -> Option<(f32, f32)> {
        let (x, y) = Self::lparam_to_client_px(lparam);
        let rect = *self.video_rect.read();
        let norm = rect.client_to_norm_checked(x, y)?;
        *self.last_norm_pos.lock() = norm;
        Some(norm)
    }

    fn release_all_on_focus_or_capture_loss(&self, reason: &str, force_emit: bool) {
        let prev_btns = self.captured_buttons.swap(0, Ordering::AcqRel);
        if prev_btns != 0 {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        *self.pending_high_surrogate.lock() = None;
        *self.pending_abs_norm.lock() = None;
        let was_rel = self.relative_mode.load(Ordering::Relaxed);
        if was_rel {
            self.set_relative_lock(false);
        }
        let had_inputs = self.has_active_remote_inputs.swap(false, Ordering::AcqRel);
        if !self.shared.view_only.load(Ordering::Relaxed)
            && (force_emit || had_inputs || prev_btns != 0 || was_rel)
        {
            (self.on_input)(ViewportInputEvent::ReleaseAllInputs(reason.to_string()));
        }
    }

    fn handle_capture_changed(&self, lparam: LPARAM) {
        if lparam.0 as *mut c_void == self.hwnd.0 {
            return;
        }
        let prev = self.captured_buttons.swap(0, Ordering::AcqRel);
        if prev != 0 && !self.shared.view_only.load(Ordering::Relaxed) {
            let (x_norm, y_norm) = *self.last_norm_pos.lock();
            let display_numeric_id = self.shared.display_numeric_id.load(Ordering::Relaxed);
            let topology_epoch = self.shared.topology_epoch.load(Ordering::Relaxed);
            for btn in 0..5u32 {
                if (prev & (1u32 << btn)) != 0 {
                    let pointer_seq = self.next_pointer_seq();
                    (self.on_input)(ViewportInputEvent::MouseButton {
                        button: btn,
                        pressed: false,
                        display_numeric_id,
                        x_norm,
                        y_norm,
                        pointer_seq,
                        topology_epoch,
                    });
                }
            }
        }
    }

    fn update_title_bar(&self, live_fps: Option<u32>) {
        let cas = *self.shared.cas_strength.read();
        let fit = match *self.shared.fit_mode.read() {
            NativeDisplayFit::Fit => "适应",
            NativeDisplayFit::Fill => "铺满",
            NativeDisplayFit::Actual1To1 => "1:1原画",
        };
        let lock_hint = if self.relative_mode.load(Ordering::Relaxed) {
            " | 鼠标锁定(RightCtrl释放)"
        } else {
            ""
        };
        let st_snap = self.shared.stats.read().clone();
        let effective_fps = live_fps.unwrap_or_else(|| st_snap.render_fps.round() as u32);
        let fps_tag = if st_snap.decoded_frames == 0 {
            " [等待首帧 · 0 FPS]".to_string()
        } else if effective_fps == 0 {
            format!(" [静态画面 · 已渲染{}帧]", st_snap.decoded_frames)
        } else {
            format!(" [{effective_fps} FPS]")
        };
        let badge = self.shared.path_badge.read().clone();
        let badge_tag = if badge.is_empty() {
            String::new()
        } else {
            format!(" [{badge}]")
        };
        let view_tag = if self.shared.view_only.load(Ordering::Relaxed) {
            " [只读]"
        } else {
            ""
        };
        let mode_tag = if st_snap.decoded_frames == 0 || st_snap.zero_copy_gpu {
            "D3D11零拷贝"
        } else {
            "D3D11软解回退"
        };
        let title = format!(
            "{} | {mode_tag}{badge_tag}{fps_tag} [{fit}] [CAS {:.0}%]{view_tag}{lock_hint} — Alt+Enter全屏 · Ctrl+Alt+S锐化 · Ctrl+Alt+1/2/3比例",
            self.base_title,
            cas * 100.0
        );
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = SetWindowTextW(self.hwnd, PCWSTR(wide.as_ptr()));
        }
    }

    fn toggle_fullscreen(&self) {
        let entering = !self.fullscreen.load(Ordering::Relaxed);
        unsafe {
            if entering {
                let mut rc = RECT::default();
                let _ = GetWindowRect(self.hwnd, &mut rc);
                *self.saved_window_rect.lock() = rc;
                *self.saved_style.lock() = GetWindowLongW(self.hwnd, GWL_STYLE) as u32;
                *self.saved_ex_style.lock() = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;

                let hmon = MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST);
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                    let mr = mi.rcMonitor;
                    SetWindowLongW(self.hwnd, GWL_STYLE, (WS_POPUP | WS_VISIBLE).0 as i32);
                    let _ = SetWindowPos(
                        self.hwnd,
                        Some(HWND_TOP),
                        mr.left,
                        mr.top,
                        mr.right - mr.left,
                        mr.bottom - mr.top,
                        SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
                    );
                    self.fullscreen.store(true, Ordering::Relaxed);
                }
            } else {
                let style = *self.saved_style.lock();
                let ex_style = *self.saved_ex_style.lock();
                let rc = *self.saved_window_rect.lock();
                SetWindowLongW(self.hwnd, GWL_STYLE, style as i32);
                SetWindowLongW(self.hwnd, GWL_EXSTYLE, ex_style as i32);
                let _ = SetWindowPos(
                    self.hwnd,
                    None,
                    rc.left,
                    rc.top,
                    (rc.right - rc.left).max(640),
                    (rc.bottom - rc.top).max(400),
                    SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER,
                );
                self.fullscreen.store(false, Ordering::Relaxed);
            }
        }
    }

    fn set_relative_lock(&self, locked: bool) {
        if !locked {
            self.flush_rel_mouse(true);
        }
        self.relative_mode.store(locked, Ordering::Relaxed);
        unsafe {
            if locked {
                let mut rc = RECT::default();
                if GetClientRect(self.hwnd, &mut rc).is_ok() {
                    let mut tl = POINT {
                        x: rc.left,
                        y: rc.top,
                    };
                    let mut br = POINT {
                        x: rc.right,
                        y: rc.bottom,
                    };
                    if ClientToScreen(self.hwnd, &mut tl).as_bool()
                        && ClientToScreen(self.hwnd, &mut br).as_bool()
                    {
                        let clip = RECT {
                            left: tl.x,
                            top: tl.y,
                            right: br.x,
                            bottom: br.y,
                        };
                        let _ = ClipCursor(Some(&clip));
                    }
                }
            } else {
                let _ = ClipCursor(None);
            }
        }
        self.update_title_bar(None);
    }

    fn handle_char(&self, wparam: WPARAM) {
        if self.shared.view_only.load(Ordering::Relaxed) {
            return;
        }
        let code = (wparam.0 & 0xFFFF) as u16;
        if (0xD800..=0xDBFF).contains(&code) {
            *self.pending_high_surrogate.lock() = Some(code);
            return;
        }
        if (0xDC00..=0xDFFF).contains(&code) {
            let hi = self.pending_high_surrogate.lock().take();
            if let Some(hi) = hi {
                let cp = 0x10000 + ((((hi - 0xD800) as u32) << 10) | ((code - 0xDC00) as u32));
                if let Some(ch) = char::from_u32(cp) {
                    (self.on_input)(ViewportInputEvent::UnicodeText(ch.to_string()));
                }
            }
            return;
        }
        *self.pending_high_surrogate.lock() = None;
        if let Some(ch) = char::from_u32(code as u32) {
            // Standard ASCII keys are delivered via low-latency scancode WM_KEYDOWN/WM_KEYUP;
            // non-ASCII characters (IME CJK / symbols) are delivered cleanly via KEYEVENTF_UNICODE.
            if !ch.is_control() && !ch.is_ascii() {
                (self.on_input)(ViewportInputEvent::UnicodeText(ch.to_string()));
            }
        }
    }

    fn handle_key_event(&self, wparam: WPARAM, lparam: LPARAM, pressed: bool) {
        let vk = (wparam.0 & 0xFFFF) as u32;
        if pressed && vk == VK_PROCESSKEY.0 as u32 {
            // Local IME is composing this keystroke; committed text arrives via WM_CHAR.
            return;
        }
        let lp = lparam.0 as usize;
        let raw_scancode = ((lp >> 16) & 0xFF) as u16;
        let raw_extended = ((lp >> 24) & 1) != 0;
        let mapped_ex = if raw_scancode == 0 {
            unsafe { MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX) as u16 }
        } else {
            0
        };
        let Some((scancode, extended)) =
            translate_win32_key_scancode(vk, raw_scancode, raw_extended, mapped_ex)
        else {
            return;
        };

        // Right Ctrl releases relative pointer lock
        if scancode == 0x1D
            && extended
            && pressed
            && self.relative_mode.load(Ordering::Relaxed)
        {
            self.set_relative_lock(false);
            self.has_active_remote_inputs.store(false, Ordering::Release);
            if !self.shared.view_only.load(Ordering::Relaxed) {
                (self.on_input)(ViewportInputEvent::ReleaseAllInputs(
                    "right_ctrl_unlock".into(),
                ));
            }
            return;
        }

        // Local window hotkeys (allowed in both interactive and view-only mode)
        if pressed && scancode == 0x1C && !extended && Self::is_alt_down() {
            self.toggle_fullscreen();
            self.sync_video_rect_now();
            self.has_active_remote_inputs.store(false, Ordering::Release);
            if !self.shared.view_only.load(Ordering::Relaxed) {
                (self.on_input)(ViewportInputEvent::ReleaseAllInputs("local_hotkey".into()));
            }
            return;
        }
        if pressed && Self::is_ctrl_alt_down() {
            let handled_local = match scancode {
                0x21 => {
                    self.toggle_fullscreen();
                    self.sync_video_rect_now();
                    true
                }
                0x1F => {
                    let cur = *self.shared.cas_strength.read();
                    let next = if cur < 0.1 {
                        0.35
                    } else if cur < 0.5 {
                        0.65
                    } else {
                        0.0
                    };
                    *self.shared.cas_strength.write() = next;
                    self.update_title_bar(None);
                    true
                }
                0x02 => {
                    *self.shared.fit_mode.write() = NativeDisplayFit::Fit;
                    self.sync_video_rect_now();
                    self.update_title_bar(None);
                    true
                }
                0x03 => {
                    *self.shared.fit_mode.write() = NativeDisplayFit::Fill;
                    self.sync_video_rect_now();
                    self.update_title_bar(None);
                    true
                }
                0x04 => {
                    *self.shared.fit_mode.write() = NativeDisplayFit::Actual1To1;
                    self.sync_video_rect_now();
                    self.update_title_bar(None);
                    true
                }
                0x26 => {
                    let next = !self.relative_mode.load(Ordering::Relaxed);
                    self.set_relative_lock(next);
                    true
                }
                0x10 => {
                    unsafe {
                        let _ = PostMessageW(Some(self.hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                    true
                }
                // Ctrl+Alt+End -> send remote Ctrl+Alt+Del (SAS), matching Windows RDP convention.
                0x4F if extended => {
                    self.has_active_remote_inputs.store(false, Ordering::Release);
                    if !self.shared.view_only.load(Ordering::Relaxed) {
                        (self.on_input)(ViewportInputEvent::ReleaseAllInputs("send_cad".into()));
                        (self.on_input)(ViewportInputEvent::SystemShortcut(4));
                    }
                    return;
                }
                _ => false,
            };
            if handled_local {
                self.has_active_remote_inputs.store(false, Ordering::Release);
                if !self.shared.view_only.load(Ordering::Relaxed) {
                    (self.on_input)(ViewportInputEvent::ReleaseAllInputs("local_hotkey".into()));
                }
                return;
            }
        }

        if self.shared.view_only.load(Ordering::Relaxed) {
            return;
        }
        if pressed {
            self.has_active_remote_inputs.store(true, Ordering::Release);
        }
        (self.on_input)(ViewportInputEvent::Key {
            scancode,
            extended,
            pressed,
        });
    }

    fn handle_mouse_button(&self, button: u32, pressed: bool, lparam: LPARAM) {
        self.flush_rel_mouse(true);
        self.flush_pending_abs_move();

        let bit = 1u32 << button.min(31);
        let (x_norm, y_norm) = if pressed {
            unsafe {
                let _ = SetFocus(Some(self.hwnd));
            }
            if self.relative_mode.load(Ordering::Relaxed) {
                *self.last_norm_pos.lock()
            } else {
                // Ignore clicks on Letterbox/Pillarbox black bars so they never misfire screen edges.
                let Some(norm) = self.client_lparam_to_norm_checked(lparam) else {
                    return;
                };
                norm
            }
        } else if self.relative_mode.load(Ordering::Relaxed) {
            *self.last_norm_pos.lock()
        } else {
            let was_captured = (self.captured_buttons.load(Ordering::Acquire) & bit) != 0;
            if was_captured {
                // Button was pressed inside video area: always deliver release (clamped if dragged outside).
                self.client_lparam_to_norm_clamped(lparam)
            } else {
                // Button press started outside video area: ignore outer release too.
                let Some(norm) = self.client_lparam_to_norm_checked(lparam) else {
                    return;
                };
                norm
            }
        };

        if pressed {
            let prev = self.captured_buttons.fetch_or(bit, Ordering::AcqRel);
            if prev == 0 {
                unsafe {
                    SetCapture(self.hwnd);
                }
            }
            self.has_active_remote_inputs.store(true, Ordering::Release);
        } else {
            let prev = self.captured_buttons.fetch_and(!bit, Ordering::AcqRel);
            if prev != 0 && (prev & !bit) == 0 {
                unsafe {
                    let _ = ReleaseCapture();
                }
            }
        }

        if self.shared.view_only.load(Ordering::Relaxed) {
            return;
        }
        let display_numeric_id = self.shared.display_numeric_id.load(Ordering::Relaxed);
        let topology_epoch = self.shared.topology_epoch.load(Ordering::Relaxed);
        let pointer_seq = self.next_pointer_seq();
        (self.on_input)(ViewportInputEvent::MouseButton {
            button,
            pressed,
            display_numeric_id,
            x_norm,
            y_norm,
            pointer_seq,
            topology_epoch,
        });
    }

    fn handle_mouse_wheel(&self, wparam: WPARAM, horizontal: bool) {
        if self.shared.view_only.load(Ordering::Relaxed) {
            return;
        }
        self.flush_rel_mouse(true);
        self.flush_pending_abs_move();
        let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
        if delta == 0 {
            return;
        }
        let (dx, dy) = if horizontal { (delta, 0) } else { (0, delta) };
        (self.on_input)(ViewportInputEvent::MouseWheel { dx, dy });
    }

    fn flush_rel_mouse(&self, force: bool) {
        if self.shared.view_only.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        let emitted = {
            let mut coalescer = self.rel_coalescer.lock();
            if force {
                coalescer.flush_force(now)
            } else {
                coalescer.flush_if_due(now)
            }
        };
        if let Some((dx, dy)) = emitted {
            (self.on_input)(ViewportInputEvent::MouseMoveRel { dx, dy });
        }
    }

    fn flush_pending_abs_move(&self) {
        if self.shared.view_only.load(Ordering::Relaxed)
            || self.relative_mode.load(Ordering::Relaxed)
        {
            *self.pending_abs_norm.lock() = None;
            return;
        }
        let Some((x_norm, y_norm)) = self.pending_abs_norm.lock().take() else {
            return;
        };
        *self.last_abs_move_at.lock() = Instant::now();
        let display_numeric_id = self.shared.display_numeric_id.load(Ordering::Relaxed);
        let topology_epoch = self.shared.topology_epoch.load(Ordering::Relaxed);
        let pointer_seq = self.next_pointer_seq();
        (self.on_input)(ViewportInputEvent::MouseMoveAbs {
            display_numeric_id,
            x_norm,
            y_norm,
            pointer_seq,
            topology_epoch,
        });
    }

    fn handle_raw_input(&self, lparam: LPARAM) {
        // Standard Win32 client messages handle absolute pointer, buttons, wheel, and keyboard
        // cleanly (including Precision Touchpads, IME, and without leaking titlebar clicks).
        // Raw Input is reserved strictly for high-frequency relative deltas in locked mouse mode.
        if self.shared.view_only.load(Ordering::Relaxed)
            || !self.relative_mode.load(Ordering::Relaxed)
        {
            return;
        }
        let hraw = HRAWINPUT(lparam.0 as *mut c_void);
        let mut size = 0u32;
        let hdr_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        unsafe {
            if GetRawInputData(hraw, RID_INPUT, None, &mut size, hdr_size) != 0 || size == 0 {
                return;
            }
        }
        let mut buf = vec![0u8; size as usize];
        let copied = unsafe {
            GetRawInputData(
                hraw,
                RID_INPUT,
                Some(buf.as_mut_ptr() as *mut c_void),
                &mut size,
                hdr_size,
            )
        };
        if copied == u32::MAX || (copied as usize) < std::mem::size_of::<RAWINPUTHEADER>() {
            return;
        }
        let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
        if raw.header.dwType == RIM_TYPEMOUSE.0 {
            let mouse = unsafe { raw.data.mouse };
            if mouse.lLastX != 0 || mouse.lLastY != 0 {
                let emitted =
                    self.rel_coalescer
                        .lock()
                        .push(mouse.lLastX, mouse.lLastY, Instant::now());
                if let Some((dx, dy)) = emitted {
                    (self.on_input)(ViewportInputEvent::MouseMoveRel { dx, dy });
                }
            }
        }
    }

    fn handle_mouse_move(&self, lparam: LPARAM) {
        if self.shared.view_only.load(Ordering::Relaxed)
            || self.relative_mode.load(Ordering::Relaxed)
        {
            return;
        }
        let dragging = self.captured_buttons.load(Ordering::Acquire) != 0;
        let (x_norm, y_norm) = if dragging {
            self.client_lparam_to_norm_clamped(lparam)
        } else {
            let Some(norm) = self.client_lparam_to_norm_checked(lparam) else {
                return;
            };
            norm
        };
        {
            let mut last = self.last_abs_move_at.lock();
            if last.elapsed() < Duration::from_millis(4) {
                *self.pending_abs_norm.lock() = Some((x_norm, y_norm));
                return;
            }
            *last = Instant::now();
        }
        *self.pending_abs_norm.lock() = None;

        let display_numeric_id = self.shared.display_numeric_id.load(Ordering::Relaxed);
        let topology_epoch = self.shared.topology_epoch.load(Ordering::Relaxed);
        let pointer_seq = self.next_pointer_seq();
        (self.on_input)(ViewportInputEvent::MouseMoveAbs {
            display_numeric_id,
            x_norm,
            y_norm,
            pointer_seq,
            topology_epoch,
        });
    }
}

unsafe extern "system" fn viewport_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WindowUserState;
    if !ptr.is_null() {
        let st = unsafe { &*ptr };
        match msg {
            WM_INPUT => {
                st.handle_raw_input(lparam);
                return LRESULT(0);
            }
            WM_KEYDOWN | WM_SYSKEYDOWN => {
                st.handle_key_event(wparam, lparam, true);
                return LRESULT(0);
            }
            WM_KEYUP | WM_SYSKEYUP => {
                st.handle_key_event(wparam, lparam, false);
                return LRESULT(0);
            }
            WM_CHAR => {
                st.handle_char(wparam);
                return LRESULT(0);
            }
            WM_MOUSEMOVE => {
                st.handle_mouse_move(lparam);
                return LRESULT(0);
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
                st.handle_mouse_button(0, true, lparam);
                return LRESULT(0);
            }
            WM_LBUTTONUP => {
                st.handle_mouse_button(0, false, lparam);
                return LRESULT(0);
            }
            WM_RBUTTONDOWN | WM_RBUTTONDBLCLK => {
                st.handle_mouse_button(1, true, lparam);
                return LRESULT(0);
            }
            WM_RBUTTONUP => {
                st.handle_mouse_button(1, false, lparam);
                return LRESULT(0);
            }
            WM_MBUTTONDOWN | WM_MBUTTONDBLCLK => {
                st.handle_mouse_button(2, true, lparam);
                return LRESULT(0);
            }
            WM_MBUTTONUP => {
                st.handle_mouse_button(2, false, lparam);
                return LRESULT(0);
            }
            WM_XBUTTONDOWN | WM_XBUTTONDBLCLK => {
                let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if xbtn == XBUTTON1_ID {
                    st.handle_mouse_button(3, true, lparam);
                } else if xbtn == XBUTTON2_ID {
                    st.handle_mouse_button(4, true, lparam);
                }
                return LRESULT(1);
            }
            WM_XBUTTONUP => {
                let xbtn = ((wparam.0 >> 16) & 0xFFFF) as u16;
                if xbtn == XBUTTON1_ID {
                    st.handle_mouse_button(3, false, lparam);
                } else if xbtn == XBUTTON2_ID {
                    st.handle_mouse_button(4, false, lparam);
                }
                return LRESULT(1);
            }
            WM_MOUSEWHEEL => {
                st.handle_mouse_wheel(wparam, false);
                return LRESULT(0);
            }
            WM_MOUSEHWHEEL => {
                st.handle_mouse_wheel(wparam, true);
                return LRESULT(0);
            }
            WM_CAPTURECHANGED => {
                st.handle_capture_changed(lparam);
                return LRESULT(0);
            }
            WM_ERASEBKGND => {
                // Suppress GDI solid brush erase over the D3D11 Flip-Discard SwapChain.
                return LRESULT(1);
            }
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                unsafe {
                    let _ = BeginPaint(hwnd, &mut ps);
                    let _ = EndPaint(hwnd, &ps);
                }
                st.needs_paint.store(true, Ordering::Relaxed);
                return LRESULT(0);
            }
            WM_DPICHANGED_MSG => {
                if lparam.0 != 0 {
                    let suggested = unsafe { &*(lparam.0 as *const RECT) };
                    unsafe {
                        let _ = SetWindowPos(
                            hwnd,
                            None,
                            suggested.left,
                            suggested.top,
                            (suggested.right - suggested.left).max(320),
                            (suggested.bottom - suggested.top).max(240),
                            SWP_NOZORDER | SWP_NOOWNERZORDER,
                        );
                    }
                }
                return LRESULT(0);
            }
            WM_SIZE => {
                let w = (lparam.0 & 0xFFFF) as u32;
                let h = ((lparam.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    *st.client_size.lock() = (w, h);
                    st.sync_video_rect_now();
                }
                if w >= 64 && h >= 64 {
                    *st.pending_resize.lock() = Some((w, h));
                }
                return LRESULT(0);
            }
            WM_KILLFOCUS => {
                st.release_all_on_focus_or_capture_loss("viewport_lost_focus", true);
                return LRESULT(0);
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) == 0 {
                    st.release_all_on_focus_or_capture_loss("viewport_deactivated", false);
                }
            }
            WM_CLOSE => {
                st.release_all_on_focus_or_capture_loss("viewport_closing", false);
                st.closed.store(true, Ordering::Relaxed);
                let _ = unsafe { DestroyWindow(hwnd) };
                return LRESULT(0);
            }
            WM_DESTROY => {
                st.closed.store(true, Ordering::Relaxed);
                return LRESULT(0);
            }
            WM_NCHITTEST => {
                let _ = POINT::default();
            }
            _ => {}
        }
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn register_raw_input(hwnd: HWND) {
    let devices = [RAWINPUTDEVICE {
        usUsagePage: HID_USAGE_PAGE_GENERIC,
        usUsage: HID_USAGE_GENERIC_MOUSE,
        dwFlags: windows::Win32::UI::Input::RAWINPUTDEVICE_FLAGS(0),
        hwndTarget: hwnd,
    }];
    unsafe {
        if let Err(err) = RegisterRawInputDevices(
            &devices,
            std::mem::size_of::<RAWINPUTDEVICE>() as u32,
        ) {
            warn!(error = %err, "RegisterRawInputDevices(mouse) failed");
        }
    }
}

pub(crate) fn spawn_native_viewport(
    cfg: NativeViewportConfig,
    on_input: Arc<dyn Fn(ViewportInputEvent) + Send + Sync>,
    on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
    on_closed: Arc<dyn Fn() + Send + Sync>,
) -> Result<NativeViewportHandle> {
    let wake_event = unsafe { CreateEventW(None, false, false, None) }
        .context("CreateEventW(native viewport wake) failed")?;
    let wake_handle = SendHandle(wake_event.0 as usize);

    let shared = Arc::new(SharedViewportState {
        queue: Mutex::new(NativeFrameQueue::new()),
        fit_mode: RwLock::new(cfg.fit_mode),
        cas_strength: RwLock::new(cfg.cas_sharpening.clamp(0.0, 1.0)),
        logical_size: RwLock::new((cfg.initial_width.max(64), cfg.initial_height.max(64))),
        display_numeric_id: AtomicU32::new(cfg.display_numeric_id),
        topology_epoch: AtomicU32::new(cfg.topology_epoch),
        view_only: AtomicBool::new(cfg.view_only),
        open: AtomicBool::new(true),
        stop_requested: AtomicBool::new(false),
        toggle_fullscreen_req: AtomicBool::new(cfg.borderless_fullscreen),
        focus_req: AtomicBool::new(false),
        path_badge: RwLock::new(String::new()),
        stats: RwLock::new(NativeViewportStats {
            active: true,
            renderer_name: "D3D11 Flip-Discard Waitable + CAS".into(),
            cas_strength: cfg.cas_sharpening,
            ..Default::default()
        }),
    });

    let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<usize>>(1);
    let shared_t = Arc::clone(&shared);
    let wake_raw = wake_handle.0;

    let join = std::thread::Builder::new()
        .name("rd-d3d11-viewport".into())
        .spawn(move || {
            unsafe {
                let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                let _ = timeBeginPeriod(1);
            }
            let run_res = run_viewport_thread(
                cfg,
                Arc::clone(&shared_t),
                SendHandle(wake_raw),
                on_input,
                on_request_keyframe,
                ready_tx,
            );
            if let Err(err) = run_res {
                warn!(error = %err, "native D3D11 viewport thread exited with error");
            }
            shared_t.open.store(false, Ordering::Relaxed);
            unsafe {
                let _ = timeEndPeriod(1);
                let _ = CloseHandle(SendHandle(wake_raw).as_handle());
            }
            (on_closed)();
        })?;

    let hwnd_raw = match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(raw)) => raw,
        Ok(Err(err)) => {
            shared.open.store(false, Ordering::Relaxed);
            let _ = join.join();
            return Err(err);
        }
        Err(_) => {
            shared.open.store(false, Ordering::Relaxed);
            return Err(anyhow!("native D3D11 viewport initialization timed out"));
        }
    };

    let shared_w = Arc::clone(&shared);
    let wake_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        if shared_w.open.load(Ordering::Relaxed) {
            unsafe {
                let _ = SetEvent(SendHandle(wake_raw).as_handle());
            }
        }
    });

    let close_fn: Arc<dyn Fn() + Send + Sync> = Arc::new(move || unsafe {
        let _ = PostMessageW(
            Some(SendHandle(hwnd_raw).as_hwnd()),
            WM_CLOSE,
            WPARAM(0),
            LPARAM(0),
        );
        let _ = SetEvent(SendHandle(wake_raw).as_handle());
    });

    Ok(NativeViewportHandle {
        state: shared,
        wake_fn,
        close_fn,
        thread: Mutex::new(Some(join)),
    })
}

fn codec_label(codec: VideoCodec) -> String {
    match codec {
        VideoCodec::H264 => "H.264 / AVC".into(),
        VideoCodec::Hevc => "H.265 / HEVC".into(),
        VideoCodec::Av1 => "AV1".into(),
    }
}

fn run_viewport_thread(
    cfg: NativeViewportConfig,
    shared: Arc<SharedViewportState>,
    wake: SendHandle,
    on_input: Arc<dyn Fn(ViewportInputEvent) + Send + Sync>,
    on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
    ready_tx: std_mpsc::SyncSender<Result<usize>>,
) -> Result<()> {
    let hmod = unsafe { GetModuleHandleW(None)? };
    let hinst = HINSTANCE(hmod.0);
    let class_name = w!("RdNativeD3D11ViewportClass");

    let wc = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(viewport_wndproc),
        hInstance: hinst,
        hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
        hbrBackground: unsafe { CreateSolidBrush(windows::Win32::Foundation::COLORREF(0x0010_0A06)) },
        lpszClassName: class_name,
        ..Default::default()
    };
    unsafe {
        let _ = RegisterClassW(&wc);
    }

    let title_w: Vec<u16> = cfg
        .title
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();

    // Compute exact outer window bounds for the desired client resolution so 1920x1080 on a 2K/4K
    // local monitor opens at pixel-exact 1:1 without ~0.96x titlebar-induced bilinear blur!
    let style = WS_OVERLAPPEDWINDOW | WS_VISIBLE;
    let ex_style = WS_EX_APPWINDOW;
    let desired_cw = cfg.initial_width.clamp(640, 3840) as i32;
    let desired_ch = cfg.initial_height.clamp(400, 2160) as i32;
    let mut adj = RECT {
        left: 0,
        top: 0,
        right: desired_cw,
        bottom: desired_ch,
    };
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let _ = GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        if AdjustWindowRectExForDpi(&mut adj, style, false, ex_style, dpi_x.max(96)).is_err() {
            let _ = AdjustWindowRectEx(&mut adj, style, false, ex_style);
        }
    }
    let frame_w = (adj.right - adj.left) - desired_cw;
    let frame_h = (adj.bottom - adj.top) - desired_ch;
    let mut win_w = adj.right - adj.left;
    let mut win_h = adj.bottom - adj.top;
    let mut win_x = CW_USEDEFAULT;
    let mut win_y = CW_USEDEFAULT;

    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let work_w = (mi.rcWork.right - mi.rcWork.left).max(640);
            let work_h = (mi.rcWork.bottom - mi.rcWork.top).max(400);
            if win_w > work_w || win_h > work_h {
                // Fit client area cleanly inside local work area while preserving video aspect ratio
                let avail_cw = (work_w - frame_w).max(640) as f64;
                let avail_ch = (work_h - frame_h).max(400) as f64;
                let scale = (avail_cw / desired_cw as f64).min(avail_ch / desired_ch as f64).min(1.0);
                let fit_cw = (desired_cw as f64 * scale).floor() as i32;
                let fit_ch = (desired_ch as f64 * scale).floor() as i32;
                win_w = (fit_cw + frame_w).min(work_w);
                win_h = (fit_ch + frame_h).min(work_h);
            }
            win_x = mi.rcWork.left + ((work_w - win_w) / 2).max(0);
            win_y = mi.rcWork.top + ((work_h - win_h) / 2).max(0);
        }
    }

    let hwnd = match unsafe {
        CreateWindowExW(
            ex_style,
            class_name,
            PCWSTR(title_w.as_ptr()),
            style,
            win_x,
            win_y,
            win_w,
            win_h,
            None,
            None,
            Some(hinst),
            None,
        )
    } {
        Ok(h) => h,
        Err(err) => {
            let e = anyhow!("CreateWindowExW failed: {err}");
            let _ = ready_tx.send(Err(anyhow!("{e}")));
            return Err(e);
        }
    };

    let (device, context) = match create_d3d11_video_device() {
        Ok(pair) => pair,
        Err(err) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready_tx.send(Err(anyhow!("{err}")));
            return Err(err);
        }
    };

    let mut client_rc = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut client_rc);
    }
    let init_cw = (client_rc.right - client_rc.left).max(64) as u32;
    let init_ch = (client_rc.bottom - client_rc.top).max(64) as u32;

    let mut renderer = match D3D11ZeroCopyRenderer::new(
        device.clone(),
        context.clone(),
        hwnd,
        init_cw,
        init_ch,
    ) {
        Ok(r) => r,
        Err(err) => {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            let _ = ready_tx.send(Err(anyhow!("{err}")));
            return Err(err);
        }
    };

    let user_state = Box::new(WindowUserState {
        shared: Arc::clone(&shared),
        on_input,
        pointer_seq: AtomicU64::new(0),
        pending_high_surrogate: Mutex::new(None),
        client_size: Mutex::new((init_cw, init_ch)),
        video_rect: RwLock::new(renderer.last_video_rect()),
        last_norm_pos: Mutex::new((0.5, 0.5)),
        pending_abs_norm: Mutex::new(None),
        relative_mode: AtomicBool::new(false),
        fullscreen: AtomicBool::new(false),
        saved_window_rect: Mutex::new(RECT::default()),
        saved_style: Mutex::new(0),
        saved_ex_style: Mutex::new(0),
        pending_resize: Mutex::new(None),
        needs_paint: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        base_title: cfg.title.clone(),
        hwnd,
        last_abs_move_at: Mutex::new(Instant::now() - Duration::from_secs(1)),
        rel_coalescer: Mutex::new(RelMouseCoalescer::new(Duration::from_millis(8))),
        captured_buttons: AtomicU32::new(0),
        has_active_remote_inputs: AtomicBool::new(false),
    });
    let user_ptr = Box::into_raw(user_state);
    unsafe {
        (*user_ptr).sync_video_rect_now();
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, user_ptr as isize);
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    register_raw_input(hwnd);
    unsafe {
        (*user_ptr).update_title_bar(None);
    }

    {
        let mut st = shared.stats.write();
        st.renderer_name = renderer.renderer_name().to_string();
    }

    let _ = ready_tx.send(Ok(hwnd.0 as usize));
    (on_request_keyframe)();
    info!(width = init_cw, height = init_ch, "native D3D11 viewport window live");

    let mut decoder: Option<MfHardwareDecoder> = None;
    let mut last_config_id: Option<u32> = None;
    let mut last_nv12: Option<(windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, u32, u32, bool)> = None;
    let mut last_fit = *shared.fit_mode.read();
    let mut last_cas = *shared.cas_strength.read();
    let mut last_logical = *shared.logical_size.read();
    let mut last_badge = shared.path_badge.read().clone();
    let mut last_view_only = shared.view_only.load(Ordering::Relaxed);
    let mut fps_times: VecDeque<Instant> = VecDeque::with_capacity(160);
    let mut decoded_total = 0u64;
    let mut decoded_for_config = 0u64;
    let mut last_title_fps: Option<u32> = None;
    let mut last_title_decoded: u64 = u64::MAX;
    let mut last_title_update = Instant::now() - Duration::from_secs(1);
    let mut last_prime_kf_at = Instant::now() - Duration::from_secs(2);
    let mut prime_kf_attempts: u32 = 0;
    let mut consecutive_idr_decode_errors: u32 = 0;
    let mut force_sw_decoder = false;

    loop {
        let mut msg = MSG::default();
        while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() } {
            unsafe {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let user = unsafe { &*user_ptr };
        if user.closed.load(Ordering::Relaxed) || shared.stop_requested.load(Ordering::Relaxed) {
            break;
        }
        user.flush_rel_mouse(false);
        user.flush_pending_abs_move();

        if shared.toggle_fullscreen_req.swap(false, Ordering::Relaxed) {
            user.toggle_fullscreen();
            user.sync_video_rect_now();
        }
        if shared.focus_req.swap(false, Ordering::Relaxed) {
            unsafe {
                let _ = SetForegroundWindow(hwnd);
                let _ = SetFocus(Some(hwnd));
            }
        }

        let cur_fit = *shared.fit_mode.read();
        let cur_cas = *shared.cas_strength.read();
        let cur_logical = *shared.logical_size.read();
        let mut need_redraw = user.needs_paint.swap(false, Ordering::Relaxed);
        if let Some((rw, rh)) = user.pending_resize.lock().take() {
            if let Err(err) = renderer.resize(rw, rh) {
                warn!(error = %err, "D3D11 resize failed");
            } else {
                *user.client_size.lock() = (rw, rh);
                user.sync_video_rect_now();
                need_redraw = true;
            }
        }

        if cur_fit != last_fit
            || (cur_cas - last_cas).abs() > 0.001
            || cur_logical != last_logical
        {
            last_fit = cur_fit;
            last_cas = cur_cas;
            last_logical = cur_logical;
            user.sync_video_rect_now();
            need_redraw = true;
        }

        // Decode all currently queued frames in a burst, then render & present ONLY the latest frame
        // so bursty network arrivals never pay per-frame Present/Waitable latency.
        let mut latest_decoded: Option<(
            crate::decoder_windows::DecodedGpuFrame,
            VideoCodec,
            bool,
            f32,
        )> = None;

        while let Some(pkt) = shared.queue.lock().pop() {
            let fw = pkt.width.max(64);
            let fh = pkt.height.max(64);
            let codec = pkt.codec;
            let full_range = pkt.full_range;

            let config_changed = last_config_id != Some(pkt.config_id);
            let need_recreate = match &decoder {
                None => true,
                Some(dec) => dec.codec() != codec || (force_sw_decoder && dec.is_d3d11va()),
            };
            if need_recreate {
                let created = if force_sw_decoder {
                    MfHardwareDecoder::new_software(device.clone(), context.clone(), codec, fw, fh)
                } else {
                    MfHardwareDecoder::new(device.clone(), context.clone(), codec, fw, fh)
                };
                decoder = match created {
                    Ok(d) => {
                        let mut st = shared.stats.write();
                        st.decoder_name = d.decoder_name().to_string();
                        st.codec = codec_label(codec);
                        st.width = pkt.width;
                        st.height = pkt.height;
                        st.zero_copy_gpu = d.is_d3d11va();
                        last_config_id = Some(pkt.config_id);
                        decoded_for_config = 0;
                        prime_kf_attempts = 0;
                        consecutive_idr_decode_errors = 0;
                        Some(d)
                    }
                    Err(err) => {
                        warn!(?codec, force_sw_decoder, error = %err, "failed to create native MF decoder");
                        None
                    }
                };
            } else if config_changed {
                if let Some(dec) = decoder.as_mut() {
                    dec.flush();
                }
                last_config_id = Some(pkt.config_id);
                decoded_for_config = 0;
                prime_kf_attempts = 0;
            }

            if let Some(dec) = decoder.as_mut() {
                let t_dec = Instant::now();
                let dec_res = dec.decode(&pkt.payload, pkt.width, pkt.height);
                let decode_ms = t_dec.elapsed().as_secs_f32() * 1000.0;

                match dec_res {
                    Ok(Some(df)) => {
                        consecutive_idr_decode_errors = 0;
                        prime_kf_attempts = 0;
                        decoded_for_config += 1;
                        decoded_total += 1;
                        latest_decoded = Some((df, codec, full_range, decode_ms));
                    }
                    Ok(None) => {
                        // Some decoders buffer 1-2 initial frames after start or config_id flush.
                        // Track per-config decoded frames so resolution changes at low FPS never stall.
                        if decoded_for_config == 0
                            && prime_kf_attempts < 4
                            && last_prime_kf_at.elapsed() >= Duration::from_millis(1200)
                        {
                            last_prime_kf_at = Instant::now();
                            prime_kf_attempts += 1;
                            (on_request_keyframe)();
                        }
                    }
                    Err(err) => {
                        // Clear queued P-frames & arm waiting_for_idr immediately so stale P-frames
                        // are never fed into the freshly-flushed decoder before the recovery IDR arrives.
                        shared.queue.lock().clear_for_new_config();
                        if pkt.is_keyframe {
                            consecutive_idr_decode_errors =
                                consecutive_idr_decode_errors.saturating_add(1);
                        }
                        warn!(
                            error = %err,
                            is_keyframe = pkt.is_keyframe,
                            consecutive_idr_decode_errors,
                            is_d3d11va = dec.is_d3d11va(),
                            "MF decoder error; cleared queue, flushed decoder, and requesting IDR"
                        );
                        if pkt.is_keyframe
                            && consecutive_idr_decode_errors >= 3
                            && dec.is_d3d11va()
                            && !force_sw_decoder
                        {
                            warn!("D3D11VA hardware decoder repeatedly failed on IDR frames; falling back to software MF decoder");
                            force_sw_decoder = true;
                            decoder = None;
                        } else {
                            dec.flush();
                        }
                        if last_prime_kf_at.elapsed() >= Duration::from_millis(800) {
                            last_prime_kf_at = Instant::now();
                            (on_request_keyframe)();
                        }
                        break;
                    }
                }
            }
        }

        if let Some((df, codec, full_range, decode_ms)) = latest_decoded {
            let (logical_w, logical_h) = {
                let mut lsz = shared.logical_size.write();
                let (lw, lh) = *lsz;
                let video_aspect = (df.width.max(1) as f32) / (df.height.max(1) as f32);
                let logical_aspect = (lw.max(1) as f32) / (lh.max(1) as f32);
                let aspect_diff = ((video_aspect / logical_aspect) - 1.0).abs();
                if aspect_diff > 0.08 || (df.width > lw || df.height > lh) {
                    *lsz = (df.width, df.height);
                }
                *lsz
            };
            last_logical = (logical_w, logical_h);

            let t_ren = Instant::now();
            let render_res = renderer.render_and_present_with_logical(
                &df.nv12_texture,
                df.width,
                df.height,
                logical_w,
                logical_h,
                cur_fit,
                cur_cas,
                full_range,
            );
            let render_ms = t_ren.elapsed().as_secs_f32() * 1000.0;

            if let Err(err) = render_res {
                warn!(error = %err, "D3D11 render_and_present failed");
            } else {
                *user.video_rect.write() = renderer.last_video_rect();
                last_nv12 = Some((df.nv12_texture, df.width, df.height, full_range));
                need_redraw = false;

                let now = Instant::now();
                fps_times.push_back(now);
                while fps_times
                    .front()
                    .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(1))
                {
                    fps_times.pop_front();
                }

                let mut st = shared.stats.write();
                st.decoded_frames = decoded_total;
                st.render_fps = fps_times.len() as f32;
                st.decode_ms = decode_ms;
                st.render_ms = render_ms;
                st.zero_copy_gpu = df.zero_copy_gpu;
                st.codec = codec_label(codec);
                st.width = df.width;
                st.height = df.height;
            }
        }

        if need_redraw {
            if let Some((tex, vw, vh, full_range)) = &last_nv12 {
                let (logical_w, logical_h) = *shared.logical_size.read();
                if renderer
                    .render_and_present_with_logical(
                        tex,
                        *vw,
                        *vh,
                        logical_w,
                        logical_h,
                        cur_fit,
                        cur_cas,
                        *full_range,
                    )
                    .is_ok()
                {
                    *user.video_rect.write() = renderer.last_video_rect();
                }
            }
        }

        // Guaranteed IDR retry watchdog: if no frame has decoded yet for the current config OR
        // the bounded render queue dropped a P-frame and is waiting for a fresh IDR, keep re-requesting
        // an IDR with bounded backoff (700ms -> 1200ms -> 2000ms) until a clean keyframe decodes.
        let awaiting_render_idr = decoded_for_config == 0 || shared.queue.lock().needs_idr();
        if awaiting_render_idr {
            let retry_interval = match prime_kf_attempts {
                0 => Duration::from_millis(700),
                1 => Duration::from_millis(1200),
                _ => Duration::from_millis(2000),
            };
            if last_prime_kf_at.elapsed() >= retry_interval {
                last_prime_kf_at = Instant::now();
                prime_kf_attempts = prime_kf_attempts.saturating_add(1);
                (on_request_keyframe)();
            }
        }

        let now_tick = Instant::now();
        let prev_fps_len = fps_times.len();
        while fps_times
            .front()
            .is_some_and(|t| now_tick.duration_since(*t) > Duration::from_secs(1))
        {
            fps_times.pop_front();
        }
        let cur_fps = fps_times.len() as u32;
        if fps_times.len() != prev_fps_len {
            shared.stats.write().render_fps = cur_fps as f32;
        }
        let cur_badge = shared.path_badge.read().clone();
        let cur_view_only = shared.view_only.load(Ordering::Relaxed);
        let decoded_changed = (decoded_total == 0) != (last_title_decoded == 0)
            || (cur_fps == 0 && decoded_total != last_title_decoded);
        if (last_title_update.elapsed() >= Duration::from_millis(500)
            && (last_title_fps != Some(cur_fps) || decoded_changed))
            || cur_badge != last_badge
            || cur_view_only != last_view_only
        {
            last_title_update = now_tick;
            last_title_fps = Some(cur_fps);
            last_title_decoded = decoded_total;
            last_badge = cur_badge;
            last_view_only = cur_view_only;
            user.update_title_bar(Some(cur_fps));
        }

        let handles = [wake.as_handle()];
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(
                Some(&handles),
                16,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
        }
    }

    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = ClipCursor(None);
        if !(*user_ptr).closed.load(Ordering::Relaxed) {
            let _ = DestroyWindow(hwnd);
        }
        drop(Box::from_raw(user_ptr));
    }
    info!(decoded_total, "native D3D11 viewport window closed");
    Ok(())
}
