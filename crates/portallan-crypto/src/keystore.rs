use crate::identity::SerializedIdentity;
use crate::CryptoError;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Mutex;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Encrypted secret bundle persisted via platform keystore (DPAPI / Android Keystore envelope).
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct SecretVaultData {
    pub identity: Option<SerializedIdentity>,
    /// Map of `device_id_hex` -> per-pair 32-byte discovery key.
    pub discovery_keys: BTreeMap<String, [u8; 32]>,
}

impl Zeroize for SecretVaultData {
    fn zeroize(&mut self) {
        self.identity.zeroize();
        for key in self.discovery_keys.values_mut() {
            key.zeroize();
        }
        self.discovery_keys.clear();
    }
}

impl Drop for SecretVaultData {
    fn drop(&mut self) {
        self.zeroize();
    }
}

impl ZeroizeOnDrop for SecretVaultData {}

/// Platform-agnostic vault trait; production implementations MUST encrypt at rest.
pub trait KeystoreVault: Send + Sync {
    fn load(&self) -> Result<Option<SecretVaultData>, CryptoError>;
    fn save(&self, data: &SecretVaultData) -> Result<(), CryptoError>;
}

/// Ephemeral in-memory vault for unit/integration tests.
#[derive(Default)]
pub struct MemoryVault {
    inner: Mutex<Option<SecretVaultData>>,
}

impl KeystoreVault for MemoryVault {
    fn load(&self) -> Result<Option<SecretVaultData>, CryptoError> {
        Ok(self.inner.lock().unwrap().clone())
    }

    fn save(&self, data: &SecretVaultData) -> Result<(), CryptoError> {
        *self.inner.lock().unwrap() = Some(data.clone());
        Ok(())
    }
}
