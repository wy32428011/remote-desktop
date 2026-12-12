pub mod windows;

use rd_core::{DisplayInfo, DisplayRotation};
use rd_platform_windows::dpi::ThreadDpiGuard;
use std::collections::HashSet;
use std::time::{Duration, Instant};

pub const DEFAULT_VDESK_CACHE_TTL: Duration = Duration::from_secs(2);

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

/// Caches the host virtual desktop bounding rectangle keyed by `topology_epoch` + short TTL,
/// eliminating per-MouseMove synchronous Win32 / SYSTEM helper IPC round-trips.
#[derive(Debug, Clone)]
pub struct VirtualDesktopCache {
    cached_rect: Option<DesktopRect>,
    topology_epoch: u32,
    cached_at: Option<Instant>,
    ttl: Duration,
}

impl Default for VirtualDesktopCache {
    fn default() -> Self {
        Self::new(DEFAULT_VDESK_CACHE_TTL)
    }
}

impl VirtualDesktopCache {
    pub fn new(ttl: Duration) -> Self {
        Self {
            cached_rect: None,
            topology_epoch: 0,
            cached_at: None,
            ttl,
        }
    }

    pub fn topology_epoch(&self) -> u32 {
        self.topology_epoch
    }

    /// Updates the display topology epoch and invalidates the cached rect whenever the epoch changes.
    pub fn set_topology_epoch(&mut self, epoch: u32) {
        if epoch != self.topology_epoch {
            self.topology_epoch = epoch;
            self.invalidate();
        }
    }

    pub fn invalidate(&mut self) {
        self.cached_rect = None;
        self.cached_at = None;
    }

    pub fn is_valid_at(&self, now: Instant) -> bool {
        let Some(rect) = self.cached_rect else {
            return false;
        };
        if rect.width <= 0 || rect.height <= 0 {
            return false;
        }
        self.cached_at
            .is_some_and(|at| now.saturating_duration_since(at) < self.ttl)
    }

    fn display_fits_rect(display: &DisplayInfo, rect: DesktopRect) -> bool {
        let disp_right = display.x.saturating_add(display.width as i32);
        let disp_bottom = display.y.saturating_add(display.height as i32);
        let rect_right = rect.x.saturating_add(rect.width);
        let rect_bottom = rect.y.saturating_add(rect.height);
        display.x >= rect.x
            && display.y >= rect.y
            && disp_right <= rect_right
            && disp_bottom <= rect_bottom
    }

    pub fn get_or_refresh<F>(&mut self, display: Option<&DisplayInfo>, fetch: F) -> DesktopRect
    where
        F: FnOnce() -> DesktopRect,
    {
        self.get_or_refresh_at(Instant::now(), display, fetch)
    }

    pub fn get_or_refresh_at<F>(
        &mut self,
        now: Instant,
        display: Option<&DisplayInfo>,
        fetch: F,
    ) -> DesktopRect
    where
        F: FnOnce() -> DesktopRect,
    {
        if self.is_valid_at(now) {
            if let Some(rect) = self.cached_rect {
                let fits = display.is_none_or(|d| Self::display_fits_rect(d, rect));
                if fits {
                    return rect;
                }
            }
        }
        let fresh = fetch();
        if fresh.width > 0 && fresh.height > 0 {
            self.cached_rect = Some(fresh);
            self.cached_at = Some(now);
        }
        fresh
    }
}

