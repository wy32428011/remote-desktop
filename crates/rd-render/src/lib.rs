//! Native D3D11VA hardware decoder + zero-copy D3D11 Flip-Discard SwapChain renderer
//! + Win32 Raw Input viewport window (no WebView2/WebSocket/IPC video frames).

#[cfg(target_os = "windows")]
pub mod decoder_windows;
#[cfg(target_os = "windows")]
pub mod renderer_d3d11;
#[cfg(target_os = "windows")]
mod window_windows;

use bytes::Bytes;
use parking_lot::{Mutex, RwLock};
use rd_core::{CodecProfile, RdError, Result, VideoCodec};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NativeDisplayFit {
    #[default]
    Fit,
    Fill,
    Actual1To1,
}

#[derive(Debug, Clone)]
pub enum ViewportInputEvent {
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    MouseMoveAbs {
        display_numeric_id: u32,
        x_norm: f32,
        y_norm: f32,
        pointer_seq: u64,
        topology_epoch: u32,
    },
    MouseMoveRel {
        dx: i32,
        dy: i32,
    },
    MouseButton {
        button: u32,
        pressed: bool,
        display_numeric_id: u32,
        x_norm: f32,
        y_norm: f32,
        pointer_seq: u64,
        topology_epoch: u32,
    },
    MouseWheel {
        dx: i16,
        dy: i16,
    },
    UnicodeText(String),
    SystemShortcut(u32),
    ReleaseAllInputs(String),
}

#[derive(Debug, Clone)]
pub struct NativeViewportConfig {
    pub title: String,
    pub initial_width: u32,
    pub initial_height: u32,
    pub display_numeric_id: u32,
    pub topology_epoch: u32,
    pub view_only: bool,
    pub cas_sharpening: f32,
    pub fit_mode: NativeDisplayFit,
    pub borderless_fullscreen: bool,
}

impl Default for NativeViewportConfig {
    fn default() -> Self {
        Self {
            title: "RemoteDesktop 原生视窗".to_string(),
            initial_width: 1440,
            initial_height: 860,
            display_numeric_id: 0,
            topology_epoch: 1,
            view_only: false,
            cas_sharpening: 0.35,
            fit_mode: NativeDisplayFit::Fit,
            borderless_fullscreen: false,
        }
    }
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct NativeViewportStats {
    pub active: bool,
    pub decoder_name: String,
    pub renderer_name: String,
    pub render_fps: f32,
    pub decode_ms: f32,
    pub render_ms: f32,
    pub decode_queue_depth: u32,
    pub decoded_frames: u64,
    pub dropped_frames: u64,
    pub zero_copy_gpu: bool,
    pub cas_strength: f32,
    pub codec: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone)]
pub struct RenderFrameInput {
    pub config_id: u32,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub frame_id: u64,
    pub capture_ts_us: u64,
    pub is_keyframe: bool,
    pub full_range: bool,
    pub payload: Bytes,
}

