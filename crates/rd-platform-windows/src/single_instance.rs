//! Session-local single-instance guard and background-window wake notifier.
//!
//! When the desktop client is running silently in the background (`--minimized` at login or
//! hidden on window close while unattended mode is active), launching `rd-desktop.exe` again
//! signals the existing primary instance via a Win32 Named Event so its main console window
//! pops back to the foreground instead of spawning a duplicate conflicting process.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

/// Computes a deterministic 64-bit FNV-1a fingerprint over a normalized data-directory key
/// so distinct `--data-dir` instances never collide while identical user profiles share one guard.
pub fn scope_fingerprint(scope: &str) -> String {
    let norm = scope.trim().replace('/', "\\").to_ascii_lowercase();
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub fn scope_fingerprint_for_path(data_dir: &Path) -> String {
    scope_fingerprint(&data_dir.to_string_lossy())
}

pub enum SingleInstanceOutcome {
    Primary(SingleInstanceGuard),
    SecondaryAlreadyRunning { notified_primary: bool },
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForMultipleObjects,
        EVENT_MODIFY_STATE,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct OwnedHandle(HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub struct SingleInstanceGuard {
        _mutex: OwnedHandle,
        activate_event: Arc<OwnedHandle>,
        stop_event: Arc<OwnedHandle>,
        stopped: Arc<AtomicBool>,
        listener: Mutex<Option<JoinHandle<()>>>,
    }

    impl SingleInstanceGuard {
        pub fn spawn_activation_listener<F>(&self, on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
            let mut slot = self.listener.lock().unwrap_or_else(|e| e.into_inner());
            if slot.is_some() {
                return;
            }
            let activate_ev = Arc::clone(&self.activate_event);
            let stop_ev = Arc::clone(&self.stop_event);
            let stopped = Arc::clone(&self.stopped);

            if let Ok(handle) = std::thread::Builder::new()
                .name("rd-single-instance-wake".into())
                .spawn(move || {
                    while !stopped.load(Ordering::Relaxed) {
                        let handles = [activate_ev.0, stop_ev.0];
                        let w = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                        if w == WAIT_OBJECT_0 && !stopped.load(Ordering::Relaxed) {
                            on_activate();
                        } else {
                            break;
                        }
                    }
                })
            {
                *slot = Some(handle);
            }
        }
    }

    impl Drop for SingleInstanceGuard {
        fn drop(&mut self) {
            self.stopped.store(true, Ordering::Release);
            unsafe {
                let _ = SetEvent(self.stop_event.0);
            }
            if let Some(h) = self
                .listener
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = h.join();
            }
        }
    }

    pub fn try_acquire_single_instance(
        scope: &str,
        notify_existing_on_conflict: bool,
    ) -> SingleInstanceOutcome {
        let fp = scope_fingerprint(scope);
        let mutex_name = format!("Local\\RemoteDesktopGuiMutex_{fp}");
        let event_name = format!("Local\\RemoteDesktopGuiWake_{fp}");
        let mutex_w = to_wide_null(&mutex_name);
        let event_w = to_wide_null(&event_name);

        let mutex_h = match unsafe { CreateMutexW(None, false, PCWSTR(mutex_w.as_ptr())) } {
            Ok(h) if !h.is_invalid() => h,
            _ => {
                // Fail-open if kernel object creation unexpectedly fails
                let dummy_act =
                    unsafe { CreateEventW(None, false, false, PCWSTR::null()) }.unwrap_or_default();
                let dummy_stop =
                    unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap_or_default();
                return SingleInstanceOutcome::Primary(SingleInstanceGuard {
                    _mutex: OwnedHandle(HANDLE::default()),
                    activate_event: Arc::new(OwnedHandle(dummy_act)),
                    stop_event: Arc::new(OwnedHandle(dummy_stop)),
                    stopped: Arc::new(AtomicBool::new(false)),
                    listener: Mutex::new(None),
                });
            }
        };

        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(mutex_h);
            }
            let mut notified = false;
            if notify_existing_on_conflict {
                if let Ok(ev) =
                    unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR(event_w.as_ptr())) }
                {
                    let ev_guard = OwnedHandle(ev);
                    notified = unsafe { SetEvent(ev_guard.0) }.is_ok();
                }
            }
            return SingleInstanceOutcome::SecondaryAlreadyRunning {
                notified_primary: notified,
            };
        }

        let activate_h = unsafe { CreateEventW(None, false, false, PCWSTR(event_w.as_ptr())) }
            .unwrap_or_default();
        let stop_h =
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.unwrap_or_default();

        SingleInstanceOutcome::Primary(SingleInstanceGuard {
            _mutex: OwnedHandle(mutex_h),
            activate_event: Arc::new(OwnedHandle(activate_h)),
            stop_event: Arc::new(OwnedHandle(stop_h)),
            stopped: Arc::new(AtomicBool::new(false)),
            listener: Mutex::new(None),
        })
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{try_acquire_single_instance, SingleInstanceGuard};

