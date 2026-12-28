# PortalLAN v1 Threat Model

## Protected Assets
- Device X25519 static identity keys (`static_sk`) and per-pair `discovery_key`s.
- Transferred file contents, directory structure, filenames, MIME types, clipboard text, and device nicknames.
- Local private filesystem outside user-approved MCP whitelist and isolated `agent-inbox/`.
- Desktop MCP Bearer token and `%LOCALAPPDATA%\PortalLAN` state directory.

## Key Mitigations
| Threat | Mitigation |
| :--- | :--- |
| Passive Wi-Fi sniffing | All metadata and payloads encrypted inside `Noise_XX` / `Noise_IK` (`ChaCha20-Poly1305`) records; UDP probes are fixed 48-byte AEAD beacons containing no plaintext device name or port. |
| Active MITM during pairing | QR pairing pins `remote_static_pk == qr.pk` **before** submitting `pair_token`; manual/discovery pairing requires matching 6-digit `SAS` derived from Noise handshake hash. |
| Unauthorized `Noise_XX` probing | TCP mode byte `0x01` is dropped immediately unless a 60s pairing window or active QR token is open. |
| Cross-mode handshake confusion | Distinct prologues `b"PortalLAN/1.0/XX"` and `b"PortalLAN/1.0/IK"`. |
| Revoked peer reconnection | `Noise_IK` responder checks trust table + `!revoked` before emitting message 2 and deletes `discovery_key`. |
| Full-duplex rekey race | Unidirectional rekey: sender emits `REKEY` and calls `rekey_outgoing()`; receiver calls `rekey_incoming()` on receipt. |
| Malicious peer path traversal | `sanitize_relative_path` rejects `..`, absolute/UNC/drive paths, null bytes, symlinks, Windows reserved device names, and enforces component-level containment inside `receive_root` / `agent-inbox/`. |
| Fake-IP / TUN proxy blackhole | `pair_via_qr` races full `0x01` + `Noise_XX` handshake with 4s timeout instead of trusting TCP `SYN-ACK`. |
| Prompt-injected AI Agent exfiltration | Immutable hard blacklist (checked before whitelist), `canonicalize` + `GetFinalPathNameByHandleW` handle-locked TOCTOU defense, component-level whitelist, 30s default-deny popup, isolated `agent-inbox/` read sandbox, and SQLite audit log. |
| Local browser CSRF / DNS rebinding | MCP server binds strictly to `127.0.0.1`, checks `Origin`, and enforces constant-time `Bearer` token validation. |
| Disk exhaustion DoS | Per-volume `VolumeSpaceLedger` reserves cluster-aligned deltas above mandatory safety watermark; `UNKNOWN_SIZE` streams enforce `64 MiB` upfront + `16 MiB` mid-stream checks. |

## Explicit Non-Goals (v1)
- Protection against a fully compromised host OS / root attacker reading unlocked runtime memory.
- Traffic-analysis resistance against global observers measuring exact transfer timing or large-file total volume (optional padding reduces small-file size leakage).
- Guest unauthenticated LAN web portal (disabled by design in v1).
