//! Windows unattended anti-sleep & network keep-awake guard using documented Win32
//! `SetThreadExecutionState` on a dedicated owner thread.
//!
//! Because `SetThreadExecutionState(ES_CONTINUOUS | ...)` is strictly per-thread in Win32,
//! `PowerAwakeGuard` pins all continuous execution-state requests to a single background OS thread
//! and deterministically restores `ES_CONTINUOUS` when unattended mode is off and no session is active,
//! or when the guard is dropped.

use serde::{Deserialize, Serialize};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{debug, warn};

pub const FLAG_ES_CONTINUOUS: u32 = 0x8000_0000;
pub const FLAG_ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
pub const FLAG_ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
pub const FLAG_ES_AWAYMODE_REQUIRED: u32 = 0x0000_0040;

const IDLE_REFRESH_INTERVAL: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PowerAwakeStatus {
    pub active: bool,
    pub keep_system_awake: bool,
    pub keep_display_awake: bool,
    pub away_mode_active: bool,
    pub execution_flags: u32,
    pub reason: String,
}

impl Default for PowerAwakeStatus {
    fn default() -> Self {
        Self {
            active: false,
            keep_system_awake: false,
            keep_display_awake: false,
            away_mode_active: false,
            execution_flags: FLAG_ES_CONTINUOUS,
            reason: "未启用（遵循系统默认电源策略）".to_string(),
        }
    }
}

/// Computes the requested `EXECUTION_STATE` bitmask for `SetThreadExecutionState`.
pub fn compute_execution_state_flags(
    keep_system_awake: bool,
    keep_display_awake: bool,
    include_away_mode: bool,
) -> u32 {
    let mut flags = FLAG_ES_CONTINUOUS;
    if keep_system_awake || keep_display_awake {
        flags |= FLAG_ES_SYSTEM_REQUIRED;
        if include_away_mode {
            flags |= FLAG_ES_AWAYMODE_REQUIRED;
        }
    }
    if keep_display_awake {
        flags |= FLAG_ES_DISPLAY_REQUIRED;
    }
    flags
}

#[cfg(target_os = "windows")]
fn apply_thread_execution_state(
    keep_system_awake: bool,
    keep_display_awake: bool,
) -> (u32, bool) {
    use windows::Win32::System::Power::{SetThreadExecutionState, EXECUTION_STATE};

    if !keep_system_awake && !keep_display_awake {
        unsafe {
            let prev = SetThreadExecutionState(EXECUTION_STATE(FLAG_ES_CONTINUOUS));
            if prev.0 == 0 {
                warn!("SetThreadExecutionState(ES_CONTINUOUS) returned 0");
            }
        }
        return (FLAG_ES_CONTINUOUS, false);
    }

    let preferred = compute_execution_state_flags(keep_system_awake, keep_display_awake, true);
    let prev = unsafe { SetThreadExecutionState(EXECUTION_STATE(preferred)) };
    if prev.0 != 0 {
        return (preferred, true);
    }

    // Some Windows SKUs / Modern Standby policies reject `ES_AWAYMODE_REQUIRED`;
    // cleanly fall back to `ES_CONTINUOUS | ES_SYSTEM_REQUIRED (| ES_DISPLAY_REQUIRED)`.
    let fallback = compute_execution_state_flags(keep_system_awake, keep_display_awake, false);
    let prev_fb = unsafe { SetThreadExecutionState(EXECUTION_STATE(fallback)) };
    if prev_fb.0 == 0 {
        warn!(
            flags = format_args!("0x{fallback:08x}"),
            "SetThreadExecutionState fallback returned 0"
        );
    } else {
        debug!("SetThreadExecutionState fell back without ES_AWAYMODE_REQUIRED");
    }
    (fallback, false)
}

#[cfg(not(target_os = "windows"))]
fn apply_thread_execution_state(
    keep_system_awake: bool,
    keep_display_awake: bool,
) -> (u32, bool) {
    let active = keep_system_awake || keep_display_awake;
    let flags = compute_execution_state_flags(keep_system_awake, keep_display_awake, active);
    (flags, active)
}

#[cfg(target_os = "windows")]
fn pulse_wake_display_on_thread() {
    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };
    unsafe {
        let _ = SetThreadExecutionState(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED);
    }
}

#[cfg(not(target_os = "windows"))]
fn pulse_wake_display_on_thread() {}

struct GuardInner {
    desired_system: bool,
    desired_display: bool,
    desired_reason: String,
    pulse_display: bool,
    shutdown: bool,
    target_gen: u64,
    applied_gen: u64,
    status: PowerAwakeStatus,
}

