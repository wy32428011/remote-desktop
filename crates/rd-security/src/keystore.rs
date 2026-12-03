use iroh::SecretKey;
use rd_core::{RdError, Result};
use rd_platform_windows::dpapi;
use rd_platform_windows::sysinfo;
use std::path::{Path, PathBuf};
use tracing::{info, warn};
use zeroize::Zeroizing;

const KEY_FILE_NAME: &str = "device_identity.dpapi";

pub struct SecretKeyStore {
    key_path: PathBuf,
}

impl std::fmt::Debug for SecretKeyStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretKeyStore")
            .field("key_path", &self.key_path)
            .finish()
    }
}

impl SecretKeyStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            key_path: data_dir.join(KEY_FILE_NAME),
        }
    }

    pub fn load_or_create(&self) -> Result<SecretKey> {
        load_or_create_secret_key_at(&self.key_path)
    }

    pub fn reset(&self) -> Result<SecretKey> {
        reset_identity_secret_key_at(&self.key_path)
    }
}

pub fn load_or_create_secret_key(data_dir: &Path) -> Result<SecretKey> {
    load_or_create_secret_key_at(&data_dir.join(KEY_FILE_NAME))
}

pub fn reset_identity_secret_key(data_dir: &Path) -> Result<SecretKey> {
    reset_identity_secret_key_at(&data_dir.join(KEY_FILE_NAME))
}

fn load_or_create_secret_key_at(path: &Path) -> Result<SecretKey> {
    if path.exists() {
        let encrypted = std::fs::read(path)
            .map_err(|e| RdError::Security(format!("读取本机身份密钥文件失败: {e}")))?;
        let plain = Zeroizing::new(dpapi::unprotect_bytes(&encrypted)?);
        if plain.len() != 32 {
            return Err(RdError::Security(format!(
                "身份密钥长度损坏 ({} bytes)",
                plain.len()
            )));
        }
        let mut arr = Zeroizing::new([0u8; 32]);
        arr.copy_from_slice(&plain);
        return Ok(SecretKey::from_bytes(&arr));
    }

    generate_and_persist(path)
}

fn reset_identity_secret_key_at(path: &Path) -> Result<SecretKey> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let key = generate_and_persist(path)?;
    warn!(endpoint_id = %key.public(), "device identity secret key was reset; old trust links must be re-established");
    Ok(key)
}

fn generate_and_persist(path: &Path) -> Result<SecretKey> {
    if let Some(parent) = path.parent() {
        sysinfo::ensure_private_dir(parent)?;
    }
    let key = SecretKey::generate();
    let raw = Zeroizing::new(key.to_bytes());
    let encrypted = dpapi::protect_bytes(&*raw)?;
    std::fs::write(path, encrypted)
        .map_err(|e| RdError::Security(format!("持久化 DPAPI 身份密钥失败: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    info!(endpoint_id = %key.public(), "created DPAPI-protected persistent iroh device identity");
    Ok(key)
}
