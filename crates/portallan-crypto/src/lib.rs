pub mod discovery;
pub mod hash;
pub mod identity;
pub mod keystore;
pub mod noise;
pub mod sas;

pub use identity::DeviceIdentity;
pub use keystore::{KeystoreVault, MemoryVault, SecretVaultData};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum CryptoError {
    #[error("noise protocol error: {0}")]
    Noise(#[from] snow::Error),
    #[error("invalid key length: expected {expected}, got {actual}")]
    InvalidKeyLength { expected: usize, actual: usize },
    #[error("plaintext exceeds Noise frame limit: {0}")]
    PlaintextTooLarge(usize),
    #[error("ciphertext invalid length: {0}")]
    CiphertextInvalidLength(usize),
    #[error("missing remote static key after handshake")]
    MissingRemoteStatic,
    #[error("handshake not finished yet")]
    HandshakeIncomplete,
    #[error("aead error")]
    Aead,
    #[error("vault error: {0}")]
    Vault(String),
}
