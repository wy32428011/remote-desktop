//! Windows user-login autostart controller backed by the documented registry key
//! `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`.
//!
//! Writes a strictly quoted executable path plus `--minimized` (`"<exe_path>" --minimized`)
//! so paths containing spaces or non-ASCII characters launch safely in silent background mode.

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::system_service::normalize_windows_exe_path;

pub const AUTOSTART_RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
pub const AUTOSTART_VALUE_NAME: &str = "RemoteDesktop";
pub const AUTOSTART_MINIMIZED_ARG: &str = "--minimized";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub command: Option<String>,
    pub exe_matches_current: bool,
    pub minimized_arg_present: bool,
    pub registry_value_name: String,
}

impl Default for AutostartStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            command: None,
            exe_matches_current: false,
            minimized_arg_present: false,
            registry_value_name: AUTOSTART_VALUE_NAME.to_string(),
        }
    }
}

/// Strips Windows extended-length verbatim prefix (`\\?\`) for Run-key shell compatibility
/// and validates that the executable path is absolute and free of injection characters.
pub fn sanitize_autostart_exe_path(exe_path: &Path) -> Result<String> {
    let raw = exe_path
        .to_str()
        .ok_or_else(|| anyhow!("可执行文件路径包含无效 UTF-8 字符"))?
        .trim();
    if raw.is_empty() {
        return Err(anyhow!("可执行文件路径不能为空"));
    }
    if raw.contains('"') || raw.contains('\r') || raw.contains('\n') || raw.contains('\0') {
        return Err(anyhow!("可执行文件路径包含非法引号或控制字符"));
    }
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(raw);
    let candidate = Path::new(stripped);
    let looks_windows_abs = stripped.len() >= 3
        && stripped.as_bytes()[0].is_ascii_alphabetic()
        && stripped.as_bytes()[1] == b':'
        && (stripped.as_bytes()[2] == b'\\' || stripped.as_bytes()[2] == b'/');
    if !candidate.is_absolute() && !looks_windows_abs {
        return Err(anyhow!("开机自启程序路径必须为绝对路径: {stripped}"));
    }
    Ok(stripped.to_string())
}

/// Formats a Windows `Run` registry command line with strict double-quoting around the executable
/// and `--minimized` (plus any validated extra flags).
pub fn format_autostart_command(exe_path: &Path, args: &[&str]) -> Result<String> {
    let clean_exe = sanitize_autostart_exe_path(exe_path)?;
    let mut cmd = format!("\"{clean_exe}\"");
    for arg in args {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.contains('"')
            || trimmed.contains('\r')
            || trimmed.contains('\n')
            || trimmed.contains('\0')
        {
            return Err(anyhow!("开机自启启动参数包含非法字符: {trimmed}"));
        }
        cmd.push(' ');
        if trimmed.chars().any(char::is_whitespace) {
            cmd.push('"');
            cmd.push_str(trimmed);
            cmd.push('"');
        } else {
            cmd.push_str(trimmed);
        }
    }
    Ok(cmd)
}

/// Formats the canonical silent-background autostart command: `"<exe_path>" --minimized`.
pub fn format_minimized_autostart_command(exe_path: &Path) -> Result<String> {
    format_autostart_command(exe_path, &[AUTOSTART_MINIMIZED_ARG])
}

/// Parses a Windows `Run` registry command line into `(executable_path, arguments)`.
pub fn parse_autostart_command(raw_cmd: &str) -> Option<(String, Vec<String>)> {
    let trimmed = raw_cmd.trim().trim_end_matches('\0').trim();
    if trimmed.is_empty() {
        return None;
    }

    let (exe, mut rest) = if let Some(after_quote) = trimmed.strip_prefix('"') {
        let end_quote = after_quote.find('"')?;
        let exe_part = after_quote[..end_quote].trim().to_string();
        (exe_part, after_quote[end_quote + 1..].trim())
    } else {
        let split_idx = trimmed.find(char::is_whitespace).unwrap_or(trimmed.len());
        let exe_part = trimmed[..split_idx].trim().to_string();
        (exe_part, trimmed[split_idx..].trim())
    };

    if exe.is_empty() {
        return None;
    }

    let mut args = Vec::new();
    while !rest.is_empty() {
        if let Some(after_q) = rest.strip_prefix('"') {
            if let Some(end_q) = after_q.find('"') {
                args.push(after_q[..end_q].to_string());
                rest = after_q[end_q + 1..].trim_start();
            } else {
                args.push(after_q.to_string());
                break;
            }
        } else {
            let next_ws = rest.find(char::is_whitespace).unwrap_or(rest.len());
            args.push(rest[..next_ws].to_string());
            rest = rest[next_ws..].trim_start();
        }
    }

    Some((exe, args))
}

