use parking_lot::{Condvar, Mutex};
use rd_core::{DisplayInfo, RdError};
use rd_input::{InputInjector, MouseBtn, SystemShortcut};
use rd_render::ViewportInputEvent;
use rd_telemetry::PathKind;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Notify};
use tracing::warn;

/// Default watchdog timeout on the host to automatically release held remote keys/buttons
/// if the link stalls mid-press without disconnecting.
pub const DEFAULT_STUCK_INPUT_WATCHDOG_IDLE: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PendingAbsMove {
    pub display_numeric_id: u32,
    pub x_norm: f32,
    pub y_norm: f32,
    pub pointer_seq: u64,
    pub topology_epoch: u32,
}

#[derive(Debug, Default)]
struct CoalescedMotionState {
    pending_abs: Option<PendingAbsMove>,
    pending_rel_dx: i32,
    pending_rel_dy: i32,
    pending_wheel_dx: i32,
    pending_wheel_dy: i32,
}

/// Dual-track controller-side input bus:
/// - Track 1 (`reliable_tx`): bounded channel strictly reserved for discrete critical inputs
///   (`Key`, `MouseButton`, `UnicodeText`, `SystemShortcut`, `ReleaseAllInputs`). High-frequency
///   mouse moves NEVER enter this channel and can NEVER cause dropped clicks or stuck keys.
/// - Track 2 (`motion`): latest-wins slot for `MouseMoveAbs` plus saturating delta accumulators
///   for `MouseMoveRel` and `MouseWheel`, guaranteeing trailing-edge cursor accuracy under throttling.
#[derive(Clone)]
pub struct ControllerInputBus {
    reliable_tx: mpsc::Sender<ViewportInputEvent>,
    motion: Arc<Mutex<CoalescedMotionState>>,
    motion_notify: Arc<Notify>,
    on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub struct ControllerInputRx {
    pub reliable_rx: mpsc::Receiver<ViewportInputEvent>,
    motion: Arc<Mutex<CoalescedMotionState>>,
    motion_notify: Arc<Notify>,
}

impl ControllerInputBus {
    pub fn new(
        reliable_capacity: usize,
        on_activity: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> (Self, ControllerInputRx) {
        let (reliable_tx, reliable_rx) = mpsc::channel(reliable_capacity.max(64));
        let motion = Arc::new(Mutex::new(CoalescedMotionState::default()));
        let motion_notify = Arc::new(Notify::new());
        (
            Self {
                reliable_tx,
                motion: Arc::clone(&motion),
                motion_notify: Arc::clone(&motion_notify),
                on_activity,
            },
            ControllerInputRx {
                reliable_rx,
                motion,
                motion_notify,
            },
        )
    }

    /// Pushes an input event into the appropriate isolated track.
    /// Returns `true` if accepted (motion events are always coalesced and accepted).
    pub fn push(&self, ev: ViewportInputEvent) -> bool {
        if let Some(cb) = &self.on_activity {
            (cb)();
        }
        match ev {
            ViewportInputEvent::MouseMoveAbs {
                display_numeric_id,
                x_norm,
                y_norm,
                pointer_seq,
                topology_epoch,
            } => {
                self.motion.lock().pending_abs = Some(PendingAbsMove {
                    display_numeric_id,
                    x_norm,
                    y_norm,
                    pointer_seq,
                    topology_epoch,
                });
                self.motion_notify.notify_one();
                true
            }
            ViewportInputEvent::MouseMoveRel { dx, dy } => {
                if dx != 0 || dy != 0 {
                    let mut m = self.motion.lock();
                    m.pending_rel_dx = m.pending_rel_dx.saturating_add(dx);
                    m.pending_rel_dy = m.pending_rel_dy.saturating_add(dy);
                    drop(m);
                    self.motion_notify.notify_one();
                }
                true
            }
            ViewportInputEvent::MouseWheel { dx, dy } => {
                if dx != 0 || dy != 0 {
                    let mut m = self.motion.lock();
                    m.pending_wheel_dx = m.pending_wheel_dx.saturating_add(dx as i32);
                    m.pending_wheel_dy = m.pending_wheel_dy.saturating_add(dy as i32);
                    drop(m);
                    self.motion_notify.notify_one();
                }
                true
            }
            other => self.reliable_tx.try_send(other).is_ok(),
        }
    }

    /// Pushes a critical control-safety input (`ReleaseAllInputs`) clearing pending motion
    /// and ensuring best-effort delivery even under pressure.
    pub fn push_release_all(&self, reason: String) -> bool {
        {
            let mut m = self.motion.lock();
            m.pending_abs = None;
            m.pending_rel_dx = 0;
            m.pending_rel_dy = 0;
            m.pending_wheel_dx = 0;
            m.pending_wheel_dy = 0;
        }
        self.reliable_tx
            .try_send(ViewportInputEvent::ReleaseAllInputs(reason))
            .is_ok()
    }
}

impl ControllerInputRx {
    pub fn has_pending_motion(&self) -> bool {
        let m = self.motion.lock();
        m.pending_abs.is_some()
            || m.pending_rel_dx != 0
            || m.pending_rel_dy != 0
            || m.pending_wheel_dx != 0
            || m.pending_wheel_dy != 0
    }

