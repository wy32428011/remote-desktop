pub mod windows;

use rd_core::{DisplayInfo, DisplayRotation};
use rd_platform_windows::dpi::ThreadDpiGuard;
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseBtn {
    Left = 0,
    Right = 1,
    Middle = 2,
    X1 = 3,
    X2 = 4,
}

impl MouseBtn {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::Left),
            1 => Some(Self::Right),
            2 => Some(Self::Middle),
            3 => Some(Self::X1),
            4 => Some(Self::X2),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SystemShortcut {
    ShowDesktop = 0,
    TaskManager = 1,
    AltTab = 2,
    LockScreen = 3,
    CtrlAltDel = 4,
}

impl SystemShortcut {
    pub fn from_u32(v: u32) -> Option<Self> {
        match v {
            0 => Some(Self::ShowDesktop),
            1 => Some(Self::TaskManager),
            2 => Some(Self::AltTab),
            3 => Some(Self::LockScreen),
            4 => Some(Self::CtrlAltDel),
            _ => None,
        }
    }
}

/// Applies inverse display rotation per spec section 9.2 `(u_remote, v_remote) = inverse_display_rotation(u, v)`.
pub fn inverse_display_rotation(u: f32, v: f32, rotation: DisplayRotation) -> (f32, f32) {
    let uc = u.clamp(0.0, 1.0);
    let vc = v.clamp(0.0, 1.0);
    match rotation {
        DisplayRotation::Deg0 => (uc, vc),
        DisplayRotation::Deg90 => (vc, 1.0 - uc),
        DisplayRotation::Deg180 => (1.0 - uc, 1.0 - vc),
        DisplayRotation::Deg270 => (1.0 - vc, uc),
    }
}

/// Spec section 9.2 exact coordinate mapping onto Windows `MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK` [0, 65535].
pub fn map_normalized_to_virtual_desktop(
    x_norm: f32,
    y_norm: f32,
    display: &DisplayInfo,
    virtual_desktop: DesktopRect,
) -> (i32, i32) {
    let (u_remote, v_remote) = inverse_display_rotation(x_norm, y_norm, display.rotation);

    let abs_x = display.x as f64 + (u_remote as f64 * (display.width.saturating_sub(1)) as f64).round();
    let abs_y = display.y as f64 + (v_remote as f64 * (display.height.saturating_sub(1)) as f64).round();

    let vw = virtual_desktop.width.max(1) as f64;
    let vh = virtual_desktop.height.max(1) as f64;

    let vx = (((abs_x - virtual_desktop.x as f64 + 0.5) * 65536.0) / vw)
        .floor()
        .clamp(0.0, 65535.0) as i32;
    let vy = (((abs_y - virtual_desktop.y as f64 + 0.5) * 65536.0) / vh)
        .floor()
        .clamp(0.0, 65535.0) as i32;

    (vx, vy)
}

/// Spec section 9.1 click barrier & topology guard:
/// - Rejects stale `topology_epoch`
/// - Rejects unreliable motion older than the latest click barrier (`click_barrier_seq`)
/// - Tracks latest valid pointer sequence
#[derive(Debug, Default)]
pub struct InputOrderGuard {
    active_topology_epoch: u32,
    latest_motion_seq: u64,
    click_barrier_seq: u64,
}

impl InputOrderGuard {
    pub fn set_topology_epoch(&mut self, epoch: u32) {
        if epoch != self.active_topology_epoch {
            self.active_topology_epoch = epoch;
            self.latest_motion_seq = 0;
            self.click_barrier_seq = 0;
        }
    }

    pub fn allow_absolute_motion(&mut self, topology_epoch: u32, pointer_seq: u64) -> bool {
        if self.active_topology_epoch != 0 && topology_epoch != self.active_topology_epoch {
            return false;
        }
        if pointer_seq <= self.click_barrier_seq || pointer_seq <= self.latest_motion_seq {
            return false;
        }
        self.latest_motion_seq = pointer_seq;
        true
    }

    pub fn accept_reliable_click(&mut self, topology_epoch: u32, pointer_seq: u64) -> bool {
        if self.active_topology_epoch != 0 && topology_epoch != self.active_topology_epoch {
            return false;
        }
        if pointer_seq > self.click_barrier_seq {
            self.click_barrier_seq = pointer_seq;
        }
        true
    }
}

/// Tracks pressed keys and mouse buttons so disconnect, focus loss, or permission revocation
/// leaves zero stuck remote inputs.
#[derive(Debug, Default)]
pub struct PressedStateTracker {
    pub keys: HashSet<(u16, bool)>,
    pub mouse_buttons: HashSet<u8>,
}

impl PressedStateTracker {
    pub fn record_key(&mut self, scancode: u16, extended: bool, pressed: bool) {
        if pressed {
            self.keys.insert((scancode, extended));
        } else {
            self.keys.remove(&(scancode, extended));
        }
    }

    pub fn record_mouse(&mut self, button: MouseBtn, pressed: bool) {
        let id = button as u8;
        if pressed {
            self.mouse_buttons.insert(id);
        } else {
            self.mouse_buttons.remove(&id);
        }
    }

