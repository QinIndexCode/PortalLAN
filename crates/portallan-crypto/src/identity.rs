use crate::noise::NOISE_XX_PARAMS;
use crate::CryptoError;
use serde::{Deserialize, Serialize};
use snow::Builder;
use zeroize::{Zeroize, ZeroizeOnDrop};

/// Long-term X25519 device identity used for Noise_XX and Noise_IK handshakes.
#[derive(Clone, Zeroize, ZeroizeOnDrop)]
pub struct DeviceIdentity {
    static_sk: [u8; 32],
    #[zeroize(skip)]
    static_pk: [u8; 32],
    #[zeroize(skip)]
    device_id: [u8; 16],
}

impl DeviceIdentity {
    pub fn generate() -> Result<Self, CryptoError> {
        let kp = Builder::new(NOISE_XX_PARAMS.parse()?).generate_keypair()?;
        Self::from_keypair_bytes(&kp.private, &kp.public)
    }

    pub fn from_keypair_bytes(sk: &[u8], pk: &[u8]) -> Result<Self, CryptoError> {
        let static_sk: [u8; 32] = sk.try_into().map_err(|_| CryptoError::InvalidKeyLength {
            expected: 32,
            actual: sk.len(),
        })?;
        let static_pk: [u8; 32] = pk.try_into().map_err(|_| CryptoError::InvalidKeyLength {
            expected: 32,
            actual: pk.len(),
        })?;
        let device_id = derive_device_id(&static_pk);
        Ok(Self {
            static_sk,
            static_pk,
            device_id,
        })
    }

    pub fn static_sk(&self) -> &[u8; 32] {
        &self.static_sk
    }

    pub fn static_pk(&self) -> &[u8; 32] {
        &self.static_pk
    }

    pub fn device_id(&self) -> &[u8; 16] {
        &self.device_id
    }

    pub fn device_id_hex(&self) -> String {
        to_hex(&self.device_id)
    }

    pub fn short_fingerprint(&self) -> String {
        let hex = to_hex(&self.device_id[..4]).to_ascii_uppercase();
        format!("{}-{}", &hex[0..4], &hex[4..8])
    }

    pub fn to_serializable(&self) -> SerializedIdentity {
        SerializedIdentity {
            static_sk: self.static_sk,
            static_pk: self.static_pk,
        }
    }
}

impl std::fmt::Debug for DeviceIdentity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceIdentity")
            .field("device_id", &self.device_id_hex())
            .field("short_fingerprint", &self.short_fingerprint())
            .finish()
    }
}

#[derive(Clone, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct SerializedIdentity {
    pub static_sk: [u8; 32],
    pub static_pk: [u8; 32],
}

pub fn derive_device_id(static_pk: &[u8; 32]) -> [u8; 16] {
    let derived = blake3::derive_key("portallan-device-id-v1", static_pk);
    let mut id = [0u8; 16];
    id.copy_from_slice(&derived[..16]);
    id
}

pub fn short_fingerprint_for_id(id: &[u8; 16]) -> String {
    let hex = to_hex(&id[..4]).to_ascii_uppercase();
    format!("{}-{}", &hex[0..4], &hex[4..8])
}

pub fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push(((hi << 4) | lo) as u8);
    }
    Some(out)
}
