pub mod frame;
pub mod message;
pub mod sanitize;
pub mod state;

/// Wire protocol version.
pub const PROTO_VERSION: u8 = 0x01;

/// Logical resume chunk size: 1 MiB.
pub const CHUNK_SIZE: usize = 1_048_576;

/// Wire data slice size: 32 KiB (exact 32 slices per 1 MiB logical chunk).
pub const SLICE_SIZE: usize = 32_768;

/// Exact number of slices in a full 1 MiB chunk.
pub const SLICES_PER_CHUNK: usize = CHUNK_SIZE / SLICE_SIZE;

/// Maximum concurrent active file streams per session.
pub const MAX_INFLIGHT_STREAMS: usize = 16;

/// Maximum logical chunk window the receiver accepts ahead of `committed_frontier` (4 MiB).
pub const MAX_INFLIGHT_CHUNK_WINDOW: u64 = 4 * CHUNK_SIZE as u64;

/// Noise AEAD authentication tag size (Poly1305).
pub const NOISE_TAG_LEN: usize = 16;

/// Maximum Noise transport record length (u16 max per Noise spec).
pub const MAX_NOISE_RECORD_LEN: usize = 65_535;

/// Maximum inner plaintext frame size inside one Noise record.
pub const MAX_FRAME_LEN: usize = MAX_NOISE_RECORD_LEN - NOISE_TAG_LEN;

/// Inner frame header length in bytes.
pub const FRAME_HEADER_LEN: usize = 8;

/// Maximum inner payload length excluding frame header.
pub const MAX_FRAME_PAYLOAD_LEN: usize = MAX_FRAME_LEN - FRAME_HEADER_LEN;

/// Maximum inline text message size (1 MiB, reserved for future multi-frame splitting).
/// Note: single-frame `TextMsg` transport enforces `MAX_SINGLE_FRAME_TEXT_BYTES` / `MAX_FRAME_PAYLOAD_LEN`.
pub const MAX_TEXT_MSG_BYTES: usize = 1_048_576;

/// Maximum UTF-8 byte length guaranteed to fit inside a single encrypted `TextMsg` frame
/// (leaves headroom below `MAX_FRAME_PAYLOAD_LEN` for CBOR encoding and metadata).
pub const MAX_SINGLE_FRAME_TEXT_BYTES: usize = 64_000;

/// Upper bound on declared file size accepted in `FileOpen` (1 PiB) to prevent overflow/DoS.
pub const MAX_SAFE_FILE_SIZE_BYTES: u64 = 1_u64 << 50;

/// Default ports.
pub const DEFAULT_TCP_PORT: u16 = 41_900;
pub const TCP_PORT_FALLBACK_RANGE: std::ops::RangeInclusive<u16> = 41_900..=41_910;
pub const DEFAULT_UDP_PORT: u16 = 41_901;
pub const MULTICAST_ADDR_V4: &str = "239.255.77.88";

/// Stealth discovery time window (5 minutes).
pub const DISCOVERY_WINDOW_SECS: u64 = 300;

/// Pairing window duration (60 seconds).
pub const PAIR_WINDOW_SECS: u64 = 60;

/// Rekey threshold in bytes per direction (64 GiB).
pub const REKEY_BYTES_THRESHOLD: u64 = 64 * 1024 * 1024 * 1024;

/// Rekey threshold in seconds per session (24 hours).
pub const REKEY_TIME_THRESHOLD_SECS: u64 = 86_400;

/// Offline pending queue default TTL (24 hours).
pub const OFFLINE_QUEUE_TTL_SECS: u64 = 86_400;

/// Orphan `.part` file cleanup age (7 days).
pub const ORPHAN_PART_TTL_SECS: u64 = 7 * 86_400;

/// Unknown-size stream minimum upfront free space (64 MiB).
pub const UNKNOWN_SIZE_MIN_FREE_BYTES: u64 = 64 * 1024 * 1024;

/// Unknown-size stream periodic disk space check interval (16 MiB).
pub const UNKNOWN_SIZE_RECHECK_INTERVAL_BYTES: u64 = 16 * 1024 * 1024;

/// Filesystem allocation cluster alignment for space preflight (4 KiB).
pub const CLUSTER_ALIGN_BYTES: u64 = 4_096;

/// TCP first-byte handshake mode selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HandshakeMode {
    /// Noise_XX_25519_ChaChaPoly_BLAKE2s (first-time pairing).
    NoiseXX = 0x01,
    /// Noise_IK_25519_ChaChaPoly_BLAKE2s (paired reconnect).
    NoiseIK = 0x02,
}

impl HandshakeMode {
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0x01 => Some(Self::NoiseXX),
            0x02 => Some(Self::NoiseIK),
            _ => None,
        }
    }

    pub fn prologue(self) -> &'static [u8] {
        match self {
            Self::NoiseXX => b"PortalLAN/1.0/XX",
            Self::NoiseIK => b"PortalLAN/1.0/IK",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slice_math_is_exact() {
        assert_eq!(SLICE_SIZE, 32_768);
        assert_eq!(SLICES_PER_CHUNK, 32);
        assert_eq!(SLICES_PER_CHUNK * SLICE_SIZE, CHUNK_SIZE);
        // DATA_SLICE header is 8B (chunk_idx u32 + slice_offset u32)
        assert!(FRAME_HEADER_LEN + 8 + SLICE_SIZE <= MAX_FRAME_LEN);
    }

    #[test]
    fn handshake_mode_prologues_distinct() {
        assert_ne!(
            HandshakeMode::NoiseXX.prologue(),
            HandshakeMode::NoiseIK.prologue()
        );
        assert_eq!(HandshakeMode::from_byte(0x01), Some(HandshakeMode::NoiseXX));
        assert_eq!(HandshakeMode::from_byte(0x02), Some(HandshakeMode::NoiseIK));
        assert_eq!(HandshakeMode::from_byte(0x00), None);
    }
}
