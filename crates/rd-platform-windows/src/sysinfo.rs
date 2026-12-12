use std::path::{Path, PathBuf};

pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| {
            if cfg!(target_os = "macos") {
                "macOS-Device".to_string()
            } else if cfg!(target_os = "linux") {
                "Linux-Device".to_string()
            } else if cfg!(target_os = "android") {
                "Android-Device".to_string()
            } else if cfg!(target_os = "ios") {
                "iOS-Device".to_string()
            } else {
                "Windows-PC".to_string()
            }
        })
}

pub fn default_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("RemoteDesktop");
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(xdg).join("remote-desktop");
        }
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(".config").join("remote-desktop");
        }
    }
    PathBuf::from(".remote-desktop")
}

pub fn default_receive_dir(data_dir: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        let dl = PathBuf::from(profile).join("Downloads").join("RemoteDesktop");
        return dl;
    }
    data_dir.join("downloads")
}

/// Restricts directory/file access permissions where supported.
pub fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

/// Returns `true` when the current process token is elevated (Administrator on Windows).
/// Non-elevated host processes cannot inject input into elevated foreground windows due to Windows UIPI.
pub fn is_process_elevated() -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use std::mem::size_of;
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return false;
            }
            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut TOKEN_ELEVATION as *mut c_void),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// Proactively detects whether Windows UIPI (User Interface Privilege Isolation) will silently
