# Changelog

All notable changes to PortalLAN are documented in this file.

## [1.2.0] - 2027-01-01

### Added
- **P0 transfer throughput upgrades**: sliding sender chunk window honoring `ChunkAck.window_credit` (`1..=4`, out-of-order ack removal), batched `.part`/`.resume.idx` `sync_data()` (`8 MiB` / `64` records, strict data-sync-before-index invariant), sequential in-memory BLAKE3 fast path (bounded to prevent OOM), `256 KiB` `BufReader`/`BufWriter` with reusable ciphertext buffers, and `1 MiB` TCP socket buffers.
- **Dual-end live speed limiting & Auto congestion control**: `Unlimited`, `Auto` (tagged `Ping/Pong` RTT probes with 300s decaying baseline), `Balanced` (`40 MB/s`), `Gentle` (`15 MB/s`), and `Custom` (`1–1000 MB/s`), negotiated via `min(sender, receiver)` over `HelloMsg` + `SpeedLimitUpdate` (`0x08`, backward-compatible with `v1.1.x`).
- **Desktop & Android speed UI**: persisted 5-mode preset selectors, monospace effective-limit badges (`local`/`peer`/`both`/`auto`), and restrained peer-limit change notifications.

### Fixed
- Serialized peer session teardown/activation (`activated`/`terminated` gates) to eliminate rapid-reconnect `ActiveStemGuard` races while preventing deadlocks.
- Emitted `NodeEvent::PeerConnected` only after session activation succeeds.
- Handled partial `.resume.idx` write failures cleanly without duplicate index records.
- Automatically pruned stale cached `PortalLAN-*.apk` / `.part` files and included APK cache in Settings cleanup.

## [1.1.2] - 2026-12-31

### Fixed
- **GitHub API 403 rate-limit bypass**: APK fetcher now resolves the latest release via the rate-limit-free `github.com/.../releases/latest` HTTPS redirect + `SHA256SUMS.txt` strict verification first (falling back to REST API only when needed); updater falls back to the same redirect path on HTTP `403 / 429`.
- **Redirect tag validation**: rejected `..` and leading-dot segments in parsed release tags.

## [1.1.1] - 2026-12-31

### Fixed
- **Windows 11 taskbar icon**: regenerated full-bleed multi-DPI `icon.ico` (`16/20/24/32/36/40/48/64/128/256`), `32x32.png`, and `docs/assets/icon.png` with subtle matte rim and enlarged dual-portal mark to match neighboring taskbar icons.
- **Windows 11 rounded corners**: enabled native DWM `DWMWCP_ROUND` corners and theme-synced `1px` `DWMWA_BORDER_COLOR` on both main and toast windows, hiding the square CSS outer border when native rounding is active.

## [1.1.0] - 2026-12-31

### Added
- **Temporary LAN Android APK sharing**: fetch the latest official APK from GitHub Releases (HTTPS host allowlist, `PK\x03\x04` check, `SHA-256` verification against `asset.digest` / `SHA256SUMS.txt`) or pick a local `.apk`, served over a 256-bit random-token ephemeral URL with a 3-minute TTL and a smooth accordion install guide.
- **Auto-update & peer version check**: quiet startup check (`5s` delay, `24h` interval, `ETag` caching), manual check, 3-option prompt (*Update now* / *Remind later* / *Ignore version*), reset ignored version, and `HelloMsg.app_version` peer mismatch detection (plus protocol incompatibility warnings).
- **Custom portrait QR scanner (Android)**: single-format QR lock, centered ROI, continuous focus, torch toggle, direct `IP:Port` shortcut, and matching permission prompt.
- **Release checksums**: GitHub Actions release workflow now publishes `SHA256SUMS.txt` alongside Windows and Android artifacts.