    pub fn pressed_count(&self) -> usize {
        self.keys.len() + self.mouse_buttons.len()
    }

    pub fn drain_all(&mut self) -> (Vec<(u16, bool)>, Vec<u8>) {
        let keys: Vec<_> = self.keys.drain().collect();
        let btns: Vec<_> = self.mouse_buttons.drain().collect();
        (keys, btns)
    }
}

pub trait InputInjector: Send {
    fn move_mouse_abs(&mut self, display: &DisplayInfo, x_norm: f32, y_norm: f32) -> rd_core::Result<()>;
    fn move_mouse_rel(&mut self, dx: i32, dy: i32) -> rd_core::Result<()>;
    fn mouse_button_at(
        &mut self,
        display: Option<&DisplayInfo>,
        coords: Option<(f32, f32)>,
        button: MouseBtn,
        pressed: bool,
    ) -> rd_core::Result<()>;
    fn mouse_wheel(&mut self, dx: i16, dy: i16) -> rd_core::Result<()>;
    fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> rd_core::Result<()>;
    fn inject_unicode_text(&mut self, text: &str) -> rd_core::Result<()>;
    fn release_all_inputs(&mut self) -> rd_core::Result<()>;
    fn send_shortcut(&mut self, kind: SystemShortcut) -> rd_core::Result<()>;
    fn is_restricted(&self) -> bool;
    fn active_pressed_count(&self) -> usize;
}

pub fn create_input_injector() -> Box<dyn InputInjector> {
    let _dpi = ThreadDpiGuard::enter_per_monitor_v2();
    #[cfg(target_os = "windows")]
    {
        Box::new(windows::WindowsInputInjector::new())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Box::new(windows::StubInputInjector::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_rotations_and_negative_coords_accurately() {
        let mut disp = DisplayInfo {
            id: "display-1".into(),
            numeric_id: 1,
            name: "Left".into(),
            adapter_name: "RTX".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: -1920,
            y: 0,
            rotation: DisplayRotation::Deg0,
            is_primary: false,
            scale_factor: 1.0,
        };
        let vdesk = DesktopRect {
            x: -1920,
            y: 0,
            width: 4480,
            height: 1440,
        };
        let (vx, vy) = map_normalized_to_virtual_desktop(0.0, 0.0, &disp, vdesk);
        assert!(vx <= 20 && vy <= 50);

        disp.rotation = DisplayRotation::Deg90;
        let (rx, ry) = inverse_display_rotation(0.2, 0.8, disp.rotation);
        assert!((rx - 0.8).abs() < 1e-5);
        assert!((ry - 0.8).abs() < 1e-5);
    }

    #[test]
    fn input_order_guard_enforces_click_barrier_and_topology_epoch() {
        let mut guard = InputOrderGuard::default();
        guard.set_topology_epoch(2);
        assert!(!guard.allow_absolute_motion(1, 10));
        assert!(guard.allow_absolute_motion(2, 10));
        assert!(guard.accept_reliable_click(2, 20));
        // Motion older than click barrier 20 must be dropped
        assert!(!guard.allow_absolute_motion(2, 15));
        assert!(guard.allow_absolute_motion(2, 21));
    }

    #[test]
    fn input_injector_lifecycle_starts_and_releases_cleanly() {
        let mut inj = create_input_injector();
        assert_eq!(inj.active_pressed_count(), 0);
        // Releasing with zero held inputs must succeed synchronously without injecting OS keys
        assert!(inj.release_all_inputs().is_ok());
        drop(inj);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_input_thread_desktop_grants_sendinput_without_access_denied() {
        // Zero-delta relative move does not move the cursor or press any button/key,
        // yet proves `attach_active_input_desktop()` grants `DESKTOP_JOURNALPLAYBACK`
        // so `SendInput` never fails with `WIN32_ERROR(5)` (ERROR_ACCESS_DENIED).
        let mut inj = create_input_injector();
        let res = inj.move_mouse_rel(0, 0);
        if let Err(err) = res {
            let msg = err.to_string();
            assert!(
                !msg.contains("WIN32_ERROR(5)") && !msg.contains("SendInput 返回 0"),
                "SendInput on rd-host-input thread must not fail with ERROR_ACCESS_DENIED (5): {msg}"
            );
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn direct_system_input_worker_and_cad_shortcut_mapping_work() {
        assert_eq!(SystemShortcut::from_u32(4), Some(SystemShortcut::CtrlAltDel));
        let worker = windows::DirectSystemInputWorker::start();
        let rect = worker.virtual_desktop();
        assert!(rect.width > 0 && rect.height > 0);
        assert!(worker
            .send_items(vec![
                rd_platform_windows::system_service::HelperInputItem::Mouse {
                    dx: 0,
                    dy: 0,
                    mouse_data: 0,
                    flags: 0x0001, // MOUSEEVENTF_MOVE
                },
            ])
            .is_ok());
        drop(worker);
    }
}
