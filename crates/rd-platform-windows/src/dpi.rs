#[cfg(target_os = "windows")]
use windows::Win32::{
    System::StationsAndDesktops::{
        CloseDesktop, OpenInputDesktop, SetThreadDesktop, DESKTOP_ACCESS_FLAGS,
        DESKTOP_CONTROL_FLAGS,
    },
    UI::HiDpi::{
        SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
    },
};

pub struct ThreadDpiGuard {
    #[cfg(target_os = "windows")]
    prev: DPI_AWARENESS_CONTEXT,
}

impl ThreadDpiGuard {
    pub fn enter_per_monitor_v2() -> Self {
        #[cfg(target_os = "windows")]
        {
            let prev = unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            };
            Self { prev }
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self {}
        }
    }
}

impl Drop for ThreadDpiGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "windows")]
        {
            if !self.prev.is_invalid() {
                unsafe {
                    let _ = SetThreadDpiAwarenessContext(self.prev);
                }
            }
        }
    }
}

/// Attaches a worker thread (capture/input) to the active Windows input desktop.
pub fn attach_active_input_desktop() {
    #[cfg(target_os = "windows")]
    unsafe {
        if let Ok(hdesk) = OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x0001 | 0x0080 | 0x0040 | 0x0100),
        ) {
            let _ = SetThreadDesktop(hdesk);
            let _ = CloseDesktop(hdesk);
        }
    }
}