### Changed
- **Centralized desktop i18n**: consolidated all frontend locale dictionaries into `apps/desktop/src/i18n/messages.ts` and native Rust desktop labels into `apps/desktop/src-tauri/src/i18n.rs`.
- **Smooth UI transitions**: added restrained hardware-friendly transitions across modals, drawers, accordions, dropdown menus, progress bars, Android screen switches, and bottom sheet entrances (honoring `prefers-reduced-motion`).
- **Android adaptive icon**: rescaled foreground mark inside the safe circle (`0.72` scale, `4.9` stroke) so rounded launcher masks frame it evenly.
- **Always-online reliability**: added TCP `SO_KEEPALIVE`, app-level `Ping`/`Pong` heartbeat, UDP + backoff auto-reconnect, and MCP auto-reconnect.

### Fixed
- Resolved all findings from adversarial audit across core storage, session, MCP security, FFI, bridge, desktop, and Android.
- Fixed Android SELinux `EACCES` on `hard_link` by using `renameat2(RENAME_NOREPLACE)` directly.
- Fixed duplicate send entries in desktop transfer history and added text preview card to Android share sheet.
- Bundled/guarded `WebView2Loader.dll` for local MinGW desktop builds.

## [0.1.0] - 2026-12-28

### Added
- **Unified Rust core (`crates/`)**:
  - `portallan-proto`: framed wire format (`1 MiB` chunk / `32 KiB` slice / `16` inflight streams), CBOR messages, session state machine, path sanitizer.
  - `portallan-crypto`: `Noise_XX` / `Noise_IK` with distinct prologues, unidirectional rekey, SAS derivation, 48-byte AEAD stealth UDP beacons, `BLAKE3` hashing, `Zeroize` key storage.
  - `portallan-core`: `PortalNode`, `ReceiveStorage` / `FileSink` abstraction, `VolumeSpaceLedger` safety watermarks & concurrent reservations, DPAPI vault, SQLite state, NIC filtering, QR & manual SAS pairing.
  - `portallan-mcp` & `portallan-mcp-bridge`: loopback `127.0.0.1:41920/mcp` Streamable HTTP server with Bearer token & Origin validation, hard blacklist, handle-locked TOCTOU guard, `agent-inbox/` isolation, `wait_ms` + SSE progress notifications, and fast-fail `stdio` bridge.
  - `portallan-ffi`: `UniFFI 0.28.3` Kotlin bindings for Android.
- **Windows desktop app (`apps/desktop`)**:
  - Tauri v2 + React 19 + Tailwind v4 frameless tray panel (`420×600`, `shadow: false`, zero-seam header).
  - Design System v2 (Warm Alabaster / Matte Obsidian) with interlocking dual-portal icon.
  - Drag-and-drop sending, native multi-file picker (`GetOpenFileNameW`), modern Explorer folder picker (`IFileOpenDialog` `FOS_PICKFOLDERS`), recursive folder expansion, and quick receive-directory browsing & opening in Settings.
  - Per-user Explorer right-click menu (`HKCU\Software\Classes\*\shell\PortalLAN` & `Directory\shell\PortalLAN`) with single-instance IPC batching and bottom-right device picker / live progress toast (`cancel`, speed, ETA, auto-hide).
  - Extensible i18n (`en`, `zh-CN`) synced live across `main` and `toast` windows.
- **Android native app (`apps/android`)**:
  - Pure Kotlin + Jetpack Compose with edge-to-edge system bars, Design System v2, adaptive monochrome icon, `MediaStore` `IS_PENDING` atomic publishing, and `content://` streaming (`detachFd` + `ByteStreamReader`).
  - System Share (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) and Open with (`ACTION_VIEW` for WeChat documents and file managers) half-screen device picker sheet with pinned `Agent Inbox` target.
  - Foreground service standby mode (`connectedDevice`), on-demand `WifiLock` / `WakeLock` / `MulticastLock`, optional local MCP server, and extensible in-app i18n (`system`, `en`, `zh-CN`).
- **Project infrastructure**:
  - MIT license, bilingual READMEs (`README.md`, `README.zh-CN.md`), protocol/security/i18n/build/MCP docs, and GitHub Actions CI & Release workflows.
