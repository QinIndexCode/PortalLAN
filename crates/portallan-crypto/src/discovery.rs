use chacha20poly1305::{
    aead::{Aead, KeyInit, Payload},
    ChaCha20Poly1305, Nonce,
};
use portallan_proto::{DISCOVERY_WINDOW_SECS, PROTO_VERSION};
use rand::RngCore;

/// Fixed 48-byte anonymous discovery beacon:
/// - `[0..16]`: random nonce (first 12 bytes = AEAD nonce, last 4 bytes bound in AAD)
/// - `[16..32]`: encrypted `[tcp_port: u16 BE][role_flags: u8][proto_ver: u8][random_pad: 12B]`
/// - `[32..48]`: Poly1305 authentication tag
pub const BEACON_LEN: usize = 48;

pub const ROLE_PROBE: u8 = 0x01;
pub const ROLE_REPLY: u8 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BeaconPayload {
    pub tcp_port: u16,
    pub role_flags: u8,
    pub proto_ver: u8,
}

fn beacon_aad(window: u64, nonce_tail: &[u8]) -> [u8; 22] {
    let mut aad = [0u8; 22];
    aad[..10].copy_from_slice(b"pl-disc-v1");
    aad[10..18].copy_from_slice(&window.to_le_bytes());
    aad[18..22].copy_from_slice(&nonce_tail[..4]);
    aad
}

/// Seals a 48-byte stealth discovery beacon bound to the current 5-minute window.
pub fn seal_beacon(
    discovery_key: &[u8; 32],
    now_unix: u64,
    tcp_port: u16,
    role_flags: u8,
) -> [u8; BEACON_LEN] {
    let window = now_unix / DISCOVERY_WINDOW_SECS;
    let mut nonce_full = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut nonce_full);

    let mut plaintext = [0u8; 16];
    plaintext[0..2].copy_from_slice(&tcp_port.to_be_bytes());
    plaintext[2] = role_flags;
    plaintext[3] = PROTO_VERSION;
    rand::thread_rng().fill_bytes(&mut plaintext[4..16]);

    let aad = beacon_aad(window, &nonce_full[12..16]);
    let cipher = ChaCha20Poly1305::new(discovery_key.into());
    let nonce = Nonce::from_slice(&nonce_full[..12]);
    let sealed = cipher
        .encrypt(
            nonce,
            Payload {
                msg: &plaintext,
                aad: &aad,
            },
        )
        .expect("ChaCha20-Poly1305 encryption with fixed buffer cannot fail");
    debug_assert_eq!(sealed.len(), 32);

    let mut packet = [0u8; BEACON_LEN];
    packet[..16].copy_from_slice(&nonce_full);
    packet[16..48].copy_from_slice(&sealed);
    packet
}

/// Attempts to open a 48-byte beacon accepting `{cur - 1, cur, cur + 1}` 5-minute windows.
pub fn open_beacon(
    discovery_key: &[u8; 32],
    now_unix: u64,
    packet: &[u8],
) -> Option<BeaconPayload> {
    if packet.len() != BEACON_LEN {
        return None;
    }
    let cur_window = now_unix / DISCOVERY_WINDOW_SECS;
    let nonce_full = &packet[..16];
    let sealed = &packet[16..48];
    let cipher = ChaCha20Poly1305::new(discovery_key.into());
    let nonce = Nonce::from_slice(&nonce_full[..12]);

    for delta in [0i64, -1, 1] {
        let candidate = if delta < 0 {
            let Some(prev) = cur_window.checked_sub(1) else {
                continue;
            };
            prev
        } else {
            cur_window.saturating_add(delta as u64)
        };
        let aad = beacon_aad(candidate, &nonce_full[12..16]);
        if let Ok(plain) = cipher.decrypt(
            nonce,
            Payload {
                msg: sealed,
                aad: &aad,
            },
        ) {
            if plain.len() == 16 && plain[3] == PROTO_VERSION {
                let tcp_port = u16::from_be_bytes([plain[0], plain[1]]);
                if tcp_port == 0 {
                    return None;
                }
                return Some(BeaconPayload {
                    tcp_port,
                    role_flags: plain[2],
                    proto_ver: plain[3],
                });
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn beacon_roundtrip_and_window_skew() {
        let key = [0xABu8; 32];
        let wrong_key = [0xCDu8; 32];
        let t = 1_800_000_000u64;
        let pkt = seal_beacon(&key, t, 41_900, ROLE_PROBE);
        assert_eq!(pkt.len(), BEACON_LEN);

        // Same window ok.
        let p = open_beacon(&key, t, &pkt).unwrap();
        assert_eq!(p.tcp_port, 41_900);
        assert_eq!(p.role_flags, ROLE_PROBE);

        // +1 and -1 window skew ok (5 min tolerance).
        assert!(open_beacon(&key, t + 300, &pkt).is_some());
        assert!(open_beacon(&key, t - 300, &pkt).is_some());

        // +2 windows rejected.
        assert!(open_beacon(&key, t + 650, &pkt).is_none());

        // Wrong key rejected.
        assert!(open_beacon(&wrong_key, t, &pkt).is_none());

        // Tampered byte rejected.
        let mut tampered = pkt;
        tampered[20] ^= 0x01;
        assert!(open_beacon(&key, t, &tampered).is_none());
    }
}