/// Thread-safe, RAII-cleaned Windows execution-state controller preventing unintended system sleep
/// (and NIC power-down disconnects) while unattended access or a remote session is active.
pub struct PowerAwakeGuard {
    shared: Arc<(Mutex<GuardInner>, Condvar)>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Default for PowerAwakeGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl PowerAwakeGuard {
    pub fn new() -> Self {
        let initial_status = PowerAwakeStatus::default();
        let inner = GuardInner {
            desired_system: false,
            desired_display: false,
            desired_reason: initial_status.reason.clone(),
            pulse_display: false,
            shutdown: false,
            target_gen: 0,
            applied_gen: 0,
            status: initial_status,
        };
        let shared = Arc::new((Mutex::new(inner), Condvar::new()));
        let worker_shared = Arc::clone(&shared);

        let handle = std::thread::Builder::new()
            .name("rd-power-awake-guard".into())
            .spawn(move || run_power_worker(worker_shared))
            .expect("failed to spawn rd-power-awake-guard thread");

        Self {
            shared,
            worker: Mutex::new(Some(handle)),
        }
    }

    /// Updates the execution-state policy and waits synchronously for the dedicated owner thread
    /// to apply `SetThreadExecutionState`.
    pub fn set_policy(
        &self,
        keep_system_awake: bool,
        keep_display_awake: bool,
        reason: impl Into<String>,
    ) -> PowerAwakeStatus {
        self.update_internal(keep_system_awake, keep_display_awake, false, reason.into())
    }

    /// Synchronizes power-awake state from runtime unattended & active-session flags.
    ///
    /// - Active session: keeps system awake and optionally keeps/wakes display.
    /// - Unattended standby (no active session): keeps system & NIC awake (`ES_SYSTEM_REQUIRED | ES_AWAYMODE_REQUIRED`),
    ///   while allowing the physical monitor to turn off normally to save power.
    /// - Neither active: restores `ES_CONTINUOUS` so Windows power management works normally.
    pub fn sync_for_runtime(
        &self,
        unattended_prevent_sleep: bool,
        has_active_session: bool,
        keep_display_for_session: bool,
    ) -> PowerAwakeStatus {
        if has_active_session {
            let reason = if keep_display_for_session {
                "远程会话活跃中（系统防休眠 + 显示器常亮保活）"
            } else {
                "远程会话活跃中（系统与网卡防休眠保活）"
            };
            self.update_internal(
                true,
                keep_display_for_session,
                keep_display_for_session,
                reason.to_string(),
            )
        } else if unattended_prevent_sleep {
            self.update_internal(
                true,
                false,
                false,
                "无人值守待命守护中（阻止系统睡眠断网，允许显示器正常息屏）".to_string(),
            )
        } else {
            self.update_internal(
                false,
                false,
                false,
                "未启用（遵循系统默认电源策略）".to_string(),
            )
        }
    }

    /// Sends a one-shot `ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED` pulse to wake a sleeping monitor.
    pub fn wake_display_pulse(&self) {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.shutdown {
            return;
        }
        g.pulse_display = true;
        g.target_gen = g.target_gen.wrapping_add(1);
        let wait_gen = g.target_gen;
        cvar.notify_all();
        while !g.shutdown && g.applied_gen < wait_gen {
            g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Releases all continuous power requests, restoring normal Windows sleep behavior (`ES_CONTINUOUS`).
    pub fn release(&self) -> PowerAwakeStatus {
        self.set_policy(false, false, "未启用（已释放防休眠电源请求）")
    }

    /// Queries the current authoritative execution-state snapshot.
    pub fn status(&self) -> PowerAwakeStatus {
        let (lock, _) = &*self.shared;
        lock.lock()
            .unwrap_or_else(|e| e.into_inner())
            .status
            .clone()
    }

    fn update_internal(
        &self,
        keep_system: bool,
        keep_display: bool,
        pulse_on_enable_display: bool,
        reason: String,
    ) -> PowerAwakeStatus {
        let (lock, cvar) = &*self.shared;
        let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
        if g.shutdown {
            return g.status.clone();
        }
        let sys_effective = keep_system || keep_display;
        let newly_enabling_display = keep_display && !g.status.keep_display_awake;

        if g.desired_system == sys_effective
            && g.desired_display == keep_display
            && g.desired_reason == reason
            && g.applied_gen == g.target_gen
            && !(pulse_on_enable_display && newly_enabling_display)
        {
            return g.status.clone();
        }

        g.desired_system = sys_effective;
        g.desired_display = keep_display;
        g.desired_reason = reason;
        if pulse_on_enable_display && newly_enabling_display {
            g.pulse_display = true;
        }
        g.target_gen = g.target_gen.wrapping_add(1);
        let wait_gen = g.target_gen;
        cvar.notify_all();

        while !g.shutdown && g.applied_gen < wait_gen {
            g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
        }
        g.status.clone()
    }
}

impl Drop for PowerAwakeGuard {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.shutdown = true;
            g.desired_system = false;
            g.desired_display = false;
            cvar.notify_all();
        }
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

fn run_power_worker(shared: Arc<(Mutex<GuardInner>, Condvar)>) {
    let (lock, cvar) = &*shared;
    let mut last_applied_sys = false;
    let mut last_applied_disp = false;

    loop {
        let (want_sys, want_disp, want_pulse, reason, gen, shutting_down) = {
            let g = lock.lock().unwrap_or_else(|e| e.into_inner());
            (
                g.desired_system,
                g.desired_display,
                g.pulse_display,
                g.desired_reason.clone(),
                g.target_gen,
                g.shutdown,
            )
        };

        if shutting_down {
            if last_applied_sys || last_applied_disp {
                let _ = apply_thread_execution_state(false, false);
            }
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            g.status = PowerAwakeStatus::default();
            g.applied_gen = g.target_gen;
            cvar.notify_all();
            break;
        }

        if want_pulse {
            pulse_wake_display_on_thread();
        }

        let (flags, away_active) = apply_thread_execution_state(want_sys, want_disp);
        last_applied_sys = want_sys;
        last_applied_disp = want_disp;
        let is_active = want_sys || want_disp;

        {
            let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
            if want_pulse {
                g.pulse_display = false;
            }
            g.status = PowerAwakeStatus {
                active: is_active,
                keep_system_awake: want_sys,
                keep_display_awake: want_disp,
                away_mode_active: away_active,
                execution_flags: flags,
                reason,
            };
            if g.applied_gen < gen {
                g.applied_gen = gen;
            }
            cvar.notify_all();

            if g.shutdown {
                continue;
            }
            if g.applied_gen == g.target_gen && !g.pulse_display {
                if is_active {
                    let (ng, _) = cvar
                        .wait_timeout(g, IDLE_REFRESH_INTERVAL)
                        .unwrap_or_else(|e| e.into_inner());
                    drop(ng);
                } else {
                    let ng = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                    drop(ng);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn computes_expected_execution_state_bitmasks() {
        assert_eq!(
            compute_execution_state_flags(false, false, false),
            FLAG_ES_CONTINUOUS
        );
        assert_eq!(
            compute_execution_state_flags(false, false, true),
            FLAG_ES_CONTINUOUS
        );
        assert_eq!(
            compute_execution_state_flags(true, false, true),
            FLAG_ES_CONTINUOUS | FLAG_ES_SYSTEM_REQUIRED | FLAG_ES_AWAYMODE_REQUIRED
        );
        assert_eq!(
            compute_execution_state_flags(true, true, true),
            FLAG_ES_CONTINUOUS
                | FLAG_ES_SYSTEM_REQUIRED
                | FLAG_ES_DISPLAY_REQUIRED
                | FLAG_ES_AWAYMODE_REQUIRED
        );
        assert_eq!(
            compute_execution_state_flags(true, false, false),
            FLAG_ES_CONTINUOUS | FLAG_ES_SYSTEM_REQUIRED
        );
    }

    #[test]
    fn guard_transitions_across_threads_and_releases_cleanly() {
        let guard = Arc::new(PowerAwakeGuard::new());
        let init = guard.status();
        assert!(!init.active);
        assert_eq!(init.execution_flags, FLAG_ES_CONTINUOUS);

        // Enable unattended standby anti-sleep
        let st_unattended = guard.sync_for_runtime(true, false, true);
        assert!(st_unattended.active);
        assert!(st_unattended.keep_system_awake);
        assert!(!st_unattended.keep_display_awake);
        assert_ne!(
            st_unattended.execution_flags & FLAG_ES_SYSTEM_REQUIRED,
            0
        );

        // Escalate to active session with display awake from another thread
        let g2 = Arc::clone(&guard);
        let st_session = std::thread::spawn(move || {
            g2.wake_display_pulse();
            g2.sync_for_runtime(true, true, true)
        })
        .join()
        .expect("worker thread join");

        assert!(st_session.active);
        assert!(st_session.keep_system_awake);
        assert!(st_session.keep_display_awake);
        assert_ne!(st_session.execution_flags & FLAG_ES_DISPLAY_REQUIRED, 0);

        // Session ends while unattended remains on -> drops display requirement, keeps system awake
        let st_back_to_standby = guard.sync_for_runtime(true, false, true);
        assert!(st_back_to_standby.active);
        assert!(st_back_to_standby.keep_system_awake);
        assert!(!st_back_to_standby.keep_display_awake);
        assert_eq!(
            st_back_to_standby.execution_flags & FLAG_ES_DISPLAY_REQUIRED,
            0
        );

        // Unattended turned off with no session -> restores ES_CONTINUOUS
        let st_off = guard.sync_for_runtime(false, false, true);
        assert!(!st_off.active);
        assert!(!st_off.keep_system_awake);
        assert!(!st_off.keep_display_awake);
        assert_eq!(st_off.execution_flags, FLAG_ES_CONTINUOUS);

        drop(guard);
    }
}
