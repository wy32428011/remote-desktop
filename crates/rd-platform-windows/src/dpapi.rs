#[cfg(target_os = "windows")]
use rd_core::RdError;
use rd_core::Result;

/// Protects secret bytes with Windows DPAPI (`CryptProtectData`) bound to the current user.
pub fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        use std::ptr;
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Cryptography::{
            CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(plaintext.len())
                .map_err(|_| RdError::Security("DPAPI 明文过大".into()))?,
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        let descr: Vec<u16> = "RemoteDesktopSecret\0".encode_utf16().collect();
        unsafe {
            CryptProtectData(
                &in_blob,
                PCWSTR(descr.as_ptr()),
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        }
        .map_err(|e| RdError::Security(format!("DPAPI CryptProtectData 失败: {e}")))?;

        let result = unsafe {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData as _)));
        }
        let _ = ptr::NonNull::new(out_blob.pbData);
        Ok(result)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(plaintext.to_vec())
    }
}

/// Unprotects DPAPI ciphertext (`CryptUnprotectData`).
pub fn unprotect_bytes(ciphertext: &[u8]) -> Result<Vec<u8>> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Cryptography::{
            CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        let in_blob = CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(ciphertext.len())
                .map_err(|_| RdError::Security("DPAPI 密文过大".into()))?,
            pbData: ciphertext.as_ptr() as *mut u8,
        };
        let mut out_blob = CRYPT_INTEGER_BLOB::default();
        unsafe {
            CryptUnprotectData(
                &in_blob,
                None,
                None,
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        }
        .map_err(|e| RdError::Security(format!("DPAPI CryptUnprotectData 失败: {e}")))?;

        let result = unsafe {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };
        unsafe {
            let _ = LocalFree(Some(HLOCAL(out_blob.pbData as _)));
        }
        Ok(result)
    }

    #[cfg(not(target_os = "windows"))]
    {
        Ok(ciphertext.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpapi_roundtrip_protects_and_restores_secret() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let encrypted = protect_bytes(secret).unwrap();
        #[cfg(target_os = "windows")]
        assert_ne!(encrypted.as_slice(), secret);
        let restored = unprotect_bytes(&encrypted).unwrap();
        assert_eq!(restored.as_slice(), secret);
    }
}
