# PortalLAN Protocol v1 (Frozen Specification)

- **Transport**: TCP with first-byte handshake mode prefix:
  - `0x01`: `Noise_XX_25519_ChaChaPoly_BLAKE2s`, prologue `b"PortalLAN/1.0/XX"`
  - `0x02`: `Noise_IK_25519_ChaChaPoly_BLAKE2s`, prologue `b"PortalLAN/1.0/IK"`
- **Record framing**: `[record_len: u16 BE][Noise ciphertext (16..=65535 bytes)]`
- **Inner frame header (8 bytes)**: `[ver: u8 (0x01)][type: u8][flags: u8][rsv: u8][stream_id: u32 BE]`
- **Constants**:
  - `CHUNK_SIZE = 1_048_576` (1 MiB)
  - `SLICE_SIZE = 32_768` (32 KiB; exact `32 * 32_768 = 1_048_576`)
  - `MAX_INFLIGHT_STREAMS = 16`
  - `DEFAULT_TCP_PORT = 41900` (fallback `41900..=41910`, then ephemeral `0`)
  - `DEFAULT_UDP_PORT = 41901` (`239.255.77.88:41901`)
  - `DISCOVERY_WINDOW_SECS = 300` (accept `{cur-1, cur, cur+1}`)
  - `PAIR_WINDOW_SECS = 60`
  - `UNKNOWN_SIZE_MIN_FREE = 64 MiB`, `UNKNOWN_SIZE_RECHECK_INTERVAL = 16 MiB`
  - `OFFLINE_QUEUE_TTL_SECS = 86_400` (24h)
  - `ORPHAN_PART_TTL_SECS = 604_800` (7d)
- **Rekey**: Unidirectional. Sender emits `REKEY` (`0x06`) and calls `rekey_outgoing()`. Receiver calls `rekey_incoming()` upon receiving `REKEY`.
- **QR Pairing order**: Dial candidates with `0x01` -> complete `Noise_XX` -> verify `remote_static_pk == qr.pk` -> send `PAIR_SUBMIT(pair_token)` inside encrypted channel.
