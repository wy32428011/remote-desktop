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

#[cfg(target_os = "windows")]
const DESKTOP_READOBJECTS: u32 = 0x0001;
#[cfg(target_os = "windows")]
const DESKTOP_CREATEWINDOW: u32 = 0x0002;
#[cfg(target_os = "windows")]
const DESKTOP_CREATEMENU: u32 = 0x0004;
#[cfg(target_os = "windows")]
const DESKTOP_HOOKCONTROL: u32 = 0x0008;
#[cfg(target_os = "windows")]
const DESKTOP_JOURNALRECORD: u32 = 0x0010;
#[cfg(target_os = "windows")]
const DESKTOP_JOURNALPLAYBACK: u32 = 0x0020;
#[cfg(target_os = "windows")]
const DESKTOP_ENUMERATE: u32 = 0x0040;
#[cfg(target_os = "windows")]
const DESKTOP_WRITEOBJECTS: u32 = 0x0080;
#[cfg(target_os = "windows")]
const DESKTOP_SWITCHDESKTOP: u32 = 0x0100;
#[cfg(target_os = "windows")]
const DESKTOP_ALL_ACCESS: u32 = DESKTOP_READOBJECTS
    | DESKTOP_CREATEWINDOW
    | DESKTOP_CREATEMENU
    | DESKTOP_HOOKCONTROL
    | DESKTOP_JOURNALRECORD
    | DESKTOP_JOURNALPLAYBACK
    | DESKTOP_ENUMERATE
    | DESKTOP_WRITEOBJECTS
    | DESKTOP_SWITCHDESKTOP;
#[cfg(target_os = "windows")]
const MAXIMUM_ALLOWED: u32 = 0x0200_0000;

/// Attaches a worker thread (capture/input) to the active Windows input desktop.
///
/// MUST request `DESKTOP_JOURNALPLAYBACK` (`0x0020`) / `DESKTOP_ALL_ACCESS` (`0x01FF`):
/// calling `SetThreadDesktop` with a handle opened without `DESKTOP_JOURNALPLAYBACK`
/// causes subsequent `SendInput` calls on this thread to fail with `ERROR_ACCESS_DENIED (5)`
/// even when the host process is running elevated as Administrator.
pub fn attach_active_input_desktop() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        let masks = [
            DESKTOP_ALL_ACCESS,
            MAXIMUM_ALLOWED,
            DESKTOP_READOBJECTS
                | DESKTOP_WRITEOBJECTS
                | DESKTOP_ENUMERATE
                | DESKTOP_SWITCHDESKTOP
                | DESKTOP_JOURNALPLAYBACK
                | DESKTOP_HOOKCONTROL,
        ];
        for mask in masks {
            if let Ok(hdesk) =
                OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(mask))
            {
                let ok = SetThreadDesktop(hdesk).is_ok();
                let _ = CloseDesktop(hdesk);
                if ok {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}
