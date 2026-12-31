use portallan_crypto::{
    keystore::{KeystoreVault, SecretVaultData},
    CryptoError,
};
use std::path::{Path, PathBuf};

/// Windows DPAPI-protected vault storing identity static key and per-pair discovery keys.
/// Persists to `%LOCALAPPDATA%\PortalLAN\vault.bin` encrypted under the current Windows user context.
pub struct DpapiVault {
    path: PathBuf,
}

impl DpapiVault {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(windows)]
impl DpapiVault {
    fn protect(plain: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{
            CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        let input = CRYPT_INTEGER_BLOB {
            cbData: plain.len() as u32,
            pbData: plain.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(CryptoError::Vault(format!(
                "CryptProtectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let bytes = if output.pbData.is_null() || output.cbData == 0 {
            if !output.pbData.is_null() {
                unsafe { LocalFree(output.pbData as *mut _) };
            }
            Vec::new()
        } else {
            unsafe {
                let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
                let vec = slice.to_vec();
                zeroize::Zeroize::zeroize(slice);
                LocalFree(output.pbData as *mut _);
                vec
            }
        };
        Ok(bytes)
    }

    fn unprotect(cipher: &[u8]) -> Result<Vec<u8>, CryptoError> {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Cryptography::{
            CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
        };

        let input = CRYPT_INTEGER_BLOB {
            cbData: cipher.len() as u32,
            pbData: cipher.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(CryptoError::Vault(format!(
                "CryptUnprotectData failed: {}",
                std::io::Error::last_os_error()
            )));
        }
        let bytes = if output.pbData.is_null() || output.cbData == 0 {
            if !output.pbData.is_null() {
                unsafe { LocalFree(output.pbData as *mut _) };
            }
            Vec::new()
        } else {
            unsafe {
                let slice = std::slice::from_raw_parts_mut(output.pbData, output.cbData as usize);
                let vec = slice.to_vec();
                zeroize::Zeroize::zeroize(slice);
                LocalFree(output.pbData as *mut _);
                vec
            }
        };
        Ok(bytes)
    }
}

#[cfg(windows)]
impl KeystoreVault for DpapiVault {
    fn load(&self) -> Result<Option<SecretVaultData>, CryptoError> {
        if !self.path.exists() {
            return Ok(None);
        }
        let cipher = std::fs::read(&self.path).map_err(|e| {
            CryptoError::Vault(format!("failed reading vault ({}): {e}", self.path.display()))
        })?;
        let plain = zeroize::Zeroizing::new(Self::unprotect(&cipher).map_err(|e| {
            CryptoError::Vault(format!(
                "failed decrypting vault ({}) — ensure the same Windows user profile is active or reset vault: {e}",
                self.path.display()
            ))
        })?);
        let data: SecretVaultData = serde_json::from_slice(&plain).map_err(|e| {
            CryptoError::Vault(format!("failed parsing vault ({}): {e}", self.path.display()))
        })?;
        Ok(Some(data))
    }

    fn save(&self, data: &SecretVaultData) -> Result<(), CryptoError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| CryptoError::Vault(format!("failed creating vault dir: {e}")))?;
        }
        let plain = zeroize::Zeroizing::new(
            serde_json::to_vec(data)
                .map_err(|e| CryptoError::Vault(format!("failed serializing vault: {e}")))?,
        );
        let cipher = Self::protect(&plain)?;
        let fname = self
            .path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "vault.bin".to_string());
        let tmp = self.path.with_file_name(format!(
            "{fname}.tmp.{}.{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        if let Err(e) = std::fs::write(&tmp, &cipher) {
            let _ = std::fs::remove_file(&tmp);
            return Err(CryptoError::Vault(format!("failed writing vault temp: {e}")));
        }
        if let Err(e) = std::fs::rename(&tmp, &self.path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(CryptoError::Vault(format!("failed committing vault: {e}")));
        }
        Ok(())
    }
}

#[cfg(not(windows))]
impl KeystoreVault for DpapiVault {
    fn load(&self) -> Result<Option<SecretVaultData>, CryptoError> {
        Err(CryptoError::Vault(
            "DPAPI vault is Windows-only; inject platform keystore".to_string(),
        ))
    }

    fn save(&self, _data: &SecretVaultData) -> Result<(), CryptoError> {
        Err(CryptoError::Vault(
            "DPAPI vault is Windows-only; inject platform keystore".to_string(),
        ))
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use portallan_crypto::DeviceIdentity;

    #[test]
    fn dpapi_vault_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let vault = DpapiVault::new(dir.path().join("vault.bin"));
        assert!(vault.load().unwrap().is_none());

        let id = DeviceIdentity::generate().unwrap();
        let mut data = SecretVaultData::default();
        data.identity = Some(id.to_serializable());
        data.discovery_keys.insert("abc".to_string(), [7u8; 32]);
        vault.save(&data).unwrap();

        let raw_disk = std::fs::read(vault.path()).unwrap();
        assert!(!raw_disk.windows(4).any(|w| w == b"\"abc")); // ciphertext, not plaintext

        let loaded = vault.load().unwrap().unwrap();
        assert_eq!(
            loaded.identity.as_ref().unwrap().static_pk,
            *id.static_pk()
        );
        assert_eq!(loaded.discovery_keys.get("abc"), Some(&[7u8; 32]));
    }
}