    pub fn take_pending_abs(&self) -> Option<PendingAbsMove> {
        self.motion.lock().pending_abs.take()
    }

    pub fn take_pending_rel(&self) -> Option<(i32, i32)> {
        let mut m = self.motion.lock();
        if m.pending_rel_dx == 0 && m.pending_rel_dy == 0 {
            return None;
        }
        let res = (m.pending_rel_dx, m.pending_rel_dy);
        m.pending_rel_dx = 0;
        m.pending_rel_dy = 0;
        Some(res)
    }

    pub fn take_pending_wheel(&self) -> Option<(i16, i16)> {
        let mut m = self.motion.lock();
        if m.pending_wheel_dx == 0 && m.pending_wheel_dy == 0 {
            return None;
        }
        let dx = m.pending_wheel_dx.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        let dy = m.pending_wheel_dy.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
        m.pending_wheel_dx = 0;
        m.pending_wheel_dy = 0;
        Some((dx, dy))
    }

    pub fn motion_notify(&self) -> Arc<Notify> {
        Arc::clone(&self.motion_notify)
    }

    pub fn motion_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.motion_notify.notified()
    }

    /// Drains any queued discrete keys/clicks and pending coalesced pointer motion accumulated
    /// while a session link was disconnected/reconnecting so stale inputs are never replayed
    /// onto a newly resumed or re-authenticated session epoch.
    pub fn clear_stale_events(&mut self) {
        {
            let mut m = self.motion.lock();
            m.pending_abs = None;
            m.pending_rel_dx = 0;
            m.pending_rel_dy = 0;
            m.pending_wheel_dx = 0;
            m.pending_wheel_dy = 0;
        }
        while self.reliable_rx.try_recv().is_ok() {}
    }
}

/// Computes adaptive pointer motion pacing interval based on link path, RTT, loss, and QoS state:
/// - Healthy direct link: 12 ms (~83 Hz)
/// - Moderate direct link: 20 ms (50 Hz)
/// - Relay / low-bandwidth / degraded / lossy link: 33–45 ms (22–30 Hz)
///
/// Because `ControllerInputBus` stores latest-wins coordinates, the final cursor resting position
/// is ALWAYS delivered after the interval elapses.
pub fn adaptive_motion_interval(
    path: PathKind,
    rtt_ms: f32,
    loss_rate: f32,
    low_bandwidth: bool,
    degraded: bool,
) -> Duration {
    if low_bandwidth || (degraded && (path == PathKind::Relay || rtt_ms >= 150.0 || loss_rate >= 0.03))
    {
        return Duration::from_millis(45); // ~22 Hz
    }
    if path == PathKind::Relay || degraded || loss_rate > 0.02 || rtt_ms >= 120.0 {
        return Duration::from_millis(33); // ~30 Hz
    }
    if rtt_ms >= 50.0 || loss_rate > 0.008 {
        return Duration::from_millis(20); // 50 Hz
    }
    Duration::from_millis(12) // ~83 Hz
}

// =============================================================================
// Host-side Decoupled Priority Input Dispatcher (offloads SendInput / helper IPC from Tokio)
// =============================================================================

enum HostPriorityCmd {
    Key {
        scancode: u16,
        extended: bool,
        pressed: bool,
    },
    MouseButton {
        display: Option<DisplayInfo>,
        coords: Option<(f32, f32)>,
        button: MouseBtn,
        pressed: bool,
    },
    UnicodeText(String),
    SystemShortcut(SystemShortcut),
    SetTopologyEpoch(u32),
    ReleaseAll {
        ack: Option<std::sync::mpsc::SyncSender<()>>,
    },
}

#[derive(Default)]
struct HostInputQueueState {
    priority: VecDeque<HostPriorityCmd>,
    latest_abs_move: Option<(DisplayInfo, f32, f32)>,
    pending_rel_dx: i32,
    pending_rel_dy: i32,
    pending_wheel_dx: i32,
    pending_wheel_dy: i32,
    stop: bool,
}

/// Runs all host OS input injection (`SendInput` / SYSTEM helper named-pipe IPC) on a dedicated
/// OS thread completely decoupled from Tokio async worker threads, with strict priority for
/// keys & clicks over coalesced mouse motion, plus an automatic stuck-key watchdog.
pub struct HostInputDispatcher {
    state: Arc<(Mutex<HostInputQueueState>, Condvar)>,
    stopped: AtomicBool,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

pub type InputErrorCallback = Arc<dyn Fn(&'static str, &RdError) + Send + Sync>;

impl HostInputDispatcher {
    pub fn start(
        mut injector: Box<dyn InputInjector>,
        watchdog_idle: Duration,
        on_error: InputErrorCallback,
    ) -> Self {
        let state = Arc::new((Mutex::new(HostInputQueueState::default()), Condvar::new()));
        let state_w = Arc::clone(&state);
        let handle = std::thread::Builder::new()
            .name("rd-session-input-disp".into())
            .spawn(move || {
                let mut last_watchdog = Instant::now();
                loop {
                    let (prio_opt, abs_opt, rel_opt, wheel_opt, should_stop) = {
                        let (lock, cv) = &*state_w;
                        let mut g = lock.lock();
                        while !g.stop
                            && g.priority.is_empty()
                            && g.latest_abs_move.is_none()
                            && g.pending_rel_dx == 0
                            && g.pending_rel_dy == 0
                            && g.pending_wheel_dx == 0
                            && g.pending_wheel_dy == 0
                        {
                            let _ = cv.wait_for(&mut g, Duration::from_millis(500));
                            if !g.stop
                                && g.priority.is_empty()
                                && g.latest_abs_move.is_none()
                                && g.pending_rel_dx == 0
                                && g.pending_rel_dy == 0
                                && g.pending_wheel_dx == 0
                                && g.pending_wheel_dy == 0
                            {
                                break;
                            }
                        }
                        if let Some(cmd) = g.priority.pop_front() {
                            let pre_abs = if matches!(
                                cmd,
                                HostPriorityCmd::Key { .. }
                                    | HostPriorityCmd::MouseButton { .. }
                                    | HostPriorityCmd::UnicodeText(_)
                            ) {
                                g.latest_abs_move.take()
                            } else {
                                None
                            };
                            (Some(cmd), pre_abs, None, None, false)
                        } else if g.stop {
                            (None, None, None, None, true)
                        } else {
                            let abs = g.latest_abs_move.take();
                            let rel = if g.pending_rel_dx != 0 || g.pending_rel_dy != 0 {
                                let v = (g.pending_rel_dx, g.pending_rel_dy);
                                g.pending_rel_dx = 0;
                                g.pending_rel_dy = 0;
                                Some(v)
                            } else {
                                None
                            };
                            let wheel = if g.pending_wheel_dx != 0 || g.pending_wheel_dy != 0 {
                                let v = (
                                    g.pending_wheel_dx.clamp(i16::MIN as i32, i16::MAX as i32)
                                        as i16,
                                    g.pending_wheel_dy.clamp(i16::MIN as i32, i16::MAX as i32)
                                        as i16,
                                );
                                g.pending_wheel_dx = 0;
                                g.pending_wheel_dy = 0;
                                Some(v)
                            } else {
                                None
                            };
                            (None, abs, rel, wheel, false)
                        }
                    };

                    if let Some(cmd) = prio_opt {
                        if let Some((disp, x_norm, y_norm)) = abs_opt {
                            if let Err(err) = injector.move_mouse_abs(&disp, x_norm, y_norm) {
                                (on_error)("move_mouse_abs", &err);
                            }
                        }
                        match cmd {
                            HostPriorityCmd::Key {
                                scancode,
                                extended,
                                pressed,
                            } => {
                                if let Err(err) = injector.key_event(scancode, extended, pressed) {
                                    (on_error)("key_event", &err);
                                }
                            }
                            HostPriorityCmd::MouseButton {
                                display,
                                coords,
                                button,
                                pressed,
                            } => {
                                if let Err(err) = injector.mouse_button_at(
                                    display.as_ref(),
                                    coords,
                                    button,
                                    pressed,
                                ) {
                                    (on_error)("mouse_button", &err);
                                }
                            }
                            HostPriorityCmd::UnicodeText(text) => {
                                if let Err(err) = injector.inject_unicode_text(&text) {
                                    (on_error)("unicode_text", &err);
                                }
                            }
                            HostPriorityCmd::SystemShortcut(sc) => {
                                if let Err(err) = injector.send_shortcut(sc) {
                                    (on_error)("system_shortcut", &err);
                                }
                            }
                            HostPriorityCmd::SetTopologyEpoch(ep) => {
                                injector.set_topology_epoch(ep);
                            }
                            HostPriorityCmd::ReleaseAll { ack } => {
                                let _ = injector.release_all_inputs();
                                if let Some(tx) = ack {
                                    let _ = tx.send(());
                                }
                            }
                        }
                        continue;
                    }

                    if should_stop {
                        let _ = injector.release_all_inputs();
                        break;
                    }

                    if let Some((disp, x_norm, y_norm)) = abs_opt {
                        if let Err(err) = injector.move_mouse_abs(&disp, x_norm, y_norm) {
                            (on_error)("move_mouse_abs", &err);
                        }
                    }
                    if let Some((dx, dy)) = rel_opt {
                        if let Err(err) = injector.move_mouse_rel(dx, dy) {
                            (on_error)("move_mouse_rel", &err);
                        }
                    }
                    if let Some((dx, dy)) = wheel_opt {
                        if let Err(err) = injector.mouse_wheel(dx, dy) {
                            (on_error)("mouse_wheel", &err);
                        }
                    }

                    // Watchdog: release stuck held keys/buttons if link stalls mid-press
                    if !watchdog_idle.is_zero()
                        && last_watchdog.elapsed() >= Duration::from_millis(500)
                    {
                        last_watchdog = Instant::now();
                        if let Ok(true) = injector.release_if_held_idle(watchdog_idle) {
                            warn!(
                                idle_secs = watchdog_idle.as_secs(),
                                "host stuck-input watchdog automatically released held remote inputs"
                            );
                        }
                    }
                }
            })
            .ok();

        Self {
            state,
            stopped: AtomicBool::new(false),
            worker: Mutex::new(handle),
        }
    }

    pub fn enqueue_key(&self, scancode: u16, extended: bool, pressed: bool) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        if g.priority.len() < 512 {
            g.priority.push_back(HostPriorityCmd::Key {
                scancode,
                extended,
                pressed,
            });
            cv.notify_one();
        }
    }

    pub fn enqueue_mouse_button(
        &self,
        display: Option<DisplayInfo>,
        coords: Option<(f32, f32)>,
        button: MouseBtn,
        pressed: bool,
    ) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        if g.priority.len() < 512 {
            g.priority.push_back(HostPriorityCmd::MouseButton {
                display,
                coords,
                button,
                pressed,
            });
            cv.notify_one();
        }
    }

