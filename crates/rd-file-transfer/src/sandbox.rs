use rd_core::{RdError, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

fn is_reparse_or_symlink(path: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Ok(true);
            }
            #[cfg(target_os = "windows")]
            {
                use std::os::windows::fs::MetadataExt;
                const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(RdError::FileTransfer(format!(
            "检查目标路径元数据失败 ({}): {e}",
            path.display()
        ))),
    }
}

/// Validates an untrusted remote filename and resolves a sandboxed path under `base_dir`.
/// Rejects path traversal (`..`), separators, drive prefixes, control characters,
/// Windows reserved device names, and symlinks / reparse points.
pub fn resolve_safe_receive_path(base_dir: &Path, untrusted_name: &str) -> Result<PathBuf> {
    if untrusted_name.is_empty() || untrusted_name.len() > 240 {
        return Err(RdError::FileTransfer("文件名长度非法或为空".into()));
    }
    if untrusted_name == "." || untrusted_name == ".." {
        return Err(RdError::FileTransfer("禁止使用相对目录名".into()));
    }
    if untrusted_name.contains('/') || untrusted_name.contains('\\') || untrusted_name.contains(':')
    {
        return Err(RdError::FileTransfer(format!(
            "文件名包含非法路径分隔符或盘符: {untrusted_name}"
        )));
    }
    if untrusted_name
        .chars()
        .any(|c| c.is_control() || matches!(c, '<' | '>' | '"' | '|' | '?' | '*'))
    {
        return Err(RdError::FileTransfer(format!(
            "文件名包含非法控制字符或系统保留符号: {untrusted_name}"
        )));
    }
    if untrusted_name.ends_with('.') || untrusted_name.ends_with(' ') || untrusted_name.starts_with(' ')
    {
        return Err(RdError::FileTransfer(format!(
            "文件名首尾包含非法空格或点号: {untrusted_name}"
        )));
    }

    let stem = untrusted_name
        .split('.')
        .next()
        .unwrap_or(untrusted_name)
        .to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&stem.as_str()) {
        return Err(RdError::FileTransfer(format!(
            "拒绝 Windows 系统保留设备文件名: {untrusted_name}"
        )));
    }

    let rel = Path::new(untrusted_name);
    let mut comps = rel.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(_)), None) => {}
        _ => {
            return Err(RdError::FileTransfer(format!(
                "文件名必须为单层普通文件名: {untrusted_name}"
            )));
        }
    }

    std::fs::create_dir_all(base_dir)
        .map_err(|e| RdError::FileTransfer(format!("创建文件接收根目录失败: {e}")))?;
    if is_reparse_or_symlink(base_dir)? {
        return Err(RdError::FileTransfer(
            "安全拒绝：文件接收根目录不得为符号链接或重解析点".into(),
        ));
    }

    let base_canon = std::fs::canonicalize(base_dir)
        .map_err(|e| RdError::FileTransfer(format!("规范化接收根目录失败: {e}")))?;
    let target = base_canon.join(untrusted_name);
    if target.parent() != Some(base_canon.as_path()) {
        return Err(RdError::FileTransfer("检测到目录逃逸尝试".into()));
    }
    if is_reparse_or_symlink(&target)? {
        return Err(RdError::FileTransfer(format!(
            "安全拒绝：目标路径是符号链接或重解析点: {}",
            target.display()
        )));
    }

    let part = make_part_path(&target);
    if is_reparse_or_symlink(&part)? {
        return Err(RdError::FileTransfer(format!(
            "安全拒绝：临时续传路径是符号链接或重解析点: {}",
            part.display()
        )));
    }

    Ok(target)
}

pub fn make_part_path(final_path: &Path) -> PathBuf {
    let mut os: OsString = final_path.as_os_str().to_os_string();
    os.push(".rdpart");
    PathBuf::from(os)
}
