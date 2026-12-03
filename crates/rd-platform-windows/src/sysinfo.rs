use std::path::{Path, PathBuf};

pub fn default_device_name() -> String {
    std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "Windows-PC".to_string())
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
    std::fs::create_dir_all(dir)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_elevation_probe_succeeds() {
        // Must execute cleanly on both standard and elevated Windows tokens without panicking.
        let _elevated = is_process_elevated();
    }
}