    pub fn enqueue_unicode_text(&self, text: String) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        if g.priority.len() < 512 {
            g.priority.push_back(HostPriorityCmd::UnicodeText(text));
            cv.notify_one();
        }
    }

    pub fn enqueue_shortcut(&self, shortcut: SystemShortcut) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        if g.priority.len() < 512 {
            g.priority
                .push_back(HostPriorityCmd::SystemShortcut(shortcut));
            cv.notify_one();
        }
    }

    pub fn enqueue_mouse_abs(&self, display: DisplayInfo, x_norm: f32, y_norm: f32) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        g.latest_abs_move = Some((display, x_norm, y_norm));
        cv.notify_one();
    }

    pub fn enqueue_mouse_rel(&self, dx: i32, dy: i32) {
        if self.stopped.load(Ordering::Relaxed) || (dx == 0 && dy == 0) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        g.pending_rel_dx = g.pending_rel_dx.saturating_add(dx);
        g.pending_rel_dy = g.pending_rel_dy.saturating_add(dy);
        cv.notify_one();
    }

    pub fn enqueue_mouse_wheel(&self, dx: i16, dy: i16) {
        if self.stopped.load(Ordering::Relaxed) || (dx == 0 && dy == 0) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        g.pending_wheel_dx = g.pending_wheel_dx.saturating_add(dx as i32);
        g.pending_wheel_dy = g.pending_wheel_dy.saturating_add(dy as i32);
        cv.notify_one();
    }

    pub fn set_topology_epoch(&self, topology_epoch: u32) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (lock, cv) = &*self.state;
        let mut g = lock.lock();
        g.priority
            .push_back(HostPriorityCmd::SetTopologyEpoch(topology_epoch));
        cv.notify_one();
    }

    /// Clears any queued pending inputs and synchronously releases all held keys/mouse buttons
    /// on the host OS before returning (safe for permission revocation and teardown).
    pub fn release_all_sync(&self) {
        if self.stopped.load(Ordering::Relaxed) {
            return;
        }
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        {
            let (lock, cv) = &*self.state;
            let mut g = lock.lock();
            g.priority.clear();
            g.latest_abs_move = None;
            g.pending_rel_dx = 0;
            g.pending_rel_dy = 0;
            g.pending_wheel_dx = 0;
            g.pending_wheel_dy = 0;
            g.priority
                .push_back(HostPriorityCmd::ReleaseAll { ack: Some(tx) });
            cv.notify_one();
        }
        let _ = rx.recv_timeout(Duration::from_millis(1500));
    }

    /// Stops the dispatcher thread after releasing all held inputs.
    pub fn shutdown_sync(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        {
            let (lock, cv) = &*self.state;
            let mut g = lock.lock();
            g.priority.clear();
            g.latest_abs_move = None;
            g.pending_rel_dx = 0;
            g.pending_rel_dy = 0;
            g.pending_wheel_dx = 0;
            g.pending_wheel_dy = 0;
            g.stop = true;
            cv.notify_all();
        }
        if let Some(h) = self.worker.lock().take() {
            let _ = h.join();
        }
    }
}