#[cfg(not(target_os = "windows"))]
mod stub_impl {
    use super::*;

    pub struct SingleInstanceGuard {
        _priv: (),
    }

    impl SingleInstanceGuard {
        pub fn spawn_activation_listener<F>(&self, _on_activate: F)
        where
            F: Fn() + Send + 'static,
        {
            let _ = self._priv;
        }
    }

    pub fn try_acquire_single_instance(
        _scope: &str,
        _notify_existing_on_conflict: bool,
    ) -> SingleInstanceOutcome {
        let _ = (AtomicBool::new(false), Ordering::Relaxed, Arc::new(()), Mutex::new(()));
        let _ = None::<JoinHandle<()>>;
        SingleInstanceOutcome::Primary(SingleInstanceGuard { _priv: () })
    }
}

#[cfg(not(target_os = "windows"))]
pub use stub_impl::{try_acquire_single_instance, SingleInstanceGuard};

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    #[test]
    fn scope_fingerprint_normalizes_slashes_and_case() {
        assert_eq!(
            scope_fingerprint(r"C:\Users\Alice\AppData\Local\com.remotedesktop.iroh"),
            scope_fingerprint("c:/users/alice/appdata/local/COM.REMOTEDESKTOP.IROH")
        );
        assert_ne!(
            scope_fingerprint(r"C:\DataA"),
            scope_fingerprint(r"C:\DataB")
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn secondary_instance_wakes_primary_listener_and_cleans_up_on_drop() {
        let scope = format!(
            "rd-unit-test-single-instance-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        );
        let woken = Arc::new(AtomicUsize::new(0));

        let primary = match try_acquire_single_instance(&scope, true) {
            SingleInstanceOutcome::Primary(g) => g,
            SingleInstanceOutcome::SecondaryAlreadyRunning { .. } => {
                panic!("expected primary acquisition")
            }
        };
        let woken_c = Arc::clone(&woken);
        primary.spawn_activation_listener(move || {
            woken_c.fetch_add(1, Ordering::SeqCst);
        });

        match try_acquire_single_instance(&scope, true) {
            SingleInstanceOutcome::SecondaryAlreadyRunning { notified_primary } => {
                assert!(notified_primary);
            }
            SingleInstanceOutcome::Primary(_) => panic!("expected secondary conflict"),
        }

        for _ in 0..40 {
            if woken.load(Ordering::SeqCst) >= 1 {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(woken.load(Ordering::SeqCst), 1);

        // Dropping primary releases kernel mutex cleanly so a fresh primary can acquire it
        drop(primary);
        match try_acquire_single_instance(&scope, true) {
            SingleInstanceOutcome::Primary(g2) => drop(g2),
            SingleInstanceOutcome::SecondaryAlreadyRunning { .. } => {
                panic!("expected fresh primary after previous guard dropped")
            }
        }
    }
}