/// Evaluates a raw registry command string against an expected current executable path.
pub fn evaluate_autostart_entry(
    raw_cmd: Option<&str>,
    current_exe: Option<&Path>,
    value_name: &str,
) -> AutostartStatus {
    let Some(cmd_str) = raw_cmd.map(|s| s.trim_end_matches('\0').trim()).filter(|s| !s.is_empty())
    else {
        return AutostartStatus {
            registry_value_name: value_name.to_string(),
            ..AutostartStatus::default()
        };
    };

    let current_norm = current_exe
        .and_then(|p| p.to_str())
        .map(normalize_windows_exe_path)
        .unwrap_or_default();

    let (exe_matches_current, minimized_arg_present) =
        if let Some((parsed_exe, args)) = parse_autostart_command(cmd_str) {
            let matches_exe = !current_norm.is_empty()
                && normalize_windows_exe_path(&parsed_exe) == current_norm;
            let has_min = args
                .iter()
                .any(|a| a.eq_ignore_ascii_case(AUTOSTART_MINIMIZED_ARG));
            (matches_exe, has_min)
        } else {
            (false, false)
        };

    AutostartStatus {
        enabled: true,
        command: Some(cmd_str.to_string()),
        exe_matches_current,
        minimized_arg_present,
        registry_value_name: value_name.to_string(),
    }
}

fn current_exe_path() -> Result<PathBuf> {
    std::env::current_exe().context("无法获取当前客户端可执行文件路径")
}

#[cfg(target_os = "windows")]
mod win_reg {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW,
        RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_EXPAND_SZ,
        REG_OPTION_NON_VOLATILE, REG_SZ, REG_VALUE_TYPE,
    };

    fn to_wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    struct OwnedHkey(HKEY);
    impl Drop for OwnedHkey {
        fn drop(&mut self) {
            if !self.0.is_invalid() && !self.0 .0.is_null() {
                unsafe {
                    let _ = RegCloseKey(self.0);
                }
            }
        }
    }

    pub(super) fn read_hkcu_string_value(subkey: &str, value_name: &str) -> Result<Option<String>> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value_name);
        let mut hkey = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_READ,
                &mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if open_err.0 != 0 {
            return Err(anyhow!(
                "打开注册表项 HKCU\\{subkey} 失败 (win32={})",
                open_err.0
            ));
        }
        let guard = OwnedHkey(hkey);

        let mut val_type = REG_VALUE_TYPE(0);
        let mut byte_len: u32 = 0;
        let q1 = unsafe {
            RegQueryValueExW(
                guard.0,
                PCWSTR(value_w.as_ptr()),
                None,
                Some(&mut val_type),
                None,
                Some(&mut byte_len),
            )
        };
        if q1 == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        if q1.0 != 0 {
            return Err(anyhow!(
                "读取注册表值 {value_name} 失败 (win32={})",
                q1.0
            ));
        }
        if (val_type != REG_SZ && val_type != REG_EXPAND_SZ) || byte_len == 0 {
            return Ok(None);
        }
        if byte_len > 32 * 1024 {
            return Err(anyhow!("注册表开机自启项长度超出安全上限: {byte_len}"));
        }

        let u16_cap = (byte_len as usize).div_ceil(2) + 1;
        let mut buf_u16 = vec![0u16; u16_cap];
        let mut actual_bytes = (buf_u16.len() * 2) as u32;
        let q2 = unsafe {
            RegSetOrQueryHelper::query(
                guard.0,
                PCWSTR(value_w.as_ptr()),
                &mut val_type,
                buf_u16.as_mut_ptr() as *mut u8,
                &mut actual_bytes,
            )
        };
        if q2.0 != 0 {
            return Err(anyhow!(
                "读取注册表值内容 {value_name} 失败 (win32={})",
                q2.0
            ));
        }
        let used_u16 = (actual_bytes as usize / 2).min(buf_u16.len());
        let slice = &buf_u16[..used_u16];
        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
        Ok(Some(String::from_utf16_lossy(&slice[..end])))
    }

    struct RegSetOrQueryHelper;
    impl RegSetOrQueryHelper {
        unsafe fn query(
            hkey: HKEY,
            value_name: PCWSTR,
            val_type: &mut REG_VALUE_TYPE,
            data: *mut u8,
            data_len: &mut u32,
        ) -> windows::Win32::Foundation::WIN32_ERROR {
            RegQueryValueExW(
                hkey,
                value_name,
                None,
                Some(val_type),
                Some(data),
                Some(data_len),
            )
        }
    }

    pub(super) fn write_hkcu_string_value(
        subkey: &str,
        value_name: &str,
        command: &str,
    ) -> Result<()> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value_name);
        let cmd_w = to_wide_null(command);

        let mut hkey = HKEY::default();
        let err = unsafe {
            RegCreateKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            )
        };
        if err.0 != 0 {
            return Err(anyhow!(
                "打开或创建注册表项 HKCU\\{subkey} 失败 (win32={})",
                err.0
            ));
        }
        let guard = OwnedHkey(hkey);

        let bytes = unsafe {
            std::slice::from_raw_parts(cmd_w.as_ptr() as *const u8, cmd_w.len() * 2)
        };
        let set_err = unsafe {
            RegSetValueExW(
                guard.0,
                PCWSTR(value_w.as_ptr()),
                None,
                REG_SZ,
                Some(bytes),
            )
        };
        if set_err.0 != 0 {
            return Err(anyhow!(
                "写入开机自启注册表值 {value_name} 失败 (win32={})",
                set_err.0
            ));
        }
        Ok(())
    }

    pub(super) fn delete_hkcu_value(subkey: &str, value_name: &str) -> Result<()> {
        let subkey_w = to_wide_null(subkey);
        let value_w = to_wide_null(value_name);
        let mut hkey = HKEY::default();
        let open_err = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                PCWSTR(subkey_w.as_ptr()),
                None,
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if open_err == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        if open_err.0 != 0 {
            return Err(anyhow!(
                "打开注册表项 HKCU\\{subkey} 失败 (win32={})",
                open_err.0
            ));
        }
        let guard = OwnedHkey(hkey);
        let del_err = unsafe { RegDeleteValueW(guard.0, PCWSTR(value_w.as_ptr())) };
        if del_err != ERROR_FILE_NOT_FOUND && del_err.0 != 0 {
            return Err(anyhow!(
                "移除开机自启注册表值 {value_name} 失败 (win32={})",
                del_err.0
            ));
        }
        Ok(())
    }
}