impl Drop for HostInputDispatcher {
    fn drop(&mut self) {
        self.shutdown_sync();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn controller_input_bus_isolates_reliable_events_from_mouse_move_flood() {
        let (bus, mut rx) = ControllerInputBus::new(64, None);

        // Flood 2,000 MouseMoveAbs + 500 MouseMoveRel + 500 MouseWheel events
        for i in 1..=2000u64 {
            assert!(bus.push(ViewportInputEvent::MouseMoveAbs {
                display_numeric_id: 0,
                x_norm: (i as f32) / 2000.0,
                y_norm: 0.5,
                pointer_seq: i,
                topology_epoch: 1,
            }));
        }
        for _ in 0..500 {
            assert!(bus.push(ViewportInputEvent::MouseMoveRel { dx: 2, dy: -1 }));
            assert!(bus.push(ViewportInputEvent::MouseWheel { dx: 0, dy: 120 }));
        }

        // Critical key/click events MUST still enqueue with zero drops!
        assert!(bus.push(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        }));
        assert!(bus.push(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: false,
        }));
        assert!(bus.push(ViewportInputEvent::MouseButton {
            button: 0,
            pressed: true,
            display_numeric_id: 0,
            x_norm: 1.0,
            y_norm: 0.5,
            pointer_seq: 2001,
            topology_epoch: 1,
        }));

