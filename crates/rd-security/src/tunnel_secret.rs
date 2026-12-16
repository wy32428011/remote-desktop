use rd_core::{RdError, Result};
use rd_platform_windows::dpapi;
use rd_platform_windows::sysinfo;
use std::path::{Path, PathBuf};
use tracing::info;
use zeroize::Zeroizing;

const TUNNEL_TOKEN_FILE_NAME: &str = "cloudflare_tunnel_token.dpapi";
const MIN_TUNNEL_TOKEN_LEN: usize = 16;
const MAX_TUNNEL_TOKEN_LEN: usize = 4096;

fn token_path(data_dir: &Path) -> PathBuf {
    data_dir.join(TUNNEL_TOKEN_FILE_NAME)
}

/// Normalizes and validates a Cloudflare Tunnel Token.
///
/// Accepts either the raw token string or a pasted Cloudflare dashboard command such as
/// `cloudflared service install <token>` / `cloudflared tunnel run --token <token>`,
/// strictly rejecting whitespace, control characters, and implausible lengths.
pub fn normalize_and_validate_cloudflare_tunnel_token(raw: &str) -> Result<Zeroizing<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RdError::Config("Cloudflare Tunnel Token 不能为空".into()));
    }

    // Allow users who copied the full `cloudflared service install <token>` or `--token <token>` snippet.
    let candidate = if trimmed.contains(char::is_whitespace) {
        let parts: Vec<&str> = trimmed.split_whitespace().collect();
        let extracted = parts
            .windows(2)
            .find_map(|w| {
                if w[0] == "--token" || w[0] == "install" {
                    Some(w[1])
                } else {
                    None
                }
            })
            .or_else(|| {
                parts
                    .iter()
                    .find_map(|p| p.strip_prefix("--token="))
            });
        match extracted {
            Some(tok) => tok.trim_matches(['"', '\'']),
            None => {
                return Err(RdError::Config(
                    "Tunnel Token 不能包含空白字符（请粘贴纯 Token 或 cloudflared service install 命令）"
                        .into(),
                ));
            }
        }
    } else {
        trimmed.trim_matches(['"', '\''])
    };

    if candidate.len() < MIN_TUNNEL_TOKEN_LEN || candidate.len() > MAX_TUNNEL_TOKEN_LEN {
        return Err(RdError::Config(format!(
            "Cloudflare Tunnel Token 长度无效（需为 {MIN_TUNNEL_TOKEN_LEN}..={MAX_TUNNEL_TOKEN_LEN} 字符）"
        )));
    }

    if !candidate
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'=' | b'+' | b'/'))
    {
        return Err(RdError::Config(
            "Cloudflare Tunnel Token 包含非法字符".into(),
        ));
    }

    Ok(Zeroizing::new(candidate.to_string()))
}

/// Encrypts and persists the Cloudflare Tunnel Token using Windows DPAPI (`CryptProtectData`),
/// never writing plaintext credentials to `config.toml` or SQLite.
pub fn save_cloudflare_tunnel_token(data_dir: &Path, raw: &str) -> Result<()> {
    let token = normalize_and_validate_cloudflare_tunnel_token(raw)?;
    let path = token_path(data_dir);
    if let Some(parent) = path.parent() {
        sysinfo::ensure_private_dir(parent)?;
    }
    let encrypted = dpapi::protect_bytes(token.as_bytes())?;
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|e| RdError::Security(format!("打开加密 Tunnel Token 文件失败: {e}")))?;
        f.write_all(&encrypted)
            .map_err(|e| RdError::Security(format!("写入加密 Tunnel Token 文件失败: {e}")))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&path, encrypted)
            .map_err(|e| RdError::Security(format!("保存 DPAPI 加密 Tunnel Token 失败: {e}")))?;
    }
    info!("saved DPAPI-protected Cloudflare Tunnel token");
    Ok(())
}