/// Queries the current user's Windows Run registry autostart state for `RemoteDesktop`.
pub fn query_autostart_status() -> AutostartStatus {
    let cur_exe = current_exe_path().ok();
    #[cfg(target_os = "windows")]
    {
        let raw = win_reg::read_hkcu_string_value(AUTOSTART_RUN_SUBKEY, AUTOSTART_VALUE_NAME)
            .ok()
            .flatten();
        evaluate_autostart_entry(raw.as_deref(), cur_exe.as_deref(), AUTOSTART_VALUE_NAME)
    }
    #[cfg(not(target_os = "windows"))]
    {
        evaluate_autostart_entry(None, cur_exe.as_deref(), AUTOSTART_VALUE_NAME)
    }
}

/// Enables or disables Windows login autostart (`HKCU\Software\Microsoft\Windows\CurrentVersion\Run`).
/// When enabled, writes `"<current_exe>" --minimized`.
pub fn set_autostart_enabled(enabled: bool) -> Result<AutostartStatus> {
    let exe = current_exe_path()?;
    #[cfg(target_os = "windows")]
    {
        if enabled {
            let cmd = format_minimized_autostart_command(&exe)?;
            win_reg::write_hkcu_string_value(AUTOSTART_RUN_SUBKEY, AUTOSTART_VALUE_NAME, &cmd)?;
        } else {
            win_reg::delete_hkcu_value(AUTOSTART_RUN_SUBKEY, AUTOSTART_VALUE_NAME)?;
        }
        Ok(query_autostart_status())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exe;
        if enabled {
            Err(anyhow!("当前平台暂未启用 Windows 注册表开机自启支持"))
        } else {
            Ok(AutostartStatus::default())
        }
    }
}

