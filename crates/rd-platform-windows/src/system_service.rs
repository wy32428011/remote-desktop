//! Windows `LocalSystem` privileged helper service (`RemoteDesktopSystemHelper`),
//! active-console-session SYSTEM worker spawner (`CreateProcessAsUserW` + `TokenSessionId`),
//! `SendSAS` (Ctrl+Alt+Del) dispatcher, and authenticated local Named Pipe + Shared Memory IPC.
//!
//! Uses only documented Windows SCM, WTS, WinSta0/Desktop, Named Pipe, and SAS APIs.

#[cfg(target_os = "windows")]
use anyhow::Context;
use anyhow::{anyhow, Result};
use rd_core::DisplayInfo;
use serde::{Deserialize, Serialize};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

pub const SYSTEM_SERVICE_NAME: &str = "RemoteDesktopSystemHelper";
pub const SYSTEM_SERVICE_DISPLAY_NAME: &str = "RemoteDesktop System Security Desktop Service";
pub const SYSTEM_SERVICE_DESCRIPTION: &str =
    "为 RemoteDesktop 提供 Windows 锁屏/登录密码界面、UAC 安全桌面及高权限窗口的画面采集与键鼠注入支持。";
pub const HELPER_PIPE_NAME: &str = r"\\.\pipe\RemoteDesktopSystemHelperV1";
pub const SAS_PIPE_NAME: &str = r"\\.\pipe\RemoteDesktopSystemSasV1";
pub const MAX_IPC_MESSAGE_BYTES: usize = 64 * 1024;
pub const MAX_INPUT_BATCH_ITEMS: usize = 256;
pub const MAX_SHM_FRAME_BYTES: usize = 64 * 1024 * 1024; // supports up to 4K+ BGRA safely

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemServiceStatus {
    pub installed: bool,
    pub running: bool,
    pub helper_connected: bool,
    pub running_as_system: bool,
    pub binary_matches_current: bool,
    pub service_name: String,
    pub message: String,
}

impl Default for SystemServiceStatus {
    fn default() -> Self {
        Self {
            installed: false,
            running: false,
            helper_connected: false,
            running_as_system: crate::dpi::is_running_as_system(),
            binary_matches_current: false,
            service_name: SYSTEM_SERVICE_NAME.to_string(),
            message: "未安装系统权限服务".to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HelperInputItem {
    Mouse {
        dx: i32,
        dy: i32,
        mouse_data: u32,
        flags: u32,
    },
    Key {
        vk: u16,
        scan: u16,
        flags: u32,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HelperRequest {
    Ping,
    GetVirtualDesktop,
    SendInputs { items: Vec<HelperInputItem> },
    LockWorkstation,
    SendSas,
    WakeDisplay,
    CaptureStart { display_id: Option<String> },
    CaptureFrame { force: bool, timeout_ms: u32 },
    CaptureSwitchDisplay { display_id: String },
    CaptureStop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum HelperResponse {
    Pong {
        session_id: u32,
        running_as_system: bool,
        desktop_name: String,
        pid: u32,
    },
    VirtualDesktop {
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    },
    Ok,
    Error {
        message: String,
    },
    CaptureStarted {
        shm_name: String,
        shm_size: u64,
        display: DisplayInfo,
        desktop_name: String,
    },
    CaptureFrameResult {
        has_frame: bool,
        desktop_is_default: bool,
        desktop_name: String,
        width: u32,
        height: u32,
        stride: u32,
        timestamp_us: u64,
        display_numeric_id: u32,
        dirty_area_ratio: f32,
        shm_name: Option<String>,
        shm_size: u64,
    },
}

#[derive(Debug, Clone)]
pub struct HelperClientIdentity {
    pub pid: u32,
    pub session_id: u32,
    pub user_sid: Option<String>,
    pub exe_path: String,
}

pub trait HelperConnectionHandler: Send {
    fn handle(&mut self, req: HelperRequest) -> HelperResponse;
}

/// Normalizes a Windows executable path for strict case-insensitive image-path verification.
pub fn normalize_windows_exe_path(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches('"');
    let without_verbatim = trimmed.strip_prefix(r"\\?\").unwrap_or(trimmed);
    without_verbatim.replace('/', "\\").to_ascii_lowercase()
}

/// Parses the executable image path out of a Windows SCM `lpBinaryPathName` command line.
pub fn extract_exe_from_service_cmdline(cmdline: &str) -> String {
    let trimmed = cmdline.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
        return rest.to_string();
    }
    trimmed
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_string()
}

/// Selects the target interactive Windows session ID (never Session 0) for `--session-helper`.
///
/// `enumerated` contains `(session_id, wts_connect_state)` pairs where `0 == WTSActive`
/// and `1 == WTSConnected`.
///
/// Priority:
/// 1. Any non-zero session currently in `WTSActive (0)` ( preferring `console_sid` if multiple match).
/// 2. `console_sid` when valid (`!= 0 && != u32::MAX`) and not known to be down/listening.
/// 3. Any non-zero session in `WTSConnected (1)` (e.g. freshly created Winlogon greeting session).
pub fn select_target_session_id(console_sid: u32, enumerated: &[(u32, i32)]) -> Option<u32> {
    const WTS_ACTIVE: i32 = 0;
    const WTS_CONNECTED: i32 = 1;
    const WTS_LISTEN: i32 = 6;
    const WTS_DOWN: i32 = 8;
    const WTS_INIT: i32 = 9;

    let valid_console = console_sid != 0 && console_sid != u32::MAX;

    if valid_console
        && enumerated
            .iter()
            .any(|&(sid, st)| sid == console_sid && st == WTS_ACTIVE)
    {
        return Some(console_sid);
    }

    if let Some(&(active_sid, _)) = enumerated
        .iter()
        .find(|&&(sid, st)| sid != 0 && sid != u32::MAX && st == WTS_ACTIVE)
    {
        return Some(active_sid);
    }

    if valid_console {
        let unusable = enumerated.iter().any(|&(sid, st)| {
            sid == console_sid && matches!(st, WTS_LISTEN | WTS_DOWN | WTS_INIT)
        });
        if !unusable {
            return Some(console_sid);
        }
    }

    if let Some(&(connected_sid, _)) = enumerated
        .iter()
        .find(|&&(sid, st)| sid != 0 && sid != u32::MAX && st == WTS_CONNECTED)
    {
        return Some(connected_sid);
    }

    None
}

#[cfg(target_os = "windows")]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use std::time::{Duration, Instant};
    use tracing::{debug, info, warn};
    use windows::core::{w, PCSTR, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
        ERROR_MORE_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, ERROR_SERVICE_ALREADY_RUNNING,
        ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_NOT_ACTIVE, GENERIC_READ, GENERIC_WRITE,
        HANDLE, HLOCAL, INVALID_HANDLE_VALUE, LUID, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows::Win32::Security::{
        AdjustTokenPrivileges, DuplicateTokenEx, GetTokenInformation, LookupPrivilegeValueW,
        SetTokenInformation, SecurityImpersonation, TokenPrimary, TokenSessionId, TokenUIAccess,
        TokenUser, LUID_AND_ATTRIBUTES, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES,
        SE_PRIVILEGE_ENABLED, TOKEN_ACCESS_MASK, TOKEN_ADJUST_DEFAULT, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_ADJUST_SESSIONID, TOKEN_ALL_ACCESS, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateFileW, FlushFileBuffers, ReadFile, WriteFile, FILE_FLAGS_AND_ATTRIBUTES,
        FILE_FLAG_OVERLAPPED, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_DUPLEX,
    };
    use windows::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::Memory::{
        CreateFileMappingW, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile, FILE_MAP_READ,
        FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, PAGE_READWRITE,
    };
    use windows::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeClientProcessId,
        WaitNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
        HKEY_LOCAL_MACHINE, KEY_READ, KEY_WRITE, REG_DWORD, REG_OPTION_NON_VOLATILE,
        REG_VALUE_TYPE,
    };
    use windows::Win32::System::RemoteDesktop::{
        ProcessIdToSessionId, WTSEnumerateSessionsW, WTSFreeMemory, WTSGetActiveConsoleSessionId,
        WTS_CURRENT_SERVER_HANDLE, WTS_SESSION_INFOW,
    };
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceConfigW,
        QueryServiceStatus, RegisterServiceCtrlHandlerExW, SetServiceStatus,
        StartServiceCtrlDispatcherW, StartServiceW, QUERY_SERVICE_CONFIGW, SC_ACTION,
        SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS, SC_MANAGER_CONNECT,
        SERVICE_ACCEPT_SESSIONCHANGE, SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP,
        SERVICE_ALL_ACCESS, SERVICE_AUTO_START, SERVICE_CONFIG_DESCRIPTION,
        SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
        SERVICE_QUERY_CONFIG, SERVICE_QUERY_STATUS, SERVICE_RUNNING,
        SERVICE_START_PENDING, SERVICE_STATUS, SERVICE_STATUS_HANDLE, SERVICE_STOP,
        SERVICE_STOPPED, SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentProcessId, OpenProcess,
        OpenProcessToken, QueryFullProcessImageNameW, ResetEvent, SetEvent,
        TerminateProcess, WaitForMultipleObjects, WaitForSingleObject, CREATE_NO_WINDOW,
        PROCESS_INFORMATION, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION,
        PROCESS_SYNCHRONIZE, STARTUPINFOW,
    };
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn current_exe_validated() -> Result<String> {
        let exe = std::env::current_exe().context("无法获取当前程序路径")?;
        let s = exe
            .to_str()
            .ok_or_else(|| anyhow!("当前程序路径包含非 UTF-8 字符"))?
            .to_string();
        if s.contains('"') || s.contains('\r') || s.contains('\n') || s.contains('\0') {
            return Err(anyhow!("当前程序路径包含非法字符"));
        }
        if !Path::new(&s).is_file() {
            return Err(anyhow!("当前程序文件不存在: {s}"));
        }
        Ok(s)
    }

    struct SecurityDescriptorGuard {
        ptr: PSECURITY_DESCRIPTOR,
    }

    impl SecurityDescriptorGuard {
        fn from_sddl(sddl: &str) -> Result<Self> {
            let wide = to_wide_null(sddl);
            let mut sd = PSECURITY_DESCRIPTOR::default();
            unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    PCWSTR(wide.as_ptr()),
                    SDDL_REVISION_1,
                    &mut sd,
                    None,
                )
                .map_err(|e| anyhow!("解析 SDDL 安全描述符失败: {e}"))?;
            }
            Ok(Self { ptr: sd })
        }

        fn as_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.ptr.0,
                bInheritHandle: false.into(),
            }
        }
    }