/// discard `SendInput` calls targeting the current foreground window.
///
/// On Windows, when an unelevated (Medium Integrity) host calls `SendInput` while an elevated
/// (High Integrity) foreground window is active (e.g. Task Manager, Admin PowerShell, elevated IDE,
/// or Mihomo/Clash GUI), `SendInput` still returns `> 0` even though Windows drops the events.
/// Returns `Some(reason)` when UIPI blocking is detected, or `None` when injection is permitted.
pub fn check_foreground_uipi_blocked() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use std::mem::size_of;
        use windows::Win32::Foundation::{CloseHandle, ERROR_ACCESS_DENIED, HANDLE};
        use windows::Win32::Security::{
            GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, OpenProcessToken, PROCESS_QUERY_LIMITED_INFORMATION,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, GetWindowThreadProcessId,
        };

        if is_process_elevated() {
            return None;
        }

        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == std::process::id() {
                return None;
            }

            let proc_handle = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => h,
                Err(e) => {
                    if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                        return Some(format!(
                            "UIPI 拦截风险：当前前景窗口 (PID={pid}) 属于高权限或受保护进程，标准权限被控端无法向其注入键鼠"
                        ));
                    }
                    return None;
                }
            };

            let mut token = HANDLE::default();
            let tok_res = OpenProcessToken(proc_handle, TOKEN_QUERY, &mut token);
            if let Err(e) = tok_res {
                let _ = CloseHandle(proc_handle);
                if e.code() == ERROR_ACCESS_DENIED.to_hresult() {
                    return Some(format!(
                        "UIPI 拦截风险：当前前景窗口 (PID={pid}) 令牌受管理员权限保护，标准权限被控端无法向其注入键鼠"
                    ));
                }
                return None;
            }

            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut TOKEN_ELEVATION as *mut c_void),
                size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            let _ = CloseHandle(proc_handle);

            if ok && elev.TokenIsElevated != 0 {
                return Some(format!(
                    "UIPI 拦截风险：当前前景窗口 (PID={pid}) 以管理员权限运行，标准权限被控端的 SendInput 会被 Windows 静默拦截"
                ));
            }
            None
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Launches a new instance of the current executable via the standard Windows UAC `"runas"` verb.
/// Never bypasses UAC; returns an error if the user declines the elevation prompt.
pub fn relaunch_elevated() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    {
        use anyhow::{anyhow, Context};
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let exe = std::env::current_exe().context("无法获取当前程序路径")?;
        let exe_w: Vec<u16> = exe
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let args_joined = std::env::args_os()
            .skip(1)
            .map(|a| {
                let s = a.to_string_lossy();
                if s.contains(' ') || s.contains('"') {
                    format!("\"{}\"", s.replace('"', "\\\""))
                } else {
                    s.into_owned()
                }
            })
            .collect::<Vec<_>>()
            .join(" ");
        let args_w: Vec<u16> = args_joined
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();

        let cwd_w: Option<Vec<u16>> = std::env::current_dir().ok().map(|p| {
            p.as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect()
        });

        let hinst = unsafe {
            ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(exe_w.as_ptr()),
                if args_joined.is_empty() {
                    PCWSTR::null()
                } else {
                    PCWSTR(args_w.as_ptr())
                },
                cwd_w
                    .as_ref()
                    .map(|v| PCWSTR(v.as_ptr()))
                    .unwrap_or(PCWSTR::null()),
                SW_SHOWNORMAL,
            )
        };
        let code = hinst.0 as isize;
        if code <= 32 {
            return Err(anyhow!(
                "无法以管理员身份重启（用户取消了 UAC 提权或系统拒绝，code={code}）"
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err(anyhow::anyhow!("仅 Windows 支持 UAC 管理员提权重启"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsInstallerKind {
    Nsis,
    Msi,
}

fn validate_installer_launch_args(
    installer_path: &Path,
    kind: WindowsInstallerKind,
) -> anyhow::Result<String> {
    if !installer_path.is_absolute() {
        return Err(anyhow::anyhow!("安装程序路径必须为绝对路径"));
    }
    let path_str = installer_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("安装程序路径包含无效 UTF-8 字符"))?;
    if path_str.contains('"')
        || path_str.contains('\r')
        || path_str.contains('\n')
        || path_str.contains('\0')
    {
        return Err(anyhow::anyhow!("安装程序路径包含非法控制字符或引号"));
    }
    let ext = installer_path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    match kind {
        WindowsInstallerKind::Nsis if ext != "exe" => {
            return Err(anyhow::anyhow!("NSIS 安装程序扩展名必须为 .exe"));
        }
        WindowsInstallerKind::Msi if ext != "msi" => {
            return Err(anyhow::anyhow!("MSI 安装程序扩展名必须为 .msi"));
        }
        _ => {}
    }
    if !installer_path.is_file() {
        return Err(anyhow::anyhow!(
            "安装程序文件不存在或不可访问: {}",
            installer_path.display()
        ));
    }
    Ok(path_str.to_string())
}

fn validate_https_external_url(url: &str) -> anyhow::Result<()> {
    if !url.starts_with("https://") {
        return Err(anyhow::anyhow!("仅允许打开 HTTPS 协议链接"));
    }
    if url
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || c == '"')
    {
        return Err(anyhow::anyhow!("目标链接包含空白、引号或非法控制字符"));
    }
    Ok(())
}

/// Launches a verified NSIS (`.exe`) or WiX (`.msi`) installer on Windows in passive update mode
/// with automatic app relaunch after installation completes.
pub fn launch_windows_installer(
    installer_path: &Path,
    kind: WindowsInstallerKind,
) -> anyhow::Result<()> {
    let path_str = validate_installer_launch_args(installer_path, kind)?;
    #[cfg(target_os = "windows")]
    {
        use anyhow::anyhow;
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let (file_w, params_w, dir_w): (Vec<u16>, Vec<u16>, Option<Vec<u16>>) = match kind {
            WindowsInstallerKind::Nsis => {
                let file = path_str
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let params = "/P /UPDATE /R"
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let parent = installer_path.parent().map(|p| {
                    p.as_os_str()
                        .to_string_lossy()
                        .encode_utf16()
                        .chain(std::iter::once(0))
                        .collect()
                });
                (file, params, parent)
            }
            WindowsInstallerKind::Msi => {
                let msiexec = std::env::var("SYSTEMROOT")
                    .map(|root| format!("{root}\\System32\\msiexec.exe"))
                    .unwrap_or_else(|_| "msiexec.exe".to_string());
                let file = msiexec
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                let params_str = format!(
                    "/i \"{path_str}\" /passive /promptrestart AUTOLAUNCHAPP=True"
                );
                let params = params_str
                    .encode_utf16()
                    .chain(std::iter::once(0))
                    .collect();
                (file, params, None)
            }
        };

        let hinst = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(file_w.as_ptr()),
                PCWSTR(params_w.as_ptr()),
                dir_w
                    .as_ref()
                    .map(|v| PCWSTR(v.as_ptr()))
                    .unwrap_or(PCWSTR::null()),
                SW_SHOWNORMAL,
            )
        };
        let code = hinst.0 as isize;
        if code <= 32 {
            return Err(anyhow!(
                "无法启动安装程序（用户取消了 UAC 提权或系统拒绝执行，ShellExecuteW code={code}）"
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (path_str, kind);
        Err(anyhow::anyhow!("仅 Windows 支持启动原生安装包"))
    }
}

/// Attaches stdout/stderr to the parent terminal console on Windows when launched from
/// PowerShell/cmd in release builds (`windows_subsystem = "windows"`), ignoring errors when
/// launched from Explorer/SCM without a parent console.
pub fn attach_parent_console_if_available() {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// Opens a validated `https://` URL in the user's default browser.
pub fn open_https_url(url: &str) -> anyhow::Result<()> {
    validate_https_external_url(url)?;
    #[cfg(target_os = "windows")]
    {
        use anyhow::anyhow;
        use windows::core::{w, PCWSTR};
        use windows::Win32::UI::Shell::ShellExecuteW;
        use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

        let url_w: Vec<u16> = url.encode_utf16().chain(std::iter::once(0)).collect();
        let hinst = unsafe {
            ShellExecuteW(
                None,
                w!("open"),
                PCWSTR(url_w.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            )
        };
        let code = hinst.0 as isize;
        if code <= 32 {
            return Err(anyhow!("打开外部浏览器失败 (ShellExecuteW code={code})"));
        }
        Ok(())
    }
    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("open")
            .arg(url)
            .status()
            .map_err(|e| anyhow::anyhow!("无法调用 macOS open 打开链接: {e}"))?;
        if !status.success() {
            return Err(anyhow::anyhow!("打开外部浏览器失败 (exit={status})"));
        }
        Ok(())
    }
    #[cfg(target_os = "linux")]
    {
        let status = std::process::Command::new("xdg-open")
            .arg(url)
            .status()
            .map_err(|e| anyhow::anyhow!("无法调用 xdg-open 打开链接: {e}"))?;
        if !status.success() {
            return Err(anyhow::anyhow!("打开外部浏览器失败 (exit={status})"));
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        let _ = url;
        Err(anyhow::anyhow!("移动端请在系统浏览器中访问发布页面"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_elevation_probe_succeeds() {
        // Must execute cleanly on both standard and elevated Windows tokens without panicking.
        let _elevated = is_process_elevated();
        let _uipi = check_foreground_uipi_blocked();
    }

    #[test]
    fn installer_and_url_validators_reject_unsafe_inputs() {
        assert!(validate_installer_launch_args(
            Path::new("relative-setup.exe"),
            WindowsInstallerKind::Nsis
        )
        .is_err());

        let tmp = std::env::temp_dir().join(format!("rd_test_{}.txt", std::process::id()));
        std::fs::write(&tmp, b"test").unwrap();
        assert!(validate_installer_launch_args(&tmp, WindowsInstallerKind::Nsis).is_err());
        assert!(validate_installer_launch_args(&tmp, WindowsInstallerKind::Msi).is_err());
        let _ = std::fs::remove_file(&tmp);

        let missing_exe = std::env::temp_dir().join("definitely_missing_rd_installer_12345.exe");
        assert!(
            validate_installer_launch_args(&missing_exe, WindowsInstallerKind::Nsis).is_err()
        );

        assert!(validate_https_external_url("http://github.com").is_err());
        assert!(validate_https_external_url("javascript:alert(1)").is_err());
        assert!(validate_https_external_url("https://github.com/test with space").is_err());
        assert!(
            validate_https_external_url("https://github.com/wy32428011/remote-desktop/releases")
                .is_ok()
        );
    }
}