/// Normalizes a PC/AT Set 1 scancode and extended (`E0`) flag into `(1-byte scancode, extended)`.
/// - `0xE0xx` prefixes automatically set `extended = true` and strip the `0xE000` high byte.
/// - `0xE1xx` prefixes (e.g. `Pause/Break`) strip the `0xE100` high byte without setting `E0` extended.
pub fn normalize_scancode(scancode: u16, extended: bool) -> (u16, bool) {
    let hi = scancode & 0xFF00;
    if hi == 0xE000 {
        (scancode & 0x00FF, true)
    } else if hi == 0xE100 {
        (scancode & 0x00FF, false)
    } else {
        (scancode, extended)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PressedInputItem {
    Key { scancode: u16, extended: bool },
    Mouse(MouseBtn),
}

/// Tracks pressed keys and mouse buttons — along with exact press order and hold timestamps —
/// so disconnect, focus loss, permission revocation, or weak-network stall watchdogs release
/// every held input cleanly in strict reverse (LIFO) order without stuck modifiers or mouse buttons.
#[derive(Debug, Default)]
pub struct PressedStateTracker {
    pub keys: HashSet<(u16, bool)>,
    pub mouse_buttons: HashSet<u8>,
    press_order: Vec<PressedInputItem>,
    first_pressed_at: Option<Instant>,
    last_change_at: Option<Instant>,
}

impl PressedStateTracker {
    pub fn record_key(&mut self, scancode: u16, extended: bool, pressed: bool) {
        self.record_key_at(scancode, extended, pressed, Instant::now());
    }

    pub fn record_key_at(&mut self, scancode: u16, extended: bool, pressed: bool, now: Instant) {
        let (sc, ext) = normalize_scancode(scancode, extended);
        if sc == 0 {
            return;
        }
        if pressed {
            if self.keys.insert((sc, ext)) {
                self.press_order.push(PressedInputItem::Key {
                    scancode: sc,
                    extended: ext,
                });
            }
            if self.first_pressed_at.is_none() {
                self.first_pressed_at = Some(now);
            }
            self.last_change_at = Some(now);
        } else {
            let removed_exact = self.keys.remove(&(sc, ext));
            let removed_alt = if !removed_exact {
                self.keys.remove(&(sc, !ext))
            } else {
                false
            };
            if removed_exact {
                self.press_order.retain(|item| {
                    *item
                        != PressedInputItem::Key {
                            scancode: sc,
                            extended: ext,
                        }
                });
            } else if removed_alt {
                self.press_order.retain(|item| {
                    *item
                        != PressedInputItem::Key {
                            scancode: sc,
                            extended: !ext,
                        }
                });
            }
            if self.keys.is_empty() && self.mouse_buttons.is_empty() {
                self.press_order.clear();
                self.first_pressed_at = None;
                self.last_change_at = None;
            } else {
                self.last_change_at = Some(now);
            }
        }
    }

    pub fn record_mouse(&mut self, button: MouseBtn, pressed: bool) {
        self.record_mouse_at(button, pressed, Instant::now());
    }

    pub fn record_mouse_at(&mut self, button: MouseBtn, pressed: bool, now: Instant) {
        let id = button as u8;
        if pressed {
            if self.mouse_buttons.insert(id) {
                self.press_order.push(PressedInputItem::Mouse(button));
            }
            if self.first_pressed_at.is_none() {
                self.first_pressed_at = Some(now);
            }
            self.last_change_at = Some(now);
        } else {
            self.mouse_buttons.remove(&id);
            self.press_order
                .retain(|item| *item != PressedInputItem::Mouse(button));
            if self.keys.is_empty() && self.mouse_buttons.is_empty() {
                self.press_order.clear();
                self.first_pressed_at = None;
                self.last_change_at = None;
            } else {
                self.last_change_at = Some(now);
            }
        }
    }

    pub fn note_activity(&mut self) {
        self.note_activity_at(Instant::now());
    }

    pub fn note_activity_at(&mut self, now: Instant) {
        if self.has_pressed_inputs() {
            self.last_change_at = Some(now);
        }
    }

    pub fn has_pressed_inputs(&self) -> bool {
        !self.keys.is_empty() || !self.mouse_buttons.is_empty()
    }

    pub fn pressed_count(&self) -> usize {
        self.keys.len() + self.mouse_buttons.len()
    }

    pub fn held_duration(&self) -> Option<Duration> {
        self.held_duration_at(Instant::now())
    }

    pub fn held_duration_at(&self, now: Instant) -> Option<Duration> {
        if !self.has_pressed_inputs() {
            return None;
        }
        self.first_pressed_at
            .map(|start| now.saturating_duration_since(start))
    }

    pub fn idle_since_last_change(&self) -> Option<Duration> {
        self.idle_since_last_change_at(Instant::now())
    }

    pub fn idle_since_last_change_at(&self, now: Instant) -> Option<Duration> {
        if !self.has_pressed_inputs() {
            return None;
        }
        self.last_change_at
            .map(|last| now.saturating_duration_since(last))
    }

    pub fn is_stuck_beyond(&self, max_idle: Duration) -> bool {
        self.is_stuck_beyond_at(Instant::now(), max_idle)
    }

    pub fn is_stuck_beyond_at(&self, now: Instant, max_idle: Duration) -> bool {
        self.idle_since_last_change_at(now)
            .is_some_and(|idle| idle >= max_idle)
    }

    /// Drains all currently pressed inputs in strict reverse (LIFO) order so keys/buttons pressed
    /// last are released first and outer modifiers (`Ctrl`/`Shift`/`Alt`/`Win`) are released last.
    pub fn drain_lifo(&mut self) -> Vec<PressedInputItem> {
        let mut out = Vec::with_capacity(self.keys.len() + self.mouse_buttons.len());
        while let Some(item) = self.press_order.pop() {
            match item {
                PressedInputItem::Key { scancode, extended } => {
                    if self.keys.remove(&(scancode, extended)) {
                        out.push(item);
                    }
                }
                PressedInputItem::Mouse(btn) => {
                    if self.mouse_buttons.remove(&(btn as u8)) {
                        out.push(item);
                    }
                }
            }
        }
        // Defensive sweep in case public fields `keys` or `mouse_buttons` were mutated directly.
        if !self.mouse_buttons.is_empty() {
            let mut extra_btns: Vec<u8> = self.mouse_buttons.drain().collect();
            extra_btns.sort_unstable();
            for id in extra_btns.into_iter().rev() {
                if let Some(btn) = MouseBtn::from_u32(id as u32) {
                    out.push(PressedInputItem::Mouse(btn));
                }
            }
        }
        if !self.keys.is_empty() {
            let mut extra_keys: Vec<(u16, bool)> = self.keys.drain().collect();
            extra_keys.sort_unstable();
            for (scancode, extended) in extra_keys.into_iter().rev() {
                out.push(PressedInputItem::Key { scancode, extended });
            }
        }
        self.first_pressed_at = None;
        self.last_change_at = None;
        out
    }

    pub fn drain_all(&mut self) -> (Vec<(u16, bool)>, Vec<u8>) {
        let lifo = self.drain_lifo();
        let mut keys = Vec::new();
        let mut btns = Vec::new();
        for item in lifo {
            match item {
                PressedInputItem::Key { scancode, extended } => keys.push((scancode, extended)),
                PressedInputItem::Mouse(btn) => btns.push(btn as u8),
            }
        }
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

    /// Notifies the injector of a display topology epoch change so any cached virtual desktop rect is refreshed.
    fn set_topology_epoch(&mut self, _topology_epoch: u32) {}

    /// Explicitly invalidates cached virtual desktop bounds.
    fn invalidate_virtual_desktop_cache(&mut self) {}

    /// Returns true if any remote keyboard key or mouse button is currently held down.
    fn has_pressed_inputs(&self) -> bool {
        self.active_pressed_count() > 0
    }

    /// Returns how long at least one remote key/button has continuously been held down.
    fn held_input_duration(&self) -> Option<Duration> {
        None
    }

    /// Returns how long has elapsed since the last input press/release change while inputs remain held.
    fn idle_held_duration(&self) -> Option<Duration> {
        None
    }

    /// Watchdog helper for weak-network stalls: releases all held inputs if any key/button
    /// has remained held without state updates for at least `max_idle`. Returns `Ok(true)` if released.
    fn release_if_held_idle(&mut self, max_idle: Duration) -> rd_core::Result<bool> {
        if self.has_pressed_inputs()
            && self.idle_held_duration().is_some_and(|idle| idle >= max_idle)
        {
            self.release_all_inputs()?;
            return Ok(true);
        }
        Ok(false)
    }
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

    #[test]
    fn virtual_desktop_cache_reuses_within_ttl_and_invalidates_on_topology_or_bounds() {
        let mut cache = VirtualDesktopCache::new(Duration::from_secs(2));
        let t0 = Instant::now();
        let disp_main = DisplayInfo {
            id: "d0".into(),
            numeric_id: 0,
            name: "Main".into(),
            adapter_name: "GPU".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            rotation: DisplayRotation::Deg0,
            is_primary: true,
            scale_factor: 1.0,
        };
        let mut fetch_calls = 0usize;
        let r1 = cache.get_or_refresh_at(t0, Some(&disp_main), || {
            fetch_calls += 1;
            DesktopRect {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            }
        });
        assert_eq!(fetch_calls, 1);
        assert_eq!(r1.width, 1920);

        // Subsequent queries within TTL must hit cache (zero extra IPC/GetSystemMetrics calls)
        let r2 = cache.get_or_refresh_at(t0 + Duration::from_millis(500), Some(&disp_main), || {
            fetch_calls += 1;
            DesktopRect {
                x: 0,
                y: 0,
                width: 3840,
                height: 1080,
            }
        });
        assert_eq!(fetch_calls, 1);
        assert_eq!(r2, r1);

        // Topology epoch change must invalidate cache immediately
        cache.set_topology_epoch(2);
        let r3 = cache.get_or_refresh_at(t0 + Duration::from_millis(600), Some(&disp_main), || {
            fetch_calls += 1;
            DesktopRect {
                x: 0,
                y: 0,
                width: 3840,
                height: 1080,
            }
        });
        assert_eq!(fetch_calls, 2);
        assert_eq!(r3.width, 3840);

        // Same topology epoch does NOT invalidate cache
        cache.set_topology_epoch(2);
        let _ = cache.get_or_refresh_at(t0 + Duration::from_millis(700), Some(&disp_main), || {
            fetch_calls += 1;
            r3
        });
        assert_eq!(fetch_calls, 2);

        // Display outside cached bounds triggers auto-refresh even before TTL expires
        let mut disp_left = disp_main.clone();
        disp_left.x = -1920;
        let r4 = cache.get_or_refresh_at(t0 + Duration::from_millis(800), Some(&disp_left), || {
            fetch_calls += 1;
            DesktopRect {
                x: -1920,
                y: 0,
                width: 5760,
                height: 1080,
            }
        });
        assert_eq!(fetch_calls, 3);
        assert_eq!(r4.x, -1920);

        // TTL expiry refreshes cleanly
        let _ = cache.get_or_refresh_at(t0 + Duration::from_secs(4), Some(&disp_left), || {
            fetch_calls += 1;
            r4
        });
        assert_eq!(fetch_calls, 4);
    }

    #[test]
    fn pressed_state_tracker_tracks_hold_duration_watchdog_and_idempotent_drain() {
        let mut tracker = PressedStateTracker::default();
        let t0 = Instant::now();
        assert!(!tracker.has_pressed_inputs());
        assert!(tracker.held_duration_at(t0).is_none());
        assert!(!tracker.is_stuck_beyond_at(t0, Duration::from_secs(3)));

        tracker.record_key_at(0x1E, false, true, t0);
        tracker.record_mouse_at(MouseBtn::Left, true, t0 + Duration::from_millis(200));
        assert!(tracker.has_pressed_inputs());
        assert_eq!(tracker.pressed_count(), 2);
        assert_eq!(
            tracker.held_duration_at(t0 + Duration::from_secs(4)),
            Some(Duration::from_secs(4))
        );
        assert!(!tracker.is_stuck_beyond_at(t0 + Duration::from_secs(3), Duration::from_secs(3)));
        assert!(tracker.is_stuck_beyond_at(
            t0 + Duration::from_millis(3_200),
            Duration::from_secs(3)
        ));

        // Partial release resets idle timer but preserves first_pressed_at
        tracker.record_mouse_at(MouseBtn::Left, false, t0 + Duration::from_secs(3));
        assert!(tracker.has_pressed_inputs());
        assert!(!tracker.is_stuck_beyond_at(
            t0 + Duration::from_secs(4),
            Duration::from_secs(3)
        ));
        assert!(tracker.is_stuck_beyond_at(
            t0 + Duration::from_secs(6),
            Duration::from_secs(3)
        ));

        // Drain releases all remaining keys/buttons and clears timers; second drain is idempotent
        let (keys, btns) = tracker.drain_all();
        assert_eq!(keys, vec![(0x1E, false)]);
        assert!(btns.is_empty());
        assert!(!tracker.has_pressed_inputs());
        assert!(tracker.held_duration_at(t0 + Duration::from_secs(7)).is_none());
        let (keys2, btns2) = tracker.drain_all();
        assert!(keys2.is_empty() && btns2.is_empty());
    }

    #[test]
    fn injector_trait_watchdog_releases_only_when_held_idle_and_is_idempotent() {
        struct FakeInjector {
            tracker: PressedStateTracker,
            release_calls: usize,
            topology_epoch: u32,
        }
        impl InputInjector for FakeInjector {
            fn move_mouse_abs(&mut self, _d: &DisplayInfo, _x: f32, _y: f32) -> rd_core::Result<()> {
                Ok(())
            }
            fn move_mouse_rel(&mut self, _dx: i32, _dy: i32) -> rd_core::Result<()> {
                Ok(())
            }
            fn mouse_button_at(
                &mut self,
                _d: Option<&DisplayInfo>,
                _c: Option<(f32, f32)>,
                button: MouseBtn,
                pressed: bool,
            ) -> rd_core::Result<()> {
                self.tracker.record_mouse(button, pressed);
                Ok(())
            }
            fn mouse_wheel(&mut self, _dx: i16, _dy: i16) -> rd_core::Result<()> {
                Ok(())
            }
            fn key_event(&mut self, scancode: u16, extended: bool, pressed: bool) -> rd_core::Result<()> {
                self.tracker.record_key(scancode, extended, pressed);
                Ok(())
            }
            fn inject_unicode_text(&mut self, _text: &str) -> rd_core::Result<()> {
                Ok(())
            }
            fn release_all_inputs(&mut self) -> rd_core::Result<()> {
                self.release_calls += 1;
                self.tracker.drain_all();
                Ok(())
            }
            fn send_shortcut(&mut self, _kind: SystemShortcut) -> rd_core::Result<()> {
                Ok(())
            }
            fn is_restricted(&self) -> bool {
                false
            }
            fn active_pressed_count(&self) -> usize {
                self.tracker.pressed_count()
            }
            fn set_topology_epoch(&mut self, topology_epoch: u32) {
                self.topology_epoch = topology_epoch;
            }
            fn held_input_duration(&self) -> Option<Duration> {
                self.tracker.held_duration()
            }
            fn idle_held_duration(&self) -> Option<Duration> {
                self.tracker.idle_since_last_change()
            }
        }

        let mut inj = FakeInjector {
            tracker: PressedStateTracker::default(),
            release_calls: 0,
            topology_epoch: 0,
        };
        inj.set_topology_epoch(3);
        assert_eq!(inj.topology_epoch, 3);
        assert!(!inj.release_if_held_idle(Duration::ZERO).unwrap());

        inj.key_event(0x1E, false, true).unwrap();
        assert!(inj.has_pressed_inputs());
        // Not yet idle beyond 60s
        assert!(!inj.release_if_held_idle(Duration::from_secs(60)).unwrap());
        assert_eq!(inj.release_calls, 0);
        // Zero threshold triggers watchdog release
        assert!(inj.release_if_held_idle(Duration::ZERO).unwrap());
        assert_eq!(inj.release_calls, 1);
        assert!(!inj.has_pressed_inputs());
        // Second call is a no-op
        assert!(!inj.release_if_held_idle(Duration::ZERO).unwrap());
        assert_eq!(inj.release_calls, 1);
    }

    #[test]
    fn normalized_coords_map_exact_across_all_rotations_and_multi_monitor_negative_offsets() {
        // Multi-monitor virtual desktop:
        // Left 2K (-2560, -360, 2560x1440, Deg0) + Main FHD (0, 0, 1920x1080, Deg180) + Right Portrait (1920, -420, 1080x1920, Deg270)
        // Total bounding virtual desktop: x = -2560, y = -420, width = 2560 + 1920 + 1080 = 5560, height = 1920
        let vdesk = DesktopRect {
            x: -2560,
            y: -420,
            width: 5560,
            height: 1920,
        };
        let to_pixel = |vx: i32, vy: i32| -> (i32, i32) {
            let px = vdesk.x + ((vx as f64 * vdesk.width as f64) / 65536.0).floor() as i32;
            let py = vdesk.y + ((vy as f64 * vdesk.height as f64) / 65536.0).floor() as i32;
            (px, py)
        };

        let left_disp = DisplayInfo {
            id: "display-0".into(),
            numeric_id: 0,
            name: "Left2K".into(),
            adapter_name: "GPU".into(),
            width: 2560,
            height: 1440,
            refresh_hz: 144,
            x: -2560,
            y: -360,
            rotation: DisplayRotation::Deg0,
            is_primary: false,
            scale_factor: 1.25,
        };
        let (vx0, vy0) = map_normalized_to_virtual_desktop(0.0, 0.0, &left_disp, vdesk);
        assert_eq!(to_pixel(vx0, vy0), (-2560, -360));
        let (vx1, vy1) = map_normalized_to_virtual_desktop(1.0, 1.0, &left_disp, vdesk);
        assert_eq!(to_pixel(vx1, vy1), (-1, 1079));

        // Deg180 primary display: top-left (0.0, 0.0) maps to bottom-right physical pixel (1919, 1079)
        let main_180 = DisplayInfo {
            id: "display-1".into(),
            numeric_id: 1,
            name: "Main180".into(),
            adapter_name: "GPU".into(),
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            x: 0,
            y: 0,
            rotation: DisplayRotation::Deg180,
            is_primary: true,
            scale_factor: 1.5,
        };
        let (mvx, mvy) = map_normalized_to_virtual_desktop(0.0, 0.0, &main_180, vdesk);
        assert_eq!(to_pixel(mvx, mvy), (1919, 1079));
        let (mvx2, mvy2) = map_normalized_to_virtual_desktop(1.0, 1.0, &main_180, vdesk);
        assert_eq!(to_pixel(mvx2, mvy2), (0, 0));

        // Deg270 right portrait display: (0.0, 0.0) -> (u_remote=1.0, v_remote=0.0) -> top-right (1920 + 1079, -420)
        let right_270 = DisplayInfo {
            id: "display-2".into(),
            numeric_id: 2,
            name: "RightPortrait".into(),
            adapter_name: "GPU".into(),
            width: 1080,
            height: 1920,
            refresh_hz: 60,
            x: 1920,
            y: -420,
            rotation: DisplayRotation::Deg270,
            is_primary: false,
            scale_factor: 1.0,
        };
        let (rvx, rvy) = map_normalized_to_virtual_desktop(0.0, 0.0, &right_270, vdesk);
        assert_eq!(to_pixel(rvx, rvy), (2999, -420));
    }

    #[test]
    fn extended_scancodes_and_modifiers_track_and_drain_in_strict_lifo_reverse_order() {
        let mut tracker = PressedStateTracker::default();
        let t0 = Instant::now();

        // Normalize 0xE0xx (extended) vs 0xE1xx (Pause non-E0)
        assert_eq!(normalize_scancode(0xE048, false), (0x48, true));
        assert_eq!(normalize_scancode(0xE038, false), (0x38, true));
        assert_eq!(normalize_scancode(0xE145, false), (0x45, false));

        // Press modifiers -> navigation E0 keys -> mouse buttons
        tracker.record_key_at(0x1D, false, true, t0); // Left Ctrl
        tracker.record_key_at(0x2A, false, true, t0); // Left Shift
        tracker.record_key_at(0xE038, false, true, t0); // Right Alt (normalized -> (0x38, true))
        tracker.record_key_at(0x53, true, true, t0); // Delete (E0 53)
        tracker.record_key_at(0xE04B, false, true, t0); // Left Arrow (normalized -> (0x4B, true))
        // Key auto-repeat on Left Ctrl MUST NOT reorder Left Ctrl to the top of the LIFO stack!
        tracker.record_key_at(0x1D, false, true, t0 + Duration::from_millis(30));
        tracker.record_mouse_at(MouseBtn::Left, true, t0 + Duration::from_millis(40));
        tracker.record_mouse_at(MouseBtn::X2, true, t0 + Duration::from_millis(50));

        // Normal release of Delete before focus loss removes only Delete
        tracker.record_key_at(0x53, true, false, t0 + Duration::from_millis(60));
        assert_eq!(tracker.pressed_count(), 6);

        // Pause (0x45, false) and NumLock (0x45, true) do not collide
        tracker.record_key_at(0xE145, false, true, t0 + Duration::from_millis(70));
        tracker.record_key_at(0xE045, false, true, t0 + Duration::from_millis(80));
        assert_eq!(tracker.pressed_count(), 8);

        let released = tracker.drain_lifo();
        assert!(!tracker.has_pressed_inputs());
        assert_eq!(
            released,
            vec![
                PressedInputItem::Key {
                    scancode: 0x45,
                    extended: true, // NumLock released first
                },
                PressedInputItem::Key {
                    scancode: 0x45,
                    extended: false, // Pause
                },
                PressedInputItem::Mouse(MouseBtn::X2),
                PressedInputItem::Mouse(MouseBtn::Left),
                PressedInputItem::Key {
                    scancode: 0x4B,
                    extended: true, // Left Arrow
                },
                PressedInputItem::Key {
                    scancode: 0x38,
                    extended: true, // Right Alt
                },
                PressedInputItem::Key {
                    scancode: 0x2A,
                    extended: false, // Left Shift
                },
                PressedInputItem::Key {
                    scancode: 0x1D,
                    extended: false, // Left Ctrl released very last!
                },
            ]
        );
    }
}