/// Reconciles the Windows Run registry entry when `config_auto_start == true` (e.g. healing
/// a stale path after a portable executable move or update) without touching the registry
/// if `config_auto_start == false` and no entry is registered.
pub fn sync_autostart_with_config(config_auto_start: bool) -> Result<AutostartStatus> {
    let current = query_autostart_status();
    if config_auto_start {
        if !current.enabled || !current.exe_matches_current || !current.minimized_arg_present {
            return set_autostart_enabled(true);
        }
        Ok(current)
    } else if current.enabled {
        set_autostart_enabled(false)
    } else {
        Ok(current)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_and_parses_paths_with_spaces_unicode_and_verbatim_prefix() {
        let spaced = Path::new(r"\\?\C:\Program Files\Remote Desktop\rd-desktop.exe");
        let cmd = format_minimized_autostart_command(spaced).expect("format spaced path");
        assert_eq!(
            cmd,
            r#""C:\Program Files\Remote Desktop\rd-desktop.exe" --minimized"#
        );

        let (parsed_exe, parsed_args) = parse_autostart_command(&cmd).expect("parse cmd");
        assert_eq!(
            parsed_exe,
            r"C:\Program Files\Remote Desktop\rd-desktop.exe"
        );
        assert_eq!(parsed_args, vec!["--minimized".to_string()]);

        let unicode_path = Path::new(r"F:\远程桌面\客户端 目录\rd-desktop.exe");
        let ucmd = format_minimized_autostart_command(unicode_path).expect("format unicode path");
        assert_eq!(
            ucmd,
            r#""F:\远程桌面\客户端 目录\rd-desktop.exe" --minimized"#
        );

        let eval = evaluate_autostart_entry(Some(&ucmd), Some(unicode_path), AUTOSTART_VALUE_NAME);
        assert!(eval.enabled);
        assert!(eval.exe_matches_current);
        assert!(eval.minimized_arg_present);

        // Stale binary path detection
        let moved_path = Path::new(r"D:\NewFolder\rd-desktop.exe");
        let stale_eval =
            evaluate_autostart_entry(Some(&ucmd), Some(moved_path), AUTOSTART_VALUE_NAME);
        assert!(stale_eval.enabled);
        assert!(!stale_eval.exe_matches_current);
        assert!(stale_eval.minimized_arg_present);
    }

    #[test]
    fn parses_unquoted_and_multi_argument_commands() {
        let (exe, args) = parse_autostart_command(
            r#"C:\Tools\rd-desktop.exe --minimized --data-dir "C:\ProgramData\RD Host""#,
        )
        .expect("parse unquoted");
        assert_eq!(exe, r"C:\Tools\rd-desktop.exe");
        assert_eq!(
            args,
            vec![
                "--minimized".to_string(),
                "--data-dir".to_string(),
                r"C:\ProgramData\RD Host".to_string()
            ]
        );
        assert!(parse_autostart_command("   ").is_none());
        assert!(parse_autostart_command("\"unterminated").is_none());
    }

    #[test]
    fn rejects_relative_or_injection_unsafe_paths_and_args() {
        assert!(format_minimized_autostart_command(Path::new("rd-desktop.exe")).is_err());
        assert!(
            format_minimized_autostart_command(Path::new(r#"C:\bad"quote\rd-desktop.exe"#))
                .is_err()
        );
        assert!(format_autostart_command(
            Path::new(r"C:\Program Files\rd-desktop.exe"),
            &["--minimized\r\nmalicious"]
        )
        .is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn sandboxed_hkcu_registry_roundtrip_without_touching_system_run_key() {
        use windows::core::PCWSTR;
        use windows::Win32::System::Registry::{RegDeleteKeyW, HKEY_CURRENT_USER};

        let subkey = format!(
            r"Software\RemoteDesktop_AutostartSandboxTest_{}_{}",
            std::process::id(),
            rand::random::<u32>()
        );
        struct RegCleanup(String);
        impl Drop for RegCleanup {
            fn drop(&mut self) {
                let w: Vec<u16> = self.0.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    let _ = RegDeleteKeyW(HKEY_CURRENT_USER, PCWSTR(w.as_ptr()));
                }
            }
        }
        let _cleanup = RegCleanup(subkey.clone());

        let fake_exe = Path::new(r"C:\Program Files\远程桌面 Test\rd-desktop.exe");
        let cmd = format_minimized_autostart_command(fake_exe).expect("format cmd");

        assert_eq!(
            win_reg::read_hkcu_string_value(&subkey, AUTOSTART_VALUE_NAME).expect("read missing"),
            None
        );

        win_reg::write_hkcu_string_value(&subkey, AUTOSTART_VALUE_NAME, &cmd).expect("write reg");
        let read_back = win_reg::read_hkcu_string_value(&subkey, AUTOSTART_VALUE_NAME)
            .expect("read reg")
            .expect("value present");
        assert_eq!(read_back, cmd);

        let status = evaluate_autostart_entry(Some(&read_back), Some(fake_exe), AUTOSTART_VALUE_NAME);
        assert!(status.enabled);
        assert!(status.exe_matches_current);
        assert!(status.minimized_arg_present);

        win_reg::delete_hkcu_value(&subkey, AUTOSTART_VALUE_NAME).expect("delete reg");
        assert_eq!(
            win_reg::read_hkcu_string_value(&subkey, AUTOSTART_VALUE_NAME)
                .expect("read after delete"),
            None
        );
    }
}