/// Loads and decrypts the stored Cloudflare Tunnel Token into `Zeroizing` memory.
pub fn load_cloudflare_tunnel_token(data_dir: &Path) -> Result<Option<Zeroizing<String>>> {
    let path = token_path(data_dir);
    if !path.exists() {
        return Ok(None);
    }
    let encrypted = std::fs::read(&path)
        .map_err(|e| RdError::Security(format!("读取加密 Tunnel Token 文件失败: {e}")))?;
    if encrypted.is_empty() {
        return Ok(None);
    }
    let plain = Zeroizing::new(dpapi::unprotect_bytes(&encrypted)?);
    let text = Zeroizing::new(
        String::from_utf8(plain.to_vec())
            .map_err(|_| RdError::Security("Tunnel Token 文件已损坏（非有效 UTF-8）".into()))?,
    );
    let validated = normalize_and_validate_cloudflare_tunnel_token(&text)?;
    Ok(Some(validated))
}

/// Returns true if a non-empty encrypted Cloudflare Tunnel Token file exists on disk.
pub fn has_cloudflare_tunnel_token(data_dir: &Path) -> bool {
    let path = token_path(data_dir);
    path.is_file() && std::fs::metadata(&path).map(|m| m.len() > 0).unwrap_or(false)
}

/// Permanently removes the stored Cloudflare Tunnel Token file.
pub fn clear_cloudflare_tunnel_token(data_dir: &Path) -> Result<()> {
    let path = token_path(data_dir);
    if path.exists() {
        std::fs::remove_file(&path)
            .map_err(|e| RdError::Security(format!("清除加密 Tunnel Token 文件失败: {e}")))?;
    }
    info!("cleared Cloudflare Tunnel token");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_token_validation_and_dpapi_roundtrip_work() {
        let raw_tok = "eyJhIjoiYWJjZGVmMDEyMzQ1Njc4OSIsInQiOiIxMjM0NTY3OC05MGFiLWNkZWYiLCJzIjoiU0VDUkVUX1RPS0VOXzEyMzQ1NiJ9";
        let normalized = normalize_and_validate_cloudflare_tunnel_token(raw_tok).unwrap();
        assert_eq!(normalized.as_str(), raw_tok);

        let pasted_cmd = format!("cloudflared.exe service install {raw_tok}");
        let extracted = normalize_and_validate_cloudflare_tunnel_token(&pasted_cmd).unwrap();
        assert_eq!(extracted.as_str(), raw_tok);

        let pasted_flag = format!("cloudflared tunnel run --token={raw_tok}");
        let extracted2 = normalize_and_validate_cloudflare_tunnel_token(&pasted_flag).unwrap();
        assert_eq!(extracted2.as_str(), raw_tok);

        assert!(normalize_and_validate_cloudflare_tunnel_token("").is_err());
        assert!(normalize_and_validate_cloudflare_tunnel_token("short").is_err());
        assert!(normalize_and_validate_cloudflare_tunnel_token("bad token with spaces only").is_err());
        assert!(normalize_and_validate_cloudflare_tunnel_token("eyJhIjoiMTIzNDU2Nzg5MDEyMzQ1Njt9;rm -rf /").is_err());

        let dir = std::env::temp_dir().join(format!(
            "rd_tunnel_token_test_{}_{}",
            std::process::id(),
            rd_core::unix_ms()
        ));
        assert!(!has_cloudflare_tunnel_token(&dir));
        save_cloudflare_tunnel_token(&dir, &pasted_cmd).unwrap();
        assert!(has_cloudflare_tunnel_token(&dir));

        let loaded = load_cloudflare_tunnel_token(&dir).unwrap().unwrap();
        assert_eq!(loaded.as_str(), raw_tok);

        clear_cloudflare_tunnel_token(&dir).unwrap();
        assert!(!has_cloudflare_tunnel_token(&dir));
        assert!(load_cloudflare_tunnel_token(&dir).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
