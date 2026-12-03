#[cfg(target_os = "windows")]
use windows::Win32::{
    Foundation::{CloseHandle, GetLastError, ERROR_ACCESS_DENIED, HANDLE},
    Security::{
        GetTokenInformation, IsWellKnownSid, TokenUser, WinLocalSystemSid, TOKEN_QUERY,
        TOKEN_USER,
    },
    System::{
        Power::{SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED},
        StationsAndDesktops::{
            CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
            SetThreadDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, UOI_NAME,
        },
        Threading::{GetCurrentProcess, GetCurrentThreadId, OpenProcessToken},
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopAttachOutcome {
    /// Thread was already attached to the active input desktop (name reported).
    Unchanged(String),
    /// Thread successfully switched to a different active input desktop (e.g. `Default` <-> `Winlogon`).
    Switched(String),
    /// `OpenInputDesktop` failed with `ERROR_ACCESS_DENIED` (typically Windows Secure Desktop / Winlogon
    /// when the current process is not running as `NT AUTHORITY\SYSTEM`).
    AccessDenied,
    /// Desktop query/attach failed with another Win32 error code.
    Failed(u32),
}

impl DesktopAttachOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Unchanged(_) | Self::Switched(_))
    }

    pub fn desktop_name(&self) -> Option<&str> {
        match self {
            Self::Unchanged(n) | Self::Switched(n) => Some(n.as_str()),
            _ => None,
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

#[cfg(target_os = "windows")]
unsafe fn read_desktop_name(hdesk: HDESK) -> Option<String> {
    if hdesk.is_invalid() {
        return None;
    }
    let mut buf = [0u16; 128];
    let mut needed = 0u32;
    let ok = GetUserObjectInformationW(
        HANDLE(hdesk.0),
        UOI_NAME,
        Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
        (buf.len() * std::mem::size_of::<u16>()) as u32,
        Some(&mut needed),
    )
    .is_ok();
    if !ok {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let s = String::from_utf16_lossy(&buf[..end]);
    if s.is_empty() {
        None
    } else {
        Some(s)
    }
}

/// Returns the name of the desktop currently assigned to the calling thread (e.g. `"Default"`, `"Winlogon"`).
pub fn current_thread_desktop_name() -> Option<String> {
    #[cfg(target_os = "windows")]
    unsafe {
        let hdesk = GetThreadDesktop(GetCurrentThreadId()).ok()?;
        read_desktop_name(hdesk)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Some("Default".to_string())
    }
}

/// Queries the name of the active Windows input desktop without changing the calling thread's desktop.
/// Returns `Ok(name)` when accessible, `Err(5)` (`ERROR_ACCESS_DENIED`) when an inaccessible
/// secure desktop (such as `Winlogon`) is active for a non-SYSTEM token.
pub fn active_input_desktop_name() -> std::result::Result<String, u32> {
    #[cfg(target_os = "windows")]
    unsafe {
        let masks = [
            DESKTOP_READOBJECTS | DESKTOP_SWITCHDESKTOP,
            DESKTOP_READOBJECTS,
            MAXIMUM_ALLOWED,
        ];
        let mut last_err = 0u32;
        for mask in masks {
            match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(mask)) {
                Ok(hdesk) => {
                    let name = read_desktop_name(hdesk).unwrap_or_else(|| "Unknown".to_string());
                    let _ = CloseDesktop(hdesk);
                    return Ok(name);
                }
                Err(_) => {
                    last_err = GetLastError().0;
                }
            }
        }
        Err(last_err)
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok("Default".to_string())
    }
}

/// Returns `true` when the active desktop appears to be a Windows Secure Desktop (`Winlogon` /
/// Lock Screen / Login Screen / UAC / Screen-saver) rather than the normal interactive `Default` desktop.
pub fn is_secure_desktop_likely_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        match active_input_desktop_name() {
            Ok(name) => !name.eq_ignore_ascii_case("Default"),
            Err(code) => code == ERROR_ACCESS_DENIED.0,
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Returns `true` when the current process runs under `NT AUTHORITY\SYSTEM` (`S-1-5-18`).
pub fn is_running_as_system() -> bool {
    #[cfg(target_os = "windows")]
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut needed = 0u32;
        let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
        if needed == 0 {
            let _ = CloseHandle(token);
            return false;
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
            needed,
            &mut needed,
        )
        .is_ok();
        let _ = CloseHandle(token);
        if !ok || buf.len() < std::mem::size_of::<TOKEN_USER>() {
            return false;
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        IsWellKnownSid(tu.User.Sid, WinLocalSystemSid).as_bool()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Signals Windows to wake a sleeping monitor / reset display idle timer (e.g., on remote connect at Lock Screen).
pub fn wake_display_if_asleep() {
    #[cfg(target_os = "windows")]
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
}

/// Attaches a worker thread (capture/input) to the active Windows input desktop only when needed,
/// returning whether the desktop changed, stayed unchanged, or denied access.
///
/// MUST request `DESKTOP_JOURNALPLAYBACK` (`0x0020`) / `DESKTOP_ALL_ACCESS` (`0x01FF`):
/// calling `SetThreadDesktop` with a handle opened without `DESKTOP_JOURNALPLAYBACK`
/// causes subsequent `SendInput` calls on this thread to fail with `ERROR_ACCESS_DENIED (5)`
/// even when the host process is running elevated as Administrator.
pub fn attach_active_input_desktop_if_changed(force_set: bool) -> DesktopAttachOutcome {
    #[cfg(target_os = "windows")]
    unsafe {
        let current_name = current_thread_desktop_name();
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
        let mut last_err = 0u32;
        for mask in masks {
            match OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_ACCESS_FLAGS(mask)) {
                Ok(hdesk) => {
                    let target_name =
                        read_desktop_name(hdesk).unwrap_or_else(|| "Unknown".to_string());
                    if !force_set
                        && current_name
                            .as_deref()
                            .is_some_and(|cur| cur.eq_ignore_ascii_case(&target_name))
                    {
                        let _ = CloseDesktop(hdesk);
                        return DesktopAttachOutcome::Unchanged(target_name);
                    }
                    let ok = SetThreadDesktop(hdesk).is_ok();
                    let set_err = if ok { 0 } else { GetLastError().0 };
                    let _ = CloseDesktop(hdesk);
                    if ok {
                        return if current_name
                            .as_deref()
                            .is_some_and(|cur| cur.eq_ignore_ascii_case(&target_name))
                        {
                            DesktopAttachOutcome::Unchanged(target_name)
                        } else {
                            DesktopAttachOutcome::Switched(target_name)
                        };
                    }
                    last_err = set_err;
                }
                Err(_) => {
                    last_err = GetLastError().0;
                }
            }
        }
        if last_err == ERROR_ACCESS_DENIED.0 {
            DesktopAttachOutcome::AccessDenied
        } else {
            DesktopAttachOutcome::Failed(last_err)
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = force_set;
        DesktopAttachOutcome::Unchanged("Default".to_string())
    }
}

/// Attaches a worker thread (capture/input) to the active Windows input desktop.
pub fn attach_active_input_desktop() -> bool {
    attach_active_input_desktop_if_changed(true).is_ok()
}
