use zeroize::Zeroizing;

/// Derives the 6-digit human verification SAS code (`DDD-DDD`) from a Noise handshake hash.
pub fn derive_sas(handshake_hash: &[u8; 32]) -> String {
    let key = blake3::derive_key("portallan-sas-v1", handshake_hash);
    let n = u32::from_be_bytes([key[0], key[1], key[2], key[3]]) % 1_000_000;
    format!("{:03}-{:03}", n / 1000, n % 1000)
}

/// Derives a dedicated 32-byte per-pair discovery key from a Noise handshake hash.
/// Never reuses the device's static identity key.
pub fn derive_discovery_key(handshake_hash: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    Zeroizing::new(blake3::derive_key("portallan-disc-key-v1", handshake_hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sas_and_discovery_key_are_deterministic() {
        let h = [42u8; 32];
        let s1 = derive_sas(&h);
        let s2 = derive_sas(&h);
        assert_eq!(s1, s2);
        assert_eq!(s1.len(), 7);
        assert_eq!(&s1[3..4], "-");
        assert_eq!(derive_discovery_key(&h).as_slice(), derive_discovery_key(&h).as_slice());
        assert_ne!(derive_sas(&h), derive_sas(&[43u8; 32]));
    }
}
