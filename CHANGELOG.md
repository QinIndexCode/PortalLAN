# Changelog

All notable changes to PortalLAN are documented in this file.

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