    impl Drop for SecurityDescriptorGuard {
        fn drop(&mut self) {
            if !self.ptr.0.is_null() {
                unsafe {
                    let _ = LocalFree(Some(HLOCAL(self.ptr.0)));
                }
            }
        }
    }

    struct OwnedHandle(HANDLE);
    unsafe impl Send for OwnedHandle {}
    unsafe impl Sync for OwnedHandle {}
    impl OwnedHandle {
        fn new(h: HANDLE) -> Option<Self> {
            if h.is_invalid() || h.0.is_null() {
                None
            } else {
                Some(Self(h))
            }
        }
        fn raw(&self) -> HANDLE {
            self.0
        }
    }
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    struct OwnedScHandle(SC_HANDLE);
    impl Drop for OwnedScHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0.0.is_null() {
                unsafe {
                    let _ = CloseServiceHandle(self.0);
                }
            }
        }
    }

    fn current_session_id() -> u32 {
        let mut sid = 0u32;
        unsafe {
            let _ = ProcessIdToSessionId(GetCurrentProcessId(), &mut sid);
        }
        sid
    }

    fn query_process_exe_and_sid(pid: u32) -> Result<(String, Option<String>)> {
        let proc_h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            .map_err(|e| anyhow!("OpenProcess(pid={pid}) 失败: {e}"))?;
        let proc_guard = OwnedHandle(proc_h);

        let mut buf = vec![0u16; 1024];
        let mut len = buf.len() as u32;
        unsafe {
            QueryFullProcessImageNameW(
                proc_guard.raw(),
                PROCESS_NAME_FORMAT(0),
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            )
            .map_err(|e| anyhow!("QueryFullProcessImageNameW(pid={pid}) 失败: {e}"))?;
        }
        let exe_path = String::from_utf16_lossy(&buf[..len as usize]);

        let mut user_sid = None;
        let mut tok = HANDLE::default();
        if unsafe { OpenProcessToken(proc_guard.raw(), TOKEN_QUERY, &mut tok) }.is_ok() {
            let tok_guard = OwnedHandle(tok);
            let mut needed = 0u32;
            unsafe {
                let _ = GetTokenInformation(tok_guard.raw(), TokenUser, None, 0, &mut needed);
            }
            if needed as usize >= size_of::<TOKEN_USER>() {
                let mut tbuf = vec![0u8; needed as usize];
                if unsafe {
                    GetTokenInformation(
                        tok_guard.raw(),
                        TokenUser,
                        Some(tbuf.as_mut_ptr() as *mut c_void),
                        needed,
                        &mut needed,
                    )
                }
                .is_ok()
                {
                    let tu = unsafe { &*(tbuf.as_ptr() as *const TOKEN_USER) };
                    let mut sid_pwstr = PWSTR::null();
                    if unsafe { ConvertSidToStringSidW(tu.User.Sid, &mut sid_pwstr) }.is_ok()
                        && !sid_pwstr.is_null()
                    {
                        let mut slen = 0usize;
                        unsafe {
                            while *sid_pwstr.0.add(slen) != 0 && slen < 256 {
                                slen += 1;
                            }
                            let slice = std::slice::from_raw_parts(sid_pwstr.0, slen);
                            user_sid = Some(String::from_utf16_lossy(slice));
                            let _ = LocalFree(Some(HLOCAL(sid_pwstr.0 as *mut c_void)));
                        }
                    }
                }
            }
        }

        Ok((exe_path, user_sid))
    }

    fn enable_token_privilege(token: HANDLE, priv_name: PCWSTR) {
        unsafe {
            let mut luid = LUID::default();
            if LookupPrivilegeValueW(PCWSTR::null(), priv_name, &mut luid).is_err() {
                return;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            let _ = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        }
    }

    // ---- Overlapped Named Pipe I/O helpers (cancellable via stop_event) ----

    fn read_exact_overlapped(
        pipe: HANDLE,
        buf: &mut [u8],
        io_event: HANDLE,
        stop_event: HANDLE,
        timeout_ms: u32,
    ) -> Result<()> {
        let mut offset = 0usize;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while offset < buf.len() {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u32::MAX as u128) as u32;
            if remaining == 0 {
                return Err(anyhow!("管道读取超时"));
            }
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut bytes_read = 0u32;
            let res = unsafe {
                ReadFile(
                    pipe,
                    Some(&mut buf[offset..]),
                    Some(&mut bytes_read),
                    Some(&mut ov),
                )
            };
            match res {
                Ok(()) => {
                    if bytes_read == 0 {
                        return Err(anyhow!("管道对端已关闭"));
                    }
                    offset += bytes_read as usize;
                }
                Err(e) => {
                    let code = unsafe { GetLastError() };
                    if code == ERROR_IO_PENDING {
                        let handles = [io_event, stop_event];
                        let w = unsafe { WaitForMultipleObjects(&handles, false, remaining) };
                        if w == WAIT_OBJECT_0 {
                            let mut transferred = 0u32;
                            unsafe {
                                GetOverlappedResult(pipe, &ov, &mut transferred, false)
                                    .map_err(|oe| anyhow!("GetOverlappedResult(read) 失败: {oe}"))?;
                            }
                            if transferred == 0 {
                                return Err(anyhow!("管道对端已断开"));
                            }
                            offset += transferred as usize;
                        } else if w.0 == WAIT_OBJECT_0.0 + 1 {
                            return Err(anyhow!("服务正在停止"));
                        } else if w == WAIT_TIMEOUT {
                            return Err(anyhow!("管道读取超时"));
                        } else {
                            return Err(anyhow!("WaitForMultipleObjects(read) 失败"));
                        }
                    } else if code == ERROR_MORE_DATA {
                        offset += bytes_read as usize;
                    } else if code == ERROR_BROKEN_PIPE {
                        return Err(anyhow!("管道已断开"));
                    } else {
                        return Err(anyhow!("ReadFile 失败: {e}"));
                    }
                }
            }
        }
        Ok(())
    }

    fn write_all_overlapped(
        pipe: HANDLE,
        buf: &[u8],
        io_event: HANDLE,
        stop_event: HANDLE,
        timeout_ms: u32,
    ) -> Result<()> {
        let mut offset = 0usize;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms as u64);
        while offset < buf.len() {
            let remaining = deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .min(u32::MAX as u128) as u32;
            if remaining == 0 {
                return Err(anyhow!("管道写入超时"));
            }
            unsafe {
                let _ = ResetEvent(io_event);
            }
            let mut ov = OVERLAPPED {
                hEvent: io_event,
                ..Default::default()
            };
            let mut written = 0u32;
            let res = unsafe {
                WriteFile(
                    pipe,
                    Some(&buf[offset..]),
                    Some(&mut written),
                    Some(&mut ov),
                )
            };
            match res {
                Ok(()) => {
                    offset += written as usize;
                }
                Err(e) => {
                    let code = unsafe { GetLastError() };
                    if code == ERROR_IO_PENDING {
                        let handles = [io_event, stop_event];
                        let w = unsafe { WaitForMultipleObjects(&handles, false, remaining) };
                        if w == WAIT_OBJECT_0 {
                            let mut transferred = 0u32;
                            unsafe {
                                GetOverlappedResult(pipe, &ov, &mut transferred, false)
                                    .map_err(|oe| anyhow!("GetOverlappedResult(write) 失败: {oe}"))?;
                            }
                            offset += transferred as usize;
                        } else if w.0 == WAIT_OBJECT_0.0 + 1 {
                            return Err(anyhow!("服务正在停止"));
                        } else {
                            return Err(anyhow!("管道写入超时或失败"));
                        }
                    } else {
                        return Err(anyhow!("WriteFile 失败: {e}"));
                    }
                }
            }
        }
        Ok(())
    }

    fn read_framed_json<T: for<'de> Deserialize<'de>>(
        pipe: HANDLE,
        io_event: HANDLE,
        stop_event: HANDLE,
        timeout_ms: u32,
    ) -> Result<T> {
        let mut hdr = [0u8; 4];
        read_exact_overlapped(pipe, &mut hdr, io_event, stop_event, timeout_ms)?;
        let len = u32::from_le_bytes(hdr) as usize;
        if len == 0 || len > MAX_IPC_MESSAGE_BYTES {
            return Err(anyhow!("IPC 帧长度越界: {len}"));
        }
        let mut payload = vec![0u8; len];
        read_exact_overlapped(pipe, &mut payload, io_event, stop_event, timeout_ms)?;
        serde_json::from_slice(&payload).map_err(|e| anyhow!("解析 IPC 载荷失败: {e}"))
    }

    fn write_framed_json<T: Serialize>(
        pipe: HANDLE,
        msg: &T,
        io_event: HANDLE,
        stop_event: HANDLE,
        timeout_ms: u32,
    ) -> Result<()> {
        let payload = serde_json::to_vec(msg).map_err(|e| anyhow!("序列化 IPC 载荷失败: {e}"))?;
        if payload.is_empty() || payload.len() > MAX_IPC_MESSAGE_BYTES {
            return Err(anyhow!("IPC 响应超长: {}", payload.len()));
        }
        let mut frame = Vec::with_capacity(4 + payload.len());
        frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        frame.extend_from_slice(&payload);
        write_all_overlapped(pipe, &frame, io_event, stop_event, timeout_ms)
    }

    // ---- Shared Memory Frame Buffers ----

    pub struct ShmFrameWriter {
        name: String,
        size: usize,
        _mapping: OwnedHandle,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
    }
    unsafe impl Send for ShmFrameWriter {}

    impl ShmFrameWriter {
        pub fn create(size: usize, client_user_sid: Option<&str>) -> Result<Self> {
            if size == 0 || size > MAX_SHM_FRAME_BYTES {
                return Err(anyhow!("共享内存帧缓冲区尺寸非法: {size}"));
            }
            let rand_hi: u64 = rand::random();
            let rand_lo: u64 = rand::random();
            let pid = unsafe { GetCurrentProcessId() };
            let name = format!("Local\\RdSysFrame_{pid}_{rand_hi:016x}{rand_lo:016x}");
            let wide_name = to_wide_null(&name);

            // Grant Full Access to SYSTEM & Administrators, Read-Only to the verified client SID
            // (or Interactive Users in the same session if SID lookup failed).
            let sddl = match client_user_sid {
                Some(sid)
                    if sid.starts_with("S-1-")
                        && sid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') =>
                {
                    format!("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;{sid})")
                }
                _ => "D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GR;;;IU)".to_string(),
            };
            let sd = SecurityDescriptorGuard::from_sddl(&sddl)?;
            let sa = sd.as_attributes();

            let size_u64 = size as u64;
            let hi = (size_u64 >> 32) as u32;
            let lo = (size_u64 & 0xFFFF_FFFF) as u32;

            let mapping = unsafe {
                CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    Some(&sa),
                    PAGE_READWRITE,
                    hi,
                    lo,
                    PCWSTR(wide_name.as_ptr()),
                )
                .map_err(|e| anyhow!("CreateFileMappingW 失败: {e}"))?
            };
            let mapping_guard = OwnedHandle(mapping);
            let view = unsafe { MapViewOfFile(mapping_guard.raw(), FILE_MAP_WRITE, 0, 0, size) };
            if view.Value.is_null() {
                return Err(anyhow!("MapViewOfFile(WRITE) 返回空指针"));
            }

            Ok(Self {
                name,
                size,
                _mapping: mapping_guard,
                view,
            })
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn size(&self) -> usize {
            self.size
        }

        pub fn as_mut_slice(&mut self) -> &mut [u8] {
            unsafe { std::slice::from_raw_parts_mut(self.view.Value as *mut u8, self.size) }
        }
    }

    impl Drop for ShmFrameWriter {
        fn drop(&mut self) {
            if !self.view.Value.is_null() {
                unsafe {
                    let _ = UnmapViewOfFile(self.view);
                }
            }
        }
    }

    pub struct ShmFrameReader {
        name: String,
        size: usize,
        _mapping: OwnedHandle,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
    }
    unsafe impl Send for ShmFrameReader {}

    impl ShmFrameReader {
        pub fn open(name: &str, size: usize) -> Result<Self> {
            if size == 0 || size > MAX_SHM_FRAME_BYTES || !name.starts_with("Local\\RdSysFrame_") {
                return Err(anyhow!("共享内存名称或尺寸无效: {name} ({size})"));
            }
            let wide_name = to_wide_null(name);
            let mapping = unsafe {
                OpenFileMappingW(FILE_MAP_READ.0, false, PCWSTR(wide_name.as_ptr()))
                    .map_err(|e| anyhow!("OpenFileMappingW({name}) 失败: {e}"))?
            };
            let mapping_guard = OwnedHandle(mapping);
            let view = unsafe { MapViewOfFile(mapping_guard.raw(), FILE_MAP_READ, 0, 0, size) };
            if view.Value.is_null() {
                return Err(anyhow!("MapViewOfFile(READ) 返回空指针"));
            }
            Ok(Self {
                name: name.to_string(),
                size,
                _mapping: mapping_guard,
                view,
            })
        }

        pub fn name(&self) -> &str {
            &self.name
        }

        pub fn size(&self) -> usize {
            self.size
        }

        pub fn copy_prefix(&self, byte_len: usize) -> Result<Vec<u8>> {
            if byte_len > self.size {
                return Err(anyhow!(
                    "共享内存读取越界: req={byte_len}, cap={}",
                    self.size
                ));
            }
            let slice = unsafe { std::slice::from_raw_parts(self.view.Value as *const u8, byte_len) };
            Ok(slice.to_vec())
        }
    }

    impl Drop for ShmFrameReader {
        fn drop(&mut self) {
            if !self.view.Value.is_null() {
                unsafe {
                    let _ = UnmapViewOfFile(self.view);
                }
            }
        }
    }

    // ---- Named Pipe Client ----

    pub struct SystemHelperClient {
        pipe: OwnedHandle,
        io_event: OwnedHandle,
        never_stop_event: OwnedHandle,
    }
    unsafe impl Send for SystemHelperClient {}

    impl SystemHelperClient {
        pub fn connect(timeout_ms: u32) -> Result<Self> {
            Self::connect_pipe(HELPER_PIPE_NAME, timeout_ms)
        }

        pub fn connect_pipe(pipe_name: &str, timeout_ms: u32) -> Result<Self> {
            let pipe_w = to_wide_null(pipe_name);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50) as u64);
            loop {
                let handle = unsafe {
                    CreateFileW(
                        PCWSTR(pipe_w.as_ptr()),
                        (GENERIC_READ | GENERIC_WRITE).0,
                        FILE_SHARE_NONE,
                        None,
                        OPEN_EXISTING,
                        FILE_FLAG_OVERLAPPED,
                        None,
                    )
                };
                match handle {
                    Ok(h) if !h.is_invalid() => {
                        let io_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                            .map_err(|e| anyhow!("CreateEventW 失败: {e}"))?;
                        let stop_ev = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                            .map_err(|e| anyhow!("CreateEventW 失败: {e}"))?;
                        return Ok(Self {
                            pipe: OwnedHandle(h),
                            io_event: OwnedHandle(io_ev),
                            never_stop_event: OwnedHandle(stop_ev),
                        });
                    }
                    Ok(_) | Err(_) => {
                        let err = unsafe { GetLastError() };
                        if err == ERROR_PIPE_BUSY {
                            let rem = deadline
                                .saturating_duration_since(Instant::now())
                                .as_millis()
                                .min(200) as u32;
                            if rem == 0 {
                                return Err(anyhow!("连接系统服务助手管道繁忙超时"));
                            }
                            let _ = unsafe { WaitNamedPipeW(PCWSTR(pipe_w.as_ptr()), rem) };
                            continue;
                        }
                        return Err(anyhow!(
                            "无法连接系统权限服务管道 (last_error={err:?})"
                        ));
                    }
                }
            }
        }

        pub fn request_with_timeout(
            &mut self,
            req: &HelperRequest,
            timeout_ms: u32,
        ) -> Result<HelperResponse> {
            write_framed_json(
                self.pipe.raw(),
                req,
                self.io_event.raw(),
                self.never_stop_event.raw(),
                timeout_ms,
            )?;
            read_framed_json(
                self.pipe.raw(),
                self.io_event.raw(),
                self.never_stop_event.raw(),
                timeout_ms,
            )
        }

        pub fn request(&mut self, req: &HelperRequest) -> Result<HelperResponse> {
            self.request_with_timeout(req, 3000)
        }
    }

    pub fn ping_system_helper(timeout_ms: u32) -> Result<(u32, bool, String, u32)> {
        let mut client = SystemHelperClient::connect(timeout_ms)?;
        match client.request_with_timeout(&HelperRequest::Ping, timeout_ms.max(300))? {
            HelperResponse::Pong {
                session_id,
                running_as_system,
                desktop_name,
                pid,
            } => Ok((session_id, running_as_system, desktop_name, pid)),
            HelperResponse::Error { message } => Err(anyhow!(message)),
            other => Err(anyhow!("非预期的 Ping 响应: {other:?}")),
        }
    }

    // ---- Named Pipe Server (runs inside `--session-helper` as NT AUTHORITY\SYSTEM) ----

    pub fn run_helper_pipe_server<F>(
        stop: Arc<AtomicBool>,
        parent_pid: Option<u32>,
        handler_factory: F,
    ) -> Result<()>
    where
        F: Fn(HelperClientIdentity) -> Box<dyn HelperConnectionHandler> + Send + Sync + 'static,
    {
        run_helper_pipe_server_on(HELPER_PIPE_NAME, stop, parent_pid, handler_factory)
    }

    pub fn run_helper_pipe_server_on<F>(
        pipe_name: &str,
        stop: Arc<AtomicBool>,
        parent_pid: Option<u32>,
        handler_factory: F,
    ) -> Result<()>
    where
        F: Fn(HelperClientIdentity) -> Box<dyn HelperConnectionHandler> + Send + Sync + 'static,
    {
        let expected_exe_norm = normalize_windows_exe_path(&current_exe_validated()?);
        let my_session_id = current_session_id();
        let stop_ev = Arc::new(OwnedHandle(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| anyhow!("CreateEventW(stop) 失败: {e}"))?,
        ));

        // Watch stop flag & parent service PID so the helper never lingers as an orphan.
        let stop_watcher = Arc::clone(&stop);
        let stop_ev_watchdog = Arc::clone(&stop_ev);
        let watchdog = std::thread::Builder::new()
            .name("rd-helper-watchdog".into())
            .spawn(move || {
                let parent_handle = parent_pid.and_then(|ppid| {
                    unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, ppid) }
                        .ok()
                        .and_then(OwnedHandle::new)
                });
                while !stop_watcher.load(Ordering::Relaxed) {
                    if let Some(ref ph) = parent_handle {
                        let w = unsafe { WaitForSingleObject(ph.raw(), 250) };
                        if w == WAIT_OBJECT_0 {
                            info!("parent Windows Service exited; stopping session helper");
                            stop_watcher.store(true, Ordering::Release);
                            break;
                        }
                    } else {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                }
                unsafe {
                    let _ = SetEvent(stop_ev_watchdog.raw());
                }
            })
            .ok();

        // Pipe DACL: Full Access for SYSTEM + Administrators, Read/Write for Interactive Users (IU).
        // `PIPE_REJECT_REMOTE_CLIENTS` blocks all remote SMB access at the kernel boundary.
        let sd = SecurityDescriptorGuard::from_sddl("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GRGW;;;IU)")?;
        let pipe_w = to_wide_null(pipe_name);
        let factory = Arc::new(handler_factory);
        let active_clients = Arc::new(AtomicUsize::new(0));
        let connect_ev = OwnedHandle(
            unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                .map_err(|e| anyhow!("CreateEventW(connect) 失败: {e}"))?,
        );

        info!(
            session_id = my_session_id,
            as_system = crate::dpi::is_running_as_system(),
            pipe = pipe_name,
            "SYSTEM session helper pipe server started"
        );

        while !stop.load(Ordering::Relaxed) {
            let sa = sd.as_attributes();
            let pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(pipe_w.as_ptr()),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    65536,
                    65536,
                    0,
                    Some(&sa),
                )
            };
            if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
                let err = unsafe { GetLastError() };
                warn!(error = ?err, "CreateNamedPipeW failed; retrying shortly");
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            let pipe_guard = OwnedHandle(pipe);

            unsafe {
                let _ = ResetEvent(connect_ev.raw());
            }
            let mut ov = OVERLAPPED {
                hEvent: connect_ev.raw(),
                ..Default::default()
            };
            let connected = match unsafe { ConnectNamedPipe(pipe_guard.raw(), Some(&mut ov)) } {
                Ok(()) => true,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_CONNECTED {
                        true
                    } else if err == ERROR_IO_PENDING {
                        let handles = [connect_ev.raw(), stop_ev.raw()];
                        let w = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                        if w == WAIT_OBJECT_0 {
                            let mut dummy = 0u32;
                            unsafe { GetOverlappedResult(pipe_guard.raw(), &ov, &mut dummy, false) }
                                .is_ok()
                        } else {
                            break;
                        }
                    } else {
                        warn!(error = ?err, "ConnectNamedPipe failed");
                        false
                    }
                }
            };

            if !connected || stop.load(Ordering::Relaxed) {
                continue;
            }

            // Strictly authenticate connecting client process BEFORE handing off to a worker.
            let mut client_pid = 0u32;
            if unsafe { GetNamedPipeClientProcessId(pipe_guard.raw(), &mut client_pid) }.is_err()
                || client_pid == 0
            {
                warn!("rejected helper pipe client: unable to determine client PID");
                unsafe {
                    let _ = DisconnectNamedPipe(pipe_guard.raw());
                }
                continue;
            }

            let mut client_sid_num = u32::MAX;
            let _ = unsafe { ProcessIdToSessionId(client_pid, &mut client_sid_num) };
            if client_sid_num != my_session_id {
                warn!(
                    client_pid,
                    client_session = client_sid_num,
                    helper_session = my_session_id,
                    "rejected helper pipe client from different session"
                );
                unsafe {
                    let _ = DisconnectNamedPipe(pipe_guard.raw());
                }
                continue;
            }

            let (client_exe, client_user_sid) = match query_process_exe_and_sid(client_pid) {
                Ok(v) => v,
                Err(e) => {
                    warn!(client_pid, error = %e, "rejected helper pipe client: process query failed");
                    unsafe {
                        let _ = DisconnectNamedPipe(pipe_guard.raw());
                    }
                    continue;
                }
            };

            if normalize_windows_exe_path(&client_exe) != expected_exe_norm {
                warn!(
                    client_pid,
                    client_exe = %client_exe,
                    "rejected unauthorized executable attempting to connect to SYSTEM helper pipe"
                );
                unsafe {
                    let _ = DisconnectNamedPipe(pipe_guard.raw());
                }
                continue;
            }

            if active_clients.load(Ordering::Relaxed) >= 16 {
                warn!(client_pid, "helper pipe max concurrent client limit reached");
                unsafe {
                    let _ = DisconnectNamedPipe(pipe_guard.raw());
                }
                continue;
            }

            let id = HelperClientIdentity {
                pid: client_pid,
                session_id: client_sid_num,
                user_sid: client_user_sid,
                exe_path: client_exe,
            };

            active_clients.fetch_add(1, Ordering::Relaxed);
            let active_c = Arc::clone(&active_clients);
            let factory_c = Arc::clone(&factory);
            let stop_c = Arc::clone(&stop);
            let conn_stop_ev = Arc::clone(&stop_ev);
            let _ = std::thread::Builder::new()
                .name(format!("rd-helper-conn-{client_pid}"))
                .spawn(move || {
                    let _client_pipe = pipe_guard;
                    let io_ev = match unsafe { CreateEventW(None, true, false, PCWSTR::null()) } {
                        Ok(h) => OwnedHandle(h),
                        Err(_) => {
                            active_c.fetch_sub(1, Ordering::Relaxed);
                            return;
                        }
                    };
                    let mut handler = (factory_c)(id);
                    while !stop_c.load(Ordering::Relaxed) {
                        let req: HelperRequest = match read_framed_json(
                            _client_pipe.raw(),
                            io_ev.raw(),
                            conn_stop_ev.raw(),
                            60_000,
                        ) {
                            Ok(r) => r,
                            Err(_) => break,
                        };
                        let resp = handler.handle(req);
                        if write_framed_json(
                            _client_pipe.raw(),
                            &resp,
                            io_ev.raw(),
                            conn_stop_ev.raw(),
                            5_000,
                        )
                        .is_err()
                        {
                            break;
                        }
                        unsafe {
                            let _ = FlushFileBuffers(_client_pipe.raw());
                        }
                    }
                    drop(handler);
                    unsafe {
                        let _ = DisconnectNamedPipe(_client_pipe.raw());
                    }
                    active_c.fetch_sub(1, Ordering::Relaxed);
                });
        }

        stop.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(stop_ev.raw());
        }
        if let Some(w) = watchdog {
            let _ = w.join();
        }
        let drain_deadline = Instant::now() + Duration::from_millis(1500);
        while active_clients.load(Ordering::Relaxed) > 0 && Instant::now() < drain_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }

        Ok(())
    }

    // ---- SoftwareSASGeneration & SendSAS(FALSE) ----

    /// Ensures HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration
    /// permits Windows Services (bit 1) to invoke `SendSAS(FALSE)` without disabling Ease-of-Access (bit 2).
    pub fn ensure_software_sas_policy() {
        let subkey = to_wide_null(r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System");
        let value_name = to_wide_null("SoftwareSASGeneration");
        let mut hkey = HKEY::default();
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                PCWSTR(subkey.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                None,
                &mut hkey,
                None,
            )
        };
        if err.0 != 0 {
            return;
        }
        let mut cur_val: u32 = 0;
        let mut reg_type = REG_VALUE_TYPE(0);
        let mut data_len = size_of::<u32>() as u32;
        let q_err = unsafe {
            RegQueryValueExW(
                hkey,
                PCWSTR(value_name.as_ptr()),
                None,
                Some(&mut reg_type),
                Some(&mut cur_val as *mut u32 as *mut u8),
                Some(&mut data_len),
            )
        };
        let desired = if q_err.0 == 0 && reg_type == REG_DWORD {
            cur_val | 1
        } else {
            1
        };
        if q_err.0 != 0 || cur_val != desired {
            let bytes = desired.to_le_bytes();
            let _ = unsafe {
                RegSetValueExW(
                    hkey,
                    PCWSTR(value_name.as_ptr()),
                    None,
                    REG_DWORD,
                    Some(&bytes),
                )
            };
        }
        unsafe {
            let _ = RegCloseKey(hkey);
        }
    }

    pub fn invoke_send_sas_direct(as_user: bool) -> Result<()> {
        ensure_software_sas_policy();
        let dll_w = to_wide_null("sas.dll");
        let module = unsafe { LoadLibraryW(PCWSTR(dll_w.as_ptr())) }
            .map_err(|e| anyhow!("加载 sas.dll 失败: {e}"))?;
        let proc_ptr = unsafe { GetProcAddress(module, PCSTR(c"SendSAS".as_ptr().cast())) }
            .ok_or_else(|| anyhow!("sas.dll 中未找到 SendSAS 导出函数"))?;
        let send_sas: unsafe extern "system" fn(i32) = unsafe { std::mem::transmute(proc_ptr) };
        unsafe {
            send_sas(if as_user { 1 } else { 0 });
        }
        Ok(())
    }

    /// Requests the Session 0 `LocalSystem` Windows Service to execute `SendSAS(FALSE)` (Ctrl+Alt+Del).
    /// Uses overlapped Named Pipe I/O with strict bounded timeouts so a busy or stopping service never deadlocks.
    pub fn request_service_send_sas() -> Result<()> {
        let pipe_w = to_wide_null(SAS_PIPE_NAME);
        let deadline = Instant::now() + Duration::from_millis(1500);
        let pipe_handle = loop {
            let res = unsafe {
                CreateFileW(
                    PCWSTR(pipe_w.as_ptr()),
                    (GENERIC_READ | GENERIC_WRITE).0,
                    FILE_SHARE_NONE,
                    None,
                    OPEN_EXISTING,
                    FILE_FLAG_OVERLAPPED,
                    None,
                )
            };
            match res {
                Ok(h) if !h.is_invalid() => break Some(OwnedHandle(h)),
                _ => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_BUSY {
                        let rem = deadline
                            .saturating_duration_since(Instant::now())
                            .as_millis()
                            .min(200) as u32;
                        if rem > 0 {
                            let _ = unsafe { WaitNamedPipeW(PCWSTR(pipe_w.as_ptr()), rem) };
                            continue;
                        }
                    }
                    break None;
                }
            }
        };

        if let Some(guard) = pipe_handle {
            let io_ev = OwnedHandle(
                unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                    .map_err(|e| anyhow!("CreateEventW(sas_io) 失败: {e}"))?,
            );
            let stop_ev = OwnedHandle(
                unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
                    .map_err(|e| anyhow!("CreateEventW(sas_stop) 失败: {e}"))?,
            );
            let req = [1u8];
            write_all_overlapped(guard.raw(), &req, io_ev.raw(), stop_ev.raw(), 2000)
                .context("发送 SAS 指令超时或失败")?;
            let mut ack = [0u8; 1];
            read_exact_overlapped(guard.raw(), &mut ack, io_ev.raw(), stop_ev.raw(), 2500)
                .context("等待 Session 0 SAS 响应超时")?;
            let _ = FILE_FLAGS_AND_ATTRIBUTES(0);
            if ack[0] == 1 {
                Ok(())
            } else {
                Err(anyhow!("Session 0 服务执行 SendSAS 失败"))
            }
        } else {
            // Fallback: try direct SendSAS(FALSE) if running directly as SYSTEM
            invoke_send_sas_direct(false)
        }
    }

    // ---- SCM Query / Install / Start / Stop / Uninstall ----

    pub fn query_system_service_status() -> SystemServiceStatus {
        let running_as_system = crate::dpi::is_running_as_system();
        let current_exe_norm = current_exe_validated()
            .map(|p| normalize_windows_exe_path(&p))
            .unwrap_or_default();

        let helper_ping = ping_system_helper(180);
        let helper_connected = helper_ping.as_ref().is_ok_and(|(_, is_sys, _, _)| *is_sys);

        let scm = match unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        {
            Ok(h) => OwnedScHandle(h),
            Err(e) => {
                return SystemServiceStatus {
                    installed: false,
                    running: false,
                    helper_connected,
                    running_as_system,
                    binary_matches_current: false,
                    service_name: SYSTEM_SERVICE_NAME.to_string(),
                    message: format!("无法查询 Windows 服务状态: {e}"),
                };
            }
        };

        let svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let svc = match unsafe {
            OpenServiceW(
                scm.0,
                PCWSTR(svc_name_w.as_ptr()),
                SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG,
            )
        } {
            Ok(h) => OwnedScHandle(h),
            Err(_) => {
                return SystemServiceStatus {
                    installed: false,
                    running: false,
                    helper_connected,
                    running_as_system,
                    binary_matches_current: false,
                    service_name: SYSTEM_SERVICE_NAME.to_string(),
                    message: if helper_connected {
                        "系统权限助手已就绪（SYSTEM）".to_string()
                    } else {
                        "未安装系统权限服务（锁屏/登录密码界面及 UAC 弹窗需要启用此服务）"
                            .to_string()
                    },
                };
            }
        };

        let mut st = SERVICE_STATUS::default();
        let running = unsafe { QueryServiceStatus(svc.0, &mut st) }.is_ok()
            && st.dwCurrentState == SERVICE_RUNNING;

        let mut binary_matches_current = false;
        let mut needed = 0u32;
        unsafe {
            let _ = QueryServiceConfigW(svc.0, None, 0, &mut needed);
        }
        if needed as usize >= size_of::<QUERY_SERVICE_CONFIGW>() {
            let mut buf = vec![0u8; needed as usize];
            if unsafe {
                QueryServiceConfigW(
                    svc.0,
                    Some(buf.as_mut_ptr() as *mut QUERY_SERVICE_CONFIGW),
                    needed,
                    &mut needed,
                )
            }
            .is_ok()
            {
                let cfg = unsafe { &*(buf.as_ptr() as *const QUERY_SERVICE_CONFIGW) };
                if !cfg.lpBinaryPathName.is_null() {
                    let mut len = 0usize;
                    unsafe {
                        while *cfg.lpBinaryPathName.0.add(len) != 0 && len < 2048 {
                            len += 1;
                        }
                        let raw_cmd = String::from_utf16_lossy(std::slice::from_raw_parts(
                            cfg.lpBinaryPathName.0,
                            len,
                        ));
                        let svc_exe = extract_exe_from_service_cmdline(&raw_cmd);
                        binary_matches_current = !current_exe_norm.is_empty()
                            && normalize_windows_exe_path(&svc_exe) == current_exe_norm;
                    }
                }
            }
        }

        let message = if helper_connected && binary_matches_current {
            "系统权限服务运行中（SYSTEM），支持锁屏画面采集、登录密码输入、UAC 与 Ctrl+Alt+Del"
                .to_string()
        } else if running && !binary_matches_current {
            "系统权限服务正指向旧版本程序路径，请点击「同步并重启服务」".to_string()
        } else if running {
            "系统权限服务已启动，正在等待活动控制台会话助手就绪...".to_string()
        } else {
            "系统权限服务已安装但未运行，点击按钮即可启动".to_string()
        };

        SystemServiceStatus {
            installed: true,
            running,
            helper_connected,
            running_as_system,
            binary_matches_current,
            service_name: SYSTEM_SERVICE_NAME.to_string(),
            message,
        }
    }

    fn wait_for_service_state(svc: SC_HANDLE, desired_state: u32, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let mut st = SERVICE_STATUS::default();
            if unsafe { QueryServiceStatus(svc, &mut st) }.is_ok()
                && st.dwCurrentState.0 == desired_state
            {
                return true;
            }
            std::thread::sleep(Duration::from_millis(120));
        }
        false
    }

    fn run_elevated_cli_flag(flag: &str) -> Result<()> {
        let exe = current_exe_validated()?;
        let exe_w = to_wide_null(&exe);
        let flag_w = to_wide_null(flag);
        let hinst = unsafe {
            ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(exe_w.as_ptr()),
                PCWSTR(flag_w.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            )
        };
        let code = hinst.0 as isize;
        if code <= 32 {
            return Err(anyhow!(
                "需要管理员权限执行系统服务操作（用户取消 UAC 授权或系统拒绝，code={code}）"
            ));
        }
        Ok(())
    }

    /// Installs (or updates binary path of) `RemoteDesktopSystemHelper` as `LocalSystem` and starts it.
    /// If not already elevated, triggers a single standard Windows UAC prompt (`--install-service`).
    pub fn install_and_start_system_service() -> Result<SystemServiceStatus> {
        if !crate::sysinfo::is_process_elevated() {
            run_elevated_cli_flag("--install-service")?;
            let deadline = Instant::now() + Duration::from_secs(12);
            while Instant::now() < deadline {
                let st = query_system_service_status();
                if st.installed && st.running && st.helper_connected && st.binary_matches_current {
                    return Ok(st);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            return Ok(query_system_service_status());
        }

        install_and_start_system_service_elevated()?;
        let deadline = Instant::now() + Duration::from_secs(8);
        while Instant::now() < deadline {
            let st = query_system_service_status();
            if st.helper_connected {
                return Ok(st);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        Ok(query_system_service_status())
    }

    pub fn install_and_start_system_service_elevated() -> Result<()> {
        let exe = current_exe_validated()?;
        let cmdline = format!("\"{exe}\" --service");
        let cmdline_w = to_wide_null(&cmdline);
        let svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let disp_name_w = to_wide_null(SYSTEM_SERVICE_DISPLAY_NAME);
        let mut desc_w = to_wide_null(SYSTEM_SERVICE_DESCRIPTION);

        ensure_software_sas_policy();

        let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
            .map_err(|e| anyhow!("打开 Windows 服务管理器失败（需要管理员权限）: {e}"))?;
        let scm_guard = OwnedScHandle(scm);

        let svc_handle = match unsafe {
            OpenServiceW(scm_guard.0, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
        } {
            Ok(existing) => {
                let guard = OwnedScHandle(existing);
                // Stop if running with a different binary path so SCM reloads the current executable.
                let cur_status = query_system_service_status();
                if cur_status.running && !cur_status.binary_matches_current {
                    let mut st = SERVICE_STATUS::default();
                    let _ = unsafe { ControlService(guard.0, SERVICE_CONTROL_STOP, &mut st) };
                    let _ = wait_for_service_state(guard.0, SERVICE_STOPPED.0, Duration::from_secs(8));
                }
                unsafe {
                    ChangeServiceConfigW(
                        guard.0,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(cmdline_w.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        w!("LocalSystem"),
                        PCWSTR::null(),
                        PCWSTR(disp_name_w.as_ptr()),
                    )
                    .map_err(|e| anyhow!("更新系统服务配置失败: {e}"))?;
                }
                guard
            }
            Err(_) => {
                let created = unsafe {
                    CreateServiceW(
                        scm_guard.0,
                        PCWSTR(svc_name_w.as_ptr()),
                        PCWSTR(disp_name_w.as_ptr()),
                        SERVICE_ALL_ACCESS,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(cmdline_w.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        w!("LocalSystem"),
                        PCWSTR::null(),
                    )
                    .map_err(|e| anyhow!("创建 Windows 系统服务失败: {e}"))?
                };
                OwnedScHandle(created)
            }
        };

        let desc = SERVICE_DESCRIPTIONW {
            lpDescription: PWSTR(desc_w.as_mut_ptr()),
        };
        unsafe {
            let _ = ChangeServiceConfig2W(
                svc_handle.0,
                SERVICE_CONFIG_DESCRIPTION,
                Some(&desc as *const SERVICE_DESCRIPTIONW as *const c_void),
            );
        }

        let mut actions = [
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 3000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 5000,
            },
            SC_ACTION {
                Type: SC_ACTION_RESTART,
                Delay: 10000,
            },
        ];
        let failure_cfg = SERVICE_FAILURE_ACTIONSW {
            dwResetPeriod: 60 * 60,
            lpRebootMsg: PWSTR::null(),
            lpCommand: PWSTR::null(),
            cActions: actions.len() as u32,
            lpsaActions: actions.as_mut_ptr(),
        };
        unsafe {
            let _ = ChangeServiceConfig2W(
                svc_handle.0,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some(&failure_cfg as *const SERVICE_FAILURE_ACTIONSW as *const c_void),
            );
        }

        let start_res = unsafe { StartServiceW(svc_handle.0, None) };
        if let Err(e) = start_res {
            let code = unsafe { GetLastError() };
            if code != ERROR_SERVICE_ALREADY_RUNNING {
                return Err(anyhow!("启动系统服务失败: {e}"));
            }
        }
        let _ = wait_for_service_state(svc_handle.0, SERVICE_RUNNING.0, Duration::from_secs(8));
        Ok(())
    }

    pub fn stop_system_service_if_running() -> Result<()> {
        let scm = match unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) }
        {
            Ok(h) => OwnedScHandle(h),
            Err(_) => return Ok(()),
        };
        let svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let svc = match unsafe {
            OpenServiceW(
                scm.0,
                PCWSTR(svc_name_w.as_ptr()),
                SERVICE_STOP | SERVICE_QUERY_STATUS,
            )
        } {
            Ok(h) => OwnedScHandle(h),
            Err(_) => return Ok(()),
        };
        let mut st = SERVICE_STATUS::default();
        if let Err(e) = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) } {
            let code = unsafe { GetLastError() };
            if code != ERROR_SERVICE_NOT_ACTIVE {
                return Err(anyhow!("停止系统服务失败: {e}"));
            }
        }
        let _ = wait_for_service_state(svc.0, SERVICE_STOPPED.0, Duration::from_secs(8));
        Ok(())
    }

    pub fn stop_and_uninstall_system_service() -> Result<SystemServiceStatus> {
        if !crate::sysinfo::is_process_elevated() {
            run_elevated_cli_flag("--uninstall-service")?;
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let st = query_system_service_status();
                if !st.installed {
                    return Ok(st);
                }
                std::thread::sleep(Duration::from_millis(250));
            }
            return Ok(query_system_service_status());
        }

        stop_and_uninstall_system_service_elevated()?;
        Ok(query_system_service_status())
    }

    pub fn stop_and_uninstall_system_service_elevated() -> Result<()> {
        let scm = unsafe { OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS) }
            .map_err(|e| anyhow!("打开 Windows 服务管理器失败: {e}"))?;
        let scm_guard = OwnedScHandle(scm);
        let svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let svc = match unsafe {
            OpenServiceW(scm_guard.0, PCWSTR(svc_name_w.as_ptr()), SERVICE_ALL_ACCESS)
        } {
            Ok(h) => OwnedScHandle(h),
            Err(_) => {
                let code = unsafe { GetLastError() };
                if code == ERROR_SERVICE_DOES_NOT_EXIST {
                    return Ok(());
                }
                return Err(anyhow!("打开系统服务失败 (code={code:?})"));
            }
        };

        let mut st = SERVICE_STATUS::default();
        let _ = unsafe { ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st) };
        let _ = wait_for_service_state(svc.0, SERVICE_STOPPED.0, Duration::from_secs(8));

        unsafe {
            DeleteService(svc.0).map_err(|e| anyhow!("卸载系统服务失败: {e}"))?;
        }
        Ok(())
    }

    /// If the current process is already running elevated AND the service was previously installed
    /// by the user (but stopped or pointing to an older binary path), quietly sync and start it.
    pub fn sync_existing_service_if_elevated() {
        if !crate::sysinfo::is_process_elevated() {
            return;
        }
        let st = query_system_service_status();
        if st.installed && (!st.running || !st.binary_matches_current) {
            info!(
                running = st.running,
                binary_matches = st.binary_matches_current,
                "syncing installed RemoteDesktopSystemHelper service with current executable"
            );
            let _ = install_and_start_system_service_elevated();
        }
    }

    // ---- Session 0 Windows Service Runtime (`--service`) ----

    struct ServiceRuntimeState {
        status_handle: SERVICE_STATUS_HANDLE,
        stop_event: usize,
        session_change_event: usize,
    }
    unsafe impl Send for ServiceRuntimeState {}

    static SERVICE_STATE: StdMutex<Option<ServiceRuntimeState>> = StdMutex::new(None);
    static LAST_SESSION_CHANGE_EVENT: AtomicU32 = AtomicU32::new(0);

    fn create_kill_on_close_job() -> Option<OwnedHandle> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let guard = OwnedHandle::new(job)?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            SetInformationJobObject(
                guard.raw(),
                JobObjectExtendedLimitInformation,
                &info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .ok()?;
            Some(guard)
        }
    }

    fn resolve_active_interactive_session_id() -> Option<u32> {
        let console_sid = unsafe { WTSGetActiveConsoleSessionId() };
        let mut enumerated = Vec::new();
        unsafe {
            let mut p_info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
            let mut count: u32 = 0;
            if WTSEnumerateSessionsW(
                Some(WTS_CURRENT_SERVER_HANDLE),
                0,
                1,
                &mut p_info,
                &mut count,
            )
            .is_ok()
                && !p_info.is_null()
            {
                let slice = std::slice::from_raw_parts(p_info, count as usize);
                for item in slice {
                    enumerated.push((item.SessionId, item.State.0));
                }
                WTSFreeMemory(p_info as *mut c_void);
            }
        }
        select_target_session_id(console_sid, &enumerated)
    }

    fn report_service_status(handle: SERVICE_STATUS_HANDLE, current_state: u32, wait_hint_ms: u32) {
        let accepted = if current_state == SERVICE_START_PENDING.0 {
            0
        } else {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        };
        let status = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(
                current_state,
            ),
            dwControlsAccepted: accepted,
            dwWin32ExitCode: 0,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: 0,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(handle, &status);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        control: u32,
        event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match control {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                if let Ok(guard) = SERVICE_STATE.lock() {
                    if let Some(st) = guard.as_ref() {
                        report_service_status(st.status_handle, SERVICE_STOP_PENDING.0, 4000);
                        let _ = SetEvent(HANDLE(st.stop_event as *mut c_void));
                    }
                }
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                LAST_SESSION_CHANGE_EVENT.store(event_type, Ordering::Release);
                if let Ok(guard) = SERVICE_STATE.lock() {
                    if let Some(st) = guard.as_ref() {
                        let _ = SetEvent(HANDLE(st.session_change_event as *mut c_void));
                    }
                }
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 0,
        }
    }

    fn spawn_session_helper_in_session(session_id: u32) -> Result<OwnedHandle> {
        let exe = current_exe_validated()?;
        let self_pid = unsafe { GetCurrentProcessId() };
        let cmdline = format!(
            "\"{exe}\" --session-helper --parent-pid {self_pid} --session-id {session_id}"
        );
        let mut cmd_w = to_wide_null(&cmdline);
        let mut desktop_w = to_wide_null(r"winsta0\default");

        let mut self_tok = HANDLE::default();
        unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE
                    | TOKEN_ASSIGN_PRIMARY
                    | TOKEN_QUERY
                    | TOKEN_ADJUST_DEFAULT
                    | TOKEN_ADJUST_SESSIONID
                    | TOKEN_ADJUST_PRIVILEGES,
                &mut self_tok,
            )
            .map_err(|e| anyhow!("OpenProcessToken(service) 失败: {e}"))?;
        }
        let self_tok_guard = OwnedHandle(self_tok);
        enable_token_privilege(self_tok_guard.raw(), w!("SeTcbPrivilege"));
        enable_token_privilege(self_tok_guard.raw(), w!("SeAssignPrimaryTokenPrivilege"));
        enable_token_privilege(self_tok_guard.raw(), w!("SeIncreaseQuotaPrivilege"));
        enable_token_privilege(self_tok_guard.raw(), w!("SeDebugPrivilege"));

        let mut dup_tok = HANDLE::default();
        unsafe {
            DuplicateTokenEx(
                self_tok_guard.raw(),
                TOKEN_ACCESS_MASK(TOKEN_ALL_ACCESS.0),
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut dup_tok,
            )
            .map_err(|e| anyhow!("DuplicateTokenEx(SYSTEM) 失败: {e}"))?;
        }
        let dup_guard = OwnedHandle(dup_tok);

        unsafe {
            SetTokenInformation(
                dup_guard.raw(),
                TokenSessionId,
                &session_id as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            )
            .map_err(|e| anyhow!("SetTokenInformation(TokenSessionId={session_id}) 失败: {e}"))?;

            let ui_access: u32 = 1;
            let _ = SetTokenInformation(
                dup_guard.raw(),
                TokenUIAccess,
                &ui_access as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        unsafe {
            CreateProcessAsUserW(
                Some(dup_guard.raw()),
                PCWSTR::null(),
                Some(PWSTR(cmd_w.as_mut_ptr())),
                None,
                None,
                false,
                CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )
            .map_err(|e| anyhow!("CreateProcessAsUserW(session={session_id}) 失败: {e}"))?;
            if !pi.hThread.is_invalid() {
                let _ = CloseHandle(pi.hThread);
            }
        }
        Ok(OwnedHandle(pi.hProcess))
    }

    fn run_sas_pipe_loop(stop_ev: Arc<OwnedHandle>, stop_flag: Arc<AtomicBool>) {
        // Strictly LocalSystem-only DACL so only our own SYSTEM session helper can trigger SendSAS.
        let Ok(sd) = SecurityDescriptorGuard::from_sddl("D:(A;;GA;;;SY)") else {
            return;
        };
        let Ok(conn_ev) = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map(OwnedHandle)
        else {
            return;
        };
        let expected_exe_norm = current_exe_validated()
            .map(|p| normalize_windows_exe_path(&p))
            .unwrap_or_default();
        let pipe_w = to_wide_null(SAS_PIPE_NAME);

        while !stop_flag.load(Ordering::Relaxed) {
            let sa = sd.as_attributes();
            let pipe = unsafe {
                CreateNamedPipeW(
                    PCWSTR(pipe_w.as_ptr()),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
                    4,
                    64,
                    64,
                    0,
                    Some(&sa),
                )
            };
            if pipe == INVALID_HANDLE_VALUE || pipe.is_invalid() {
                std::thread::sleep(Duration::from_millis(300));
                continue;
            }
            let pipe_guard = OwnedHandle(pipe);
            unsafe {
                let _ = ResetEvent(conn_ev.raw());
            }
            let mut ov = OVERLAPPED {
                hEvent: conn_ev.raw(),
                ..Default::default()
            };
            let connected = match unsafe { ConnectNamedPipe(pipe_guard.raw(), Some(&mut ov)) } {
                Ok(()) => true,
                Err(_) => {
                    let err = unsafe { GetLastError() };
                    if err == ERROR_PIPE_CONNECTED {
                        true
                    } else if err == ERROR_IO_PENDING {
                        let handles = [conn_ev.raw(), stop_ev.raw()];
                        let w = unsafe { WaitForMultipleObjects(&handles, false, u32::MAX) };
                        if w == WAIT_OBJECT_0 {
                            let mut dummy = 0u32;
                            unsafe { GetOverlappedResult(pipe_guard.raw(), &ov, &mut dummy, false) }
                                .is_ok()
                        } else {
                            break;
                        }
                    } else {
                        false
                    }
                }
            };
            if !connected || stop_flag.load(Ordering::Relaxed) {
                continue;
            }

            // Verify caller process matches our own executable binary before executing SendSAS.
            let mut caller_authorized = false;
            let mut client_pid = 0u32;
            if unsafe { GetNamedPipeClientProcessId(pipe_guard.raw(), &mut client_pid) }.is_ok()
                && client_pid != 0
            {
                if let Ok((client_exe, _)) = query_process_exe_and_sid(client_pid) {
                    caller_authorized = !expected_exe_norm.is_empty()
                        && normalize_windows_exe_path(&client_exe) == expected_exe_norm;
                }
            }
            if !caller_authorized {
                warn!(client_pid, "rejected unauthorized client on SAS pipe");
                unsafe {
                    let _ = DisconnectNamedPipe(pipe_guard.raw());
                }
                continue;
            }

            let mut req = [0u8; 1];
            if read_exact_overlapped(
                pipe_guard.raw(),
                &mut req,
                conn_ev.raw(),
                stop_ev.raw(),
                1000,
            )
            .is_ok()
                && req[0] == 1
            {
                let ok = invoke_send_sas_direct(false).is_ok();
                let resp = [if ok { 1u8 } else { 0u8 }];
                let _ = write_all_overlapped(
                    pipe_guard.raw(),
                    &resp,
                    conn_ev.raw(),
                    stop_ev.raw(),
                    1000,
                );
                unsafe {
                    let _ = FlushFileBuffers(pipe_guard.raw());
                }
            }
            unsafe {
                let _ = DisconnectNamedPipe(pipe_guard.raw());
            }
        }
    }

    fn terminate_and_reap_child(child_proc: OwnedHandle) {
        unsafe {
            if WaitForSingleObject(child_proc.raw(), 0) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(child_proc.raw(), 0);
                let _ = WaitForSingleObject(child_proc.raw(), 2500);
            }
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let Ok(status_handle) = RegisterServiceCtrlHandlerExW(
            PCWSTR(svc_name_w.as_ptr()),
            Some(service_ctrl_handler),
            None,
        ) else {
            return;
        };

        report_service_status(status_handle, SERVICE_START_PENDING.0, 3000);

        let Ok(stop_ev) = CreateEventW(None, true, false, PCWSTR::null())
            .map(OwnedHandle)
            .map(Arc::new)
        else {
            report_service_status(status_handle, SERVICE_STOPPED.0, 0);
            return;
        };
        let Ok(session_ev) = CreateEventW(None, false, false, PCWSTR::null()).map(OwnedHandle)
        else {
            report_service_status(status_handle, SERVICE_STOPPED.0, 0);
            return;
        };

        let stop_ev_raw = stop_ev.raw().0 as usize;
        if let Ok(mut guard) = SERVICE_STATE.lock() {
            *guard = Some(ServiceRuntimeState {
                status_handle,
                stop_event: stop_ev_raw,
                session_change_event: session_ev.raw().0 as usize,
            });
        }

        ensure_software_sas_policy();
        let child_job = create_kill_on_close_job();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let sas_stop = Arc::clone(&stop_flag);
        let sas_stop_ev = Arc::clone(&stop_ev);
        let sas_thread = std::thread::Builder::new()
            .name("rd-svc-sas".into())
            .spawn(move || run_sas_pipe_loop(sas_stop_ev, sas_stop))
            .ok();

        report_service_status(status_handle, SERVICE_RUNNING.0, 0);

        let mut active_child: Option<(u32, OwnedHandle, Instant)> = None;
        let mut consecutive_failures: u32 = 0;

        loop {
            if WaitForSingleObject(stop_ev.raw(), 0) == WAIT_OBJECT_0 {
                break;
            }

            let session_evt = LAST_SESSION_CHANGE_EVENT.swap(0, Ordering::AcqRel);
            if session_evt != 0 {
                debug!(
                    wts_event = session_evt,
                    "Session 0 service received SERVICE_CONTROL_SESSIONCHANGE"
                );
            }

            let target_sid = resolve_active_interactive_session_id();

            // Check if current child exited or target interactive session changed (boot login screen, logoff, RDP switch).
            let need_respawn = match (&active_child, target_sid) {
                (None, Some(_)) => true,
                (None, None) => false,
                (Some((_, child_proc, spawned_at)), Some(desired_sid)) => {
                    let exited = WaitForSingleObject(child_proc.raw(), 0) == WAIT_OBJECT_0;
                    if !exited && spawned_at.elapsed() >= Duration::from_secs(3) {
                        consecutive_failures = 0;
                    }
                    exited || active_child.as_ref().is_some_and(|(sid, _, _)| *sid != desired_sid)
                }
                (Some(_), None) => true,
            };

            if need_respawn {
                if let Some((old_sid, old_proc, _)) = active_child.take() {
                    info!(
                        old_session = old_sid,
                        next_session = ?target_sid,
                        "reaping previous session helper before session transition/respawn"
                    );
                    terminate_and_reap_child(old_proc);
                }

                if let Some(sid) = target_sid {
                    match spawn_session_helper_in_session(sid) {
                        Ok(proc_h) => {
                            if let Some(ref job) = child_job {
                                let _ = AssignProcessToJobObject(job.raw(), proc_h.raw());
                            }
                            info!(session = sid, "spawned SYSTEM session helper in active session");
                            active_child = Some((sid, proc_h, Instant::now()));
                        }
                        Err(e) => {
                            consecutive_failures = consecutive_failures.saturating_add(1);
                            if consecutive_failures <= 3 || consecutive_failures.is_multiple_of(20) {
                                warn!(
                                    error = %e,
                                    session = sid,
                                    failures = consecutive_failures,
                                    "failed to spawn session helper; will retry with backoff"
                                );
                            }
                        }
                    }
                }
            }

            let idle_wait_ms = if active_child.is_some() {
                1500
            } else if consecutive_failures == 0 {
                1000
            } else {
                (300u32.saturating_mul(1u32 << consecutive_failures.min(3))).min(2000)
            };

            let wait_res = if let Some((_, ref child_proc, _)) = active_child {
                let handles = [stop_ev.raw(), session_ev.raw(), child_proc.raw()];
                WaitForMultipleObjects(&handles, false, idle_wait_ms)
            } else {
                let handles = [stop_ev.raw(), session_ev.raw()];
                WaitForMultipleObjects(&handles, false, idle_wait_ms)
            };

            if wait_res == WAIT_OBJECT_0 {
                break;
            }
            if active_child
                .as_ref()
                .is_some_and(|(_, p, _)| WaitForSingleObject(p.raw(), 0) == WAIT_OBJECT_0)
            {
                consecutive_failures = consecutive_failures.saturating_add(1);
                let backoff_ms =
                    (250u32.saturating_mul(1u32 << consecutive_failures.min(3))).min(1500);
                let handles = [stop_ev.raw(), session_ev.raw()];
                let _ = WaitForMultipleObjects(&handles, false, backoff_ms);
            }
        }

        stop_flag.store(true, Ordering::Release);
        let _ = SetEvent(stop_ev.raw());
        if let Some((_, child_proc, _)) = active_child.take() {
            terminate_and_reap_child(child_proc);
        }
        drop(child_job);
        if let Some(h) = sas_thread {
            let _ = h.join();
        }
        if let Ok(mut guard) = SERVICE_STATE.lock() {
            *guard = None;
        }
        report_service_status(status_handle, SERVICE_STOPPED.0, 0);
    }

    pub fn run_windows_service_main() -> Result<()> {
        let mut svc_name_w = to_wide_null(SYSTEM_SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(svc_name_w.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR::null(),
                lpServiceProc: None,
            },
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())
                .map_err(|e| anyhow!("StartServiceCtrlDispatcherW 失败（仅可由 Windows SCM 启动）: {e}"))?;
        }
        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub use win_impl::{
    ensure_software_sas_policy, install_and_start_system_service,
    install_and_start_system_service_elevated, invoke_send_sas_direct, ping_system_helper,
    query_system_service_status, request_service_send_sas, run_helper_pipe_server,
    run_helper_pipe_server_on, run_windows_service_main, stop_and_uninstall_system_service,
    stop_and_uninstall_system_service_elevated, stop_system_service_if_running,
    sync_existing_service_if_elevated, ShmFrameReader, ShmFrameWriter, SystemHelperClient,
};

#[cfg(not(target_os = "windows"))]
mod stub_impl {
    use super::*;

    pub fn query_system_service_status() -> SystemServiceStatus {
        SystemServiceStatus::default()
    }
    pub fn install_and_start_system_service() -> Result<SystemServiceStatus> {
        Err(anyhow!("仅 Windows 支持系统权限服务"))
    }
    pub fn install_and_start_system_service_elevated() -> Result<()> {
        Err(anyhow!("仅 Windows 支持系统权限服务"))
    }
    pub fn stop_and_uninstall_system_service() -> Result<SystemServiceStatus> {
        Err(anyhow!("仅 Windows 支持系统权限服务"))
    }
    pub fn stop_and_uninstall_system_service_elevated() -> Result<()> {
        Err(anyhow!("仅 Windows 支持系统权限服务"))
    }
    pub fn stop_system_service_if_running() -> Result<()> {
        Ok(())
    }
    pub fn sync_existing_service_if_elevated() {}
    pub fn run_windows_service_main() -> Result<()> {
        Err(anyhow!("仅 Windows 支持系统权限服务"))
    }
    pub fn request_service_send_sas() -> Result<()> {
        Err(anyhow!("仅 Windows 支持 SendSAS"))
    }
    pub fn ping_system_helper(_timeout_ms: u32) -> Result<(u32, bool, String, u32)> {
        Err(anyhow!("仅 Windows 支持系统权限助手"))
    }
    pub struct SystemHelperClient;
    impl SystemHelperClient {
        pub fn connect(_timeout_ms: u32) -> Result<Self> {
            Err(anyhow!("仅 Windows 支持系统权限助手"))
        }
        pub fn request(&mut self, _req: &HelperRequest) -> Result<HelperResponse> {
            Err(anyhow!("仅 Windows 支持系统权限助手"))
        }
    }
    pub struct ShmFrameWriter;
    impl ShmFrameWriter {
        pub fn create(_size: usize, _client_user_sid: Option<&str>) -> Result<Self> {
            Err(anyhow!("仅 Windows 支持共享内存"))
        }
        pub fn name(&self) -> &str {
            ""
        }
        pub fn size(&self) -> usize {
            0
        }
        pub fn as_mut_slice(&mut self) -> &mut [u8] {
            &mut []
        }
    }
    pub struct ShmFrameReader;
    impl ShmFrameReader {
        pub fn open(_name: &str, _size: usize) -> Result<Self> {
            Err(anyhow!("仅 Windows 支持共享内存"))
        }
        pub fn name(&self) -> &str {
            ""
        }
        pub fn size(&self) -> usize {
            0
        }
        pub fn copy_prefix(&self, _byte_len: usize) -> Result<Vec<u8>> {
            Err(anyhow!("仅 Windows 支持共享内存"))
        }
    }
    pub fn run_helper_pipe_server<F>(
        _stop: Arc<AtomicBool>,
        _parent_pid: Option<u32>,
        _handler_factory: F,
    ) -> Result<()>
    where
        F: Fn(HelperClientIdentity) -> Box<dyn HelperConnectionHandler> + Send + Sync + 'static,
    {
        Err(anyhow!("仅 Windows 支持系统权限助手"))
    }
}

#[cfg(not(target_os = "windows"))]
pub use stub_impl::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_windows_exe_paths_and_extracts_service_cmdline() {
        assert_eq!(
            normalize_windows_exe_path(r#"\\?\C:\Program Files\RemoteDesktop/rd-desktop.exe"#),
            r"c:\program files\remotedesktop\rd-desktop.exe"
        );
        assert_eq!(
            extract_exe_from_service_cmdline(
                r#""C:\Program Files\RemoteDesktop\rd-desktop.exe" --service"#
            ),
            r"C:\Program Files\RemoteDesktop\rd-desktop.exe"
        );
        assert_eq!(
            extract_exe_from_service_cmdline(r"F:\远程桌面\rd-desktop.exe --service"),
            r"F:\远程桌面\rd-desktop.exe"
        );
    }

    #[test]
    fn service_status_query_does_not_panic_for_standard_user() {
        let st = query_system_service_status();
        assert_eq!(st.service_name, SYSTEM_SERVICE_NAME);
        assert!(!st.message.is_empty());
    }

    #[test]
    fn selects_interactive_session_across_boot_logoff_and_rdp_transitions() {
        // 1. Fresh boot waiting at Winlogon screen (Session 1 WTSConnected, Session 0 services)
        assert_eq!(
            select_target_session_id(1, &[(0, 4), (1, 1), (65536, 6)]),
            Some(1)
        );
        // 2. Logoff transition window where console_sid is transiently 0xFFFF_FFFF and no active session yet
        assert_eq!(
            select_target_session_id(u32::MAX, &[(0, 4), (65536, 6)]),
            None
        );
        // 3. Logoff recreated Session 2 at login screen while console_sid transiently lags
        assert_eq!(
            select_target_session_id(u32::MAX, &[(0, 4), (2, 1), (65536, 6)]),
            Some(2)
        );
        // 4. RDP session 3 is WTSActive (0) while physical console session 1 is WTSDisconnected (4)
        assert_eq!(
            select_target_session_id(1, &[(0, 4), (1, 4), (3, 0), (65536, 6)]),
            Some(3)
        );
        // 5. Never selects Session 0 even if erroneously reported
        assert_eq!(select_target_session_id(0, &[(0, 0)]), None);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn shared_memory_writer_and_reader_roundtrip_bgra_frame() {
        let mut writer = ShmFrameWriter::create(4096, None).expect("create shm writer");
        let name = writer.name().to_string();
        assert!(name.starts_with("Local\\RdSysFrame_"));
        for (i, b) in writer.as_mut_slice().iter_mut().enumerate() {
            *b = (i % 251) as u8;
        }
        let reader = ShmFrameReader::open(&name, 4096).expect("open shm reader");
        let copied = reader.copy_prefix(4096).expect("copy shm prefix");
        assert_eq!(copied.len(), 4096);
        assert_eq!(copied[0], 0);
        assert_eq!(copied[250], 250);
        assert_eq!(copied[251], 0);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn authenticated_named_pipe_and_shm_roundtrip_end_to_end() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        struct TestHandler {
            client: HelperClientIdentity,
            shm: Option<ShmFrameWriter>,
        }
        impl HelperConnectionHandler for TestHandler {
            fn handle(&mut self, req: HelperRequest) -> HelperResponse {
                match req {
                    HelperRequest::Ping => HelperResponse::Pong {
                        session_id: self.client.session_id,
                        running_as_system: false,
                        desktop_name: "Winlogon".into(),
                        pid: self.client.pid,
                    },
                    HelperRequest::CaptureStart { .. } => {
                        let mut shm =
                            ShmFrameWriter::create(64 * 64 * 4, self.client.user_sid.as_deref())
                                .expect("shm create");
                        for px in shm.as_mut_slice().as_chunks_mut::<4>().0 {
                            *px = [0x12, 0x34, 0x56, 0xFF];
                        }
                        let name = shm.name().to_string();
                        let size = shm.size() as u64;
                        self.shm = Some(shm);
                        HelperResponse::CaptureStarted {
                            shm_name: name,
                            shm_size: size,
                            display: DisplayInfo {
                                id: "display-0".into(),
                                numeric_id: 0,
                                name: "Winlogon-Display".into(),
                                adapter_name: "Test".into(),
                                width: 64,
                                height: 64,
                                refresh_hz: 60,
                                x: 0,
                                y: 0,
                                rotation: rd_core::DisplayRotation::Deg0,
                                is_primary: true,
                                scale_factor: 1.0,
                            },
                            desktop_name: "Winlogon".into(),
                        }
                    }
                    HelperRequest::SendInputs { items } => {
                        assert_eq!(items.len(), 1);
                        HelperResponse::Ok
                    }
                    HelperRequest::CaptureStop => {
                        self.shm = None;
                        HelperResponse::Ok
                    }
                    _ => HelperResponse::Ok,
                }
            }
        }

        let pipe_name = format!(
            r"\\.\pipe\RemoteDesktopHelperUnitTest_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        );
        let stop = Arc::new(AtomicBool::new(false));
        let srv_stop = Arc::clone(&stop);
        let srv_pipe = pipe_name.clone();
        let srv = std::thread::spawn(move || {
            let _ = run_helper_pipe_server_on(&srv_pipe, srv_stop, None, |client| {
                Box::new(TestHandler { client, shm: None })
            });
        });

        let mut client = None;
        for _ in 0..40 {
            if let Ok(c) = SystemHelperClient::connect_pipe(&pipe_name, 100) {
                client = Some(c);
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let mut client = client.expect("connect to authenticated test helper pipe");

        match client.request(&HelperRequest::Ping).expect("ping") {
            HelperResponse::Pong {
                desktop_name, pid, ..
            } => {
                assert_eq!(desktop_name, "Winlogon");
                assert_eq!(pid, std::process::id());
            }
            other => panic!("unexpected ping resp: {other:?}"),
        }

        match client
            .request(&HelperRequest::CaptureStart { display_id: None })
            .expect("capture start")
        {
            HelperResponse::CaptureStarted {
                shm_name,
                shm_size,
                display,
                ..
            } => {
                assert_eq!(display.width, 64);
                let reader = ShmFrameReader::open(&shm_name, shm_size as usize).expect("open shm");
                let bytes = reader.copy_prefix(16).expect("copy");
                assert_eq!(&bytes[0..4], &[0x12, 0x34, 0x56, 0xFF]);
            }
            other => panic!("unexpected capture start resp: {other:?}"),
        }

        let inp_resp = client
            .request(&HelperRequest::SendInputs {
                items: vec![HelperInputItem::Mouse {
                    dx: 0,
                    dy: 0,
                    mouse_data: 0,
                    flags: 1,
                }],
            })
            .expect("send inputs");
        assert!(matches!(inp_resp, HelperResponse::Ok));

        let _ = client.request(&HelperRequest::CaptureStop);
        drop(client);
        stop.store(true, Ordering::Release);
        let _ = srv.join();
    }
}