pub(crate) struct NativeFrameQueue {
    frames: VecDeque<RenderFrameInput>,
    waiting_for_idr: bool,
    drop_pframes_until_idr: bool,
    dropped: u64,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl NativeFrameQueue {
    pub(crate) fn new() -> Self {
        Self {
            frames: VecDeque::with_capacity(4),
            waiting_for_idr: true,
            drop_pframes_until_idr: false,
            dropped: 0,
        }
    }

    pub(crate) fn clear_for_new_config(&mut self) {
        self.frames.clear();
        self.waiting_for_idr = true;
        self.drop_pframes_until_idr = false;
    }

    pub(crate) fn push(&mut self, pkt: RenderFrameInput) -> (bool, bool) {
        if pkt.is_keyframe {
            let dropped = !self.frames.is_empty();
            if dropped {
                self.dropped += self.frames.len() as u64;
                self.frames.clear();
            }
            self.waiting_for_idr = false;
            self.drop_pframes_until_idr = false;
            self.frames.push_back(pkt);
            return (dropped, false);
        }
        if self.waiting_for_idr || self.drop_pframes_until_idr {
            self.dropped += 1;
            return (true, false);
        }
        if self.frames.len() >= 3 {
            if self.frames.front().is_some_and(|f| f.is_keyframe) {
                // Preserve an unconsumed IDR at the front of the queue so the viewport still
                // renders immediately, AND block all subsequent P-frames from this broken GOP
                // until a fresh IDR arrives so we never stitch a post-drop P-frame onto an older one.
                self.dropped += 1;
                self.drop_pframes_until_idr = true;
                return (true, true);
            }
            self.dropped += self.frames.len() as u64 + 1;
            self.frames.clear();
            self.waiting_for_idr = true;
            self.drop_pframes_until_idr = true;
            return (true, true);
        }
        self.frames.push_back(pkt);
        (false, false)
    }

    pub(crate) fn pop(&mut self) -> Option<RenderFrameInput> {
        self.frames.pop_front()
    }

    pub(crate) fn len(&self) -> usize {
        self.frames.len()
    }

    pub(crate) fn dropped_total(&self) -> u64 {
        self.dropped
    }

    pub(crate) fn needs_idr(&self) -> bool {
        self.waiting_for_idr || self.drop_pframes_until_idr
    }
}

/// Normalizes a Win32 `WM_KEYDOWN`/`WM_KEYUP` message (`vk`, `lParam` scancode, `lParam` bit-24
/// extended flag, and optional `MapVirtualKeyW(vk, MAPVK_VK_TO_VSC_EX)` fallback) into an exact
/// Set-1 `(1-byte scancode, extended_e0)` pair suitable for `SendInput(KEYEVENTF_SCANCODE)`.
pub fn translate_win32_key_scancode(
    vk: u32,
    lparam_scancode: u16,
    lparam_extended: bool,
    mapped_vsc_ex: u16,
) -> Option<(u16, bool)> {
    let mut scancode = lparam_scancode & 0xFF;
    let mut extended = lparam_extended;

    if scancode == 0 && mapped_vsc_ex != 0 {
        let hi = mapped_vsc_ex & 0xFF00;
        scancode = mapped_vsc_ex & 0x00FF;
        if hi == 0xE000 {
            extended = true;
        } else if hi == 0xE100 {
            extended = false;
        }
    }

    // Disambiguate Windows special keys whose Set-1 scancodes collide without exact E0 flags:
    // - Pause/Break (VK_PAUSE = 0x13) shares scancode 0x45 with NumLock, MUST NOT carry E0.
    // - NumLock (VK_NUMLOCK = 0x90) MUST carry E0 (0xE045) for SendInput(KEYEVENTF_SCANCODE).
    // - PrintScreen (VK_SNAPSHOT = 0x2C) shares 0x37 with Numpad *, MUST carry E0 (0xE037).
    // - Right Shift (VK_RSHIFT = 0xA1) uses Set-1 0x36 WITHOUT E0.
    // - Win / Menu / Right Ctrl / Right Alt / Numpad Divide MUST carry E0.
    match vk {
        0x13 => {
            scancode = 0x45;
            extended = false;
        }
        0x90 => {
            scancode = 0x45;
            extended = true;
        }
        0x2C => {
            scancode = 0x37;
            extended = true;
        }
        0xA1 => {
            if scancode == 0 {
                scancode = 0x36;
            }
            extended = false;
        }
        0x5B => {
            scancode = 0x5B;
            extended = true;
        }
        0x5C => {
            scancode = 0x5C;
            extended = true;
        }
        0x5D => {
            scancode = 0x5D;
            extended = true;
        }
        0xA3 => {
            scancode = 0x1D;
            extended = true;
        }
        0xA5 => {
            scancode = 0x38;
            extended = true;
        }
        0x6F => {
            scancode = 0x35;
            extended = true;
        }
        // Synthetic navigation/arrow messages (lparam_scancode == 0) default to dedicated E0 keys
        0x21..=0x28 | 0x2D | 0x2E if lparam_scancode == 0 => {
            extended = true;
        }
        _ => {}
    }

    if scancode == 0 {
        None
    } else {
        Some((scancode, extended))
    }
}

/// Lightweight coalescer for high-polling-rate Raw Input relative mouse deltas (e.g., 1000 Hz mice)
/// so relative motion bursts never flood narrow links while preserving exact cumulative delta.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) struct RelMouseCoalescer {
    pending_dx: i32,
    pending_dy: i32,
    min_interval: Duration,
    last_emit: Instant,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl RelMouseCoalescer {
    pub(crate) fn new(min_interval: Duration) -> Self {
        let now = Instant::now();
        Self {
            pending_dx: 0,
            pending_dy: 0,
            min_interval,
            last_emit: now.checked_sub(min_interval).unwrap_or(now),
        }
    }

    pub(crate) fn push(&mut self, dx: i32, dy: i32, now: Instant) -> Option<(i32, i32)> {
        self.pending_dx = self.pending_dx.saturating_add(dx);
        self.pending_dy = self.pending_dy.saturating_add(dy);
        self.flush_if_due(now)
    }

    pub(crate) fn flush_if_due(&mut self, now: Instant) -> Option<(i32, i32)> {
        if (self.pending_dx == 0 && self.pending_dy == 0)
            || now.duration_since(self.last_emit) < self.min_interval
        {
            return None;
        }
        self.flush_force(now)
    }

    pub(crate) fn flush_force(&mut self, now: Instant) -> Option<(i32, i32)> {
        if self.pending_dx == 0 && self.pending_dy == 0 {
            return None;
        }
        let out = (self.pending_dx, self.pending_dy);
        self.pending_dx = 0;
        self.pending_dy = 0;
        self.last_emit = now;
        Some(out)
    }
}

pub(crate) struct SharedViewportState {
    pub queue: Mutex<NativeFrameQueue>,
    pub fit_mode: RwLock<NativeDisplayFit>,
    pub cas_strength: RwLock<f32>,
    pub logical_size: RwLock<(u32, u32)>,
    pub display_numeric_id: AtomicU32,
    pub topology_epoch: AtomicU32,
    pub view_only: AtomicBool,
    pub open: AtomicBool,
    pub stop_requested: AtomicBool,
    pub toggle_fullscreen_req: AtomicBool,
    pub focus_req: AtomicBool,
    pub path_badge: RwLock<String>,
    pub stats: RwLock<NativeViewportStats>,
}

pub fn probe_decode_capabilities() -> Vec<CodecProfile> {
    #[cfg(target_os = "windows")]
    {
        decoder_windows::probe_decode_capabilities()
    }
    #[cfg(not(target_os = "windows"))]
    {
        vec![CodecProfile {
            codec: VideoCodec::H264,
            profile: "main".into(),
            width: 1920,
            height: 1080,
            fps: 60,
            surface: rd_core::SurfaceFormat::Nv12,
            hardware: false,
        }]
    }
}

pub fn is_native_viewport_supported() -> bool {
    cfg!(target_os = "windows")
}

pub struct NativeViewportHandle {
    state: Arc<SharedViewportState>,
    #[cfg(target_os = "windows")]
    wake_fn: Arc<dyn Fn() + Send + Sync>,
    #[cfg(target_os = "windows")]
    close_fn: Arc<dyn Fn() + Send + Sync>,
    #[cfg(target_os = "windows")]
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl NativeViewportHandle {
    pub fn spawn(
        cfg: NativeViewportConfig,
        on_input: Arc<dyn Fn(ViewportInputEvent) + Send + Sync>,
        on_request_keyframe: Arc<dyn Fn() + Send + Sync>,
        on_closed: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self> {
        #[cfg(target_os = "windows")]
        {
            window_windows::spawn_native_viewport(cfg, on_input, on_request_keyframe, on_closed)
                .map_err(|e| RdError::Render(format!("启动原生视窗失败: {e:#}")))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (cfg, on_input, on_request_keyframe, on_closed);
            Err(RdError::Render("原生 D3D11 视窗仅支持 Windows".into()))
        }
    }

    pub fn push_frame(&self, pkt: RenderFrameInput) -> bool {
        if !self.state.open.load(Ordering::Relaxed) {
            return false;
        }
        let (_, req_kf) = self.state.queue.lock().push(pkt);
        #[cfg(target_os = "windows")]
        (self.wake_fn)();
        req_kf
    }

    pub fn set_display_topology(&self, display_numeric_id: u32, topology_epoch: u32) {
        self.state
            .display_numeric_id
            .store(display_numeric_id, Ordering::Relaxed);
        self.state
            .topology_epoch
            .store(topology_epoch, Ordering::Relaxed);
    }

    /// Updates the host display's native logical dimensions so `Actual1To1` preserves
    /// consistent visual size even when ABR temporarily downscales the encoded stream.
    pub fn set_logical_display_size(&self, width: u32, height: u32) {
        if width >= 64 && height >= 64 {
            *self.state.logical_size.write() = (width, height);
            #[cfg(target_os = "windows")]
            (self.wake_fn)();
        }
    }

    pub fn clear_for_new_config(&self, display_numeric_id: u32, topology_epoch: u32) {
        self.set_display_topology(display_numeric_id, topology_epoch);
        self.state.queue.lock().clear_for_new_config();
    }

    pub fn set_path_badge(&self, badge: &str) {
        *self.state.path_badge.write() = badge.to_string();
    }

    pub fn set_fit_mode(&self, fit: NativeDisplayFit) {
        *self.state.fit_mode.write() = fit;
        #[cfg(target_os = "windows")]
        (self.wake_fn)();
    }

    pub fn set_cas_sharpening(&self, strength: f32) {
        *self.state.cas_strength.write() = strength.clamp(0.0, 1.0);
        #[cfg(target_os = "windows")]
        (self.wake_fn)();
    }

    pub fn set_view_only(&self, view_only: bool) {
        self.state.view_only.store(view_only, Ordering::Relaxed);
    }

    pub fn toggle_fullscreen(&self) {
        self.state.toggle_fullscreen_req.store(true, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        (self.wake_fn)();
    }

    pub fn focus_window(&self) {
        self.state.focus_req.store(true, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        (self.wake_fn)();
    }

    pub fn is_open(&self) -> bool {
        self.state.open.load(Ordering::Relaxed)
    }

    pub fn stats(&self) -> NativeViewportStats {
        let mut st = self.state.stats.read().clone();
        st.active = self.state.open.load(Ordering::Relaxed);
        let q = self.state.queue.lock();
        st.dropped_frames = q.dropped_total();
        st.decode_queue_depth = q.len() as u32;
        st.cas_strength = *self.state.cas_strength.read();
        st
    }

    pub fn close(&self) {
        self.state.stop_requested.store(true, Ordering::Relaxed);
        self.state.open.store(false, Ordering::Relaxed);
        #[cfg(target_os = "windows")]
        {
            (self.close_fn)();
            if let Some(handle) = self.thread.lock().take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for NativeViewportHandle {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_frame(id: u64, is_keyframe: bool) -> RenderFrameInput {
        RenderFrameInput {
            config_id: 1,
            codec: VideoCodec::H264,
            width: 1920,
            height: 1080,
            frame_id: id,
            capture_ts_us: id * 16_666,
            is_keyframe,
            full_range: false,
            payload: Bytes::from_static(&[0, 0, 0, 1, 0x65]),
        }
    }

    #[test]
    fn native_frame_queue_preserves_unconsumed_idr_and_blocks_post_drop_pframes() {
        let mut q = NativeFrameQueue::new();
        assert_eq!(q.push(mk_frame(1, true)), (false, false));
        assert_eq!(q.push(mk_frame(2, false)), (false, false));
        assert_eq!(q.push(mk_frame(3, false)), (false, false));
        // 4th frame overflows bounded queue: must request recovery IDR WITHOUT evicting IDR #1!
        assert_eq!(q.push(mk_frame(4, false)), (true, true));
        let first = q.pop().expect("IDR #1 must still be preserved");
        assert!(first.is_keyframe);
        assert_eq!(first.frame_id, 1);
        // After IDR #1 is popped (queue len=2), P5 must NOT be stitched after P3 since P4 was dropped!
        assert_eq!(q.push(mk_frame(5, false)), (true, false));
        assert_eq!(q.pop().expect("P2 intact").frame_id, 2);
        assert_eq!(q.pop().expect("P3 intact").frame_id, 3);
        assert!(q.pop().is_none(), "P5 must not enter broken GOP");

        // Fresh IDR #6 resets the gate and allows P7
        assert_eq!(q.push(mk_frame(6, true)), (false, false));
        assert_eq!(q.push(mk_frame(7, false)), (false, false));
        assert_eq!(q.pop().unwrap().frame_id, 6);
        assert_eq!(q.pop().unwrap().frame_id, 7);
    }

    #[test]
    fn rel_mouse_coalescer_merges_burst_and_preserves_total_delta() {
        let mut c = RelMouseCoalescer::new(Duration::from_millis(8));
        let t0 = Instant::now();
        // First motion after idle flushes immediately (0ms latency)
        assert_eq!(c.push(3, -2, t0), Some((3, -2)));
        // 1000Hz burst inside 8ms window coalesces without losing deltas
        let mut total_dx = 3;
        let mut total_dy = -2;
        for ms in 1..8u64 {
            assert_eq!(c.push(2, 1, t0 + Duration::from_millis(ms)), None);
        }
        // Flush at 8ms emits exact merged delta (7 * 2, 7 * 1)
        let merged = c
            .flush_if_due(t0 + Duration::from_millis(8))
            .expect("due flush");
        assert_eq!(merged, (14, 7));
        total_dx += merged.0;
        total_dy += merged.1;
        assert_eq!((total_dx, total_dy), (17, 5));

        // Force flush before click immediately drains pending motion
        assert_eq!(c.push(-4, 6, t0 + Duration::from_millis(9)), None);
        assert_eq!(
            c.flush_force(t0 + Duration::from_millis(10)),
            Some((-4, 6))
        );
        assert_eq!(c.flush_force(t0 + Duration::from_millis(10)), None);
    }

    #[test]
    fn win32_scancode_translation_disambiguates_extended_navigation_modifiers_pause_and_numlock() {
        // Dedicated navigation & arrow keys with lParam bit 24 set
        assert_eq!(translate_win32_key_scancode(0x2D, 0x52, true, 0), Some((0x52, true))); // Insert
        assert_eq!(translate_win32_key_scancode(0x2E, 0x53, true, 0), Some((0x53, true))); // Delete
        assert_eq!(translate_win32_key_scancode(0x24, 0x47, true, 0), Some((0x47, true))); // Home
        assert_eq!(translate_win32_key_scancode(0x23, 0x4F, true, 0), Some((0x4F, true))); // End
        assert_eq!(translate_win32_key_scancode(0x21, 0x49, true, 0), Some((0x49, true))); // PageUp
        assert_eq!(translate_win32_key_scancode(0x22, 0x51, true, 0), Some((0x51, true))); // PageDown
        assert_eq!(translate_win32_key_scancode(0x25, 0x4B, true, 0), Some((0x4B, true))); // Left
        assert_eq!(translate_win32_key_scancode(0x26, 0x48, true, 0), Some((0x48, true))); // Up
        assert_eq!(translate_win32_key_scancode(0x27, 0x4D, true, 0), Some((0x4D, true))); // Right
        assert_eq!(translate_win32_key_scancode(0x28, 0x50, true, 0), Some((0x50, true))); // Down

        // Numpad navigation when NumLock is OFF preserves non-extended scancode (lparam_scancode != 0, extended = false)
        assert_eq!(translate_win32_key_scancode(0x25, 0x4B, false, 0), Some((0x4B, false)));

        // Synthetic key message (lparam_scancode == 0) resolved via MAPVK_VK_TO_VSC_EX (0xE0xx)
        assert_eq!(translate_win32_key_scancode(0x26, 0, false, 0xE048), Some((0x48, true)));

        // Colliding special keys: Pause vs NumLock, PrintScreen vs Numpad *, Right Shift, Win/RightCtrl/RightAlt
        assert_eq!(translate_win32_key_scancode(0x13, 0x45, false, 0), Some((0x45, false))); // Pause: never E0
        assert_eq!(translate_win32_key_scancode(0x90, 0x45, false, 0), Some((0x45, true))); // NumLock: always E0
        assert_eq!(translate_win32_key_scancode(0x2C, 0x37, false, 0), Some((0x37, true))); // PrintScreen: always E0
        assert_eq!(translate_win32_key_scancode(0xA1, 0x36, true, 0), Some((0x36, false))); // Right Shift: 0x36 non-E0
        assert_eq!(translate_win32_key_scancode(0x5B, 0, false, 0xE05B), Some((0x5B, true))); // Left Win
        assert_eq!(translate_win32_key_scancode(0x5C, 0, false, 0xE05C), Some((0x5C, true))); // Right Win
        assert_eq!(translate_win32_key_scancode(0xA3, 0x1D, false, 0), Some((0x1D, true))); // Right Ctrl
        assert_eq!(translate_win32_key_scancode(0xA5, 0x38, false, 0), Some((0x38, true))); // Right Alt
    }
}