        // Verify latest-wins absolute coordinate preserved exact resting position (seq 2000)
        let latest_abs = rx.take_pending_abs().expect("must keep latest abs move");
        assert_eq!(latest_abs.pointer_seq, 2000);
        assert!((latest_abs.x_norm - 1.0).abs() < 1e-4);

        // Verify relative & wheel deltas accumulated cleanly
        assert_eq!(rx.take_pending_rel(), Some((1000, -500)));
        assert_eq!(rx.take_pending_wheel(), Some((0, i16::MAX)));

        // Verify all 3 discrete events arrived in exact order
        assert!(matches!(
            rx.reliable_rx.try_recv(),
            Ok(ViewportInputEvent::Key { pressed: true, .. })
        ));
        assert!(matches!(
            rx.reliable_rx.try_recv(),
            Ok(ViewportInputEvent::Key { pressed: false, .. })
        ));
        assert!(matches!(
            rx.reliable_rx.try_recv(),
            Ok(ViewportInputEvent::MouseButton { pressed: true, .. })
        ));
    }

    #[test]
    fn adaptive_motion_interval_scales_conservatively_on_narrow_and_relay_links() {
        assert_eq!(
            adaptive_motion_interval(PathKind::LanDirect, 5.0, 0.0, false, false),
            Duration::from_millis(12)
        );
        assert_eq!(
            adaptive_motion_interval(PathKind::Ipv4Direct, 70.0, 0.0, false, false),
            Duration::from_millis(20)
        );
        assert_eq!(
            adaptive_motion_interval(PathKind::Relay, 60.0, 0.0, false, false),
            Duration::from_millis(33)
        );
        assert_eq!(
            adaptive_motion_interval(PathKind::Ipv4Direct, 40.0, 0.0, true, false),
            Duration::from_millis(45)
        );
    }

    #[test]
    fn clear_stale_events_drains_both_reliable_and_coalesced_motion_tracks() {
        let (bus, mut rx) = ControllerInputBus::new(64, None);
        assert!(bus.push(ViewportInputEvent::Key {
            scancode: 0x1E,
            extended: false,
            pressed: true,
        }));
        assert!(bus.push(ViewportInputEvent::MouseMoveAbs {
            display_numeric_id: 0,
            x_norm: 0.5,
            y_norm: 0.5,
            pointer_seq: 10,
            topology_epoch: 1,
        }));
        assert!(bus.push(ViewportInputEvent::MouseWheel { dx: 0, dy: 120 }));

        rx.clear_stale_events();
        assert!(!rx.has_pending_motion());
        assert!(rx.take_pending_abs().is_none());
        assert!(rx.reliable_rx.try_recv().is_err());
    }
}
