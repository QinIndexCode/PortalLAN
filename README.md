<div align="center">
  <img src="docs/assets/icon.png" width="96" height="96" alt="PortalLAN" />

  <h1>PortalLAN</h1>

  <p>
    <strong>English</strong> · <a href="README.zh-CN.md">简体中文</a>
  </p>

  <p>
    Fast, private, zero-cloud LAN file &amp; text transfer between <strong>Windows</strong> and <strong>Android</strong> (plus multi-Windows peer transfer), with built-in <strong>MCP</strong> support for AI Agents.
  </p>

  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-1A1A1D.svg?style=flat-square" alt="MIT License" /></a>
    <a href="https://github.com/QinIndexCode/PortalLAN/actions/workflows/ci.yml"><img src="https://github.com/QinIndexCode/PortalLAN/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Android-2E855A.svg?style=flat-square" alt="Platform" />
    <img src="https://img.shields.io/badge/protocol-Noise__XX%20%2F%20Noise__IK-B8741E.svg?style=flat-square" alt="Protocol" />
  </p>
</div>

---

## Highlights

- **Pair once, send directly**: Scan a 60-second QR code (carrying prioritized candidate LAN IPs, static public key fingerprint, and a one-time token) or connect manually via `IP:Port` with a 6-digit SAS verification code. Subsequent connections reconnect directly to the last known address and fall back to stealth UDP beacons.
- **Custom encrypted transport (`PortalLAN Protocol v1`)**:
  - TCP mode prefix byte (`0x01 = Noise_XX`, `0x02 = Noise_IK`) with distinct prologues (`PortalLAN/1.0/XX`, `PortalLAN/1.0/IK`).
  - Rejects `0x01` immediately when no pairing window or valid QR token is active; verifies `remote_static_pk == qr.pk` before sending `pair_token`.
  - Unidirectional rekey (`rekey_outgoing()` / `rekey_incoming()`) to avoid full-duplex races.
  - `1 MiB` logical chunks, `32 KiB` wire slices (`32 × 32768 = 1 MiB`), up to `16` concurrent streams, `.part` + `.resume` atomic commits with `BLAKE3` verification.
  - 48-byte fixed-size AEAD stealth UDP discovery beacon (`5 min` window, `±1` skew — no plaintext device names or ports).
  - Native unknown-length streaming (`content://` via `detachFd` zero-copy or `ByteStreamReader` fallback on Android).
- **Windows desktop workflow**:
  - Compact frameless tray panel (`420×600`), unified Warm Alabaster / Matte Obsidian palette with `1px` borders.
  - Drag-and-drop files straight onto device cards, native multi-file & modern Explorer folder pickers (`IFileOpenDialog` / `GetOpenFileNameW`), and recursive directory sending.
  - Per-user **Windows Explorer right-click menu** (no admin required) backed by single-instance IPC batching multi-selected files into a **bottom-right device picker & live progress toast** (speed, ETA, cancel, auto-hide).
  - Modern storage folder picker right inside Settings, with safety watermarks (`VolumeSpaceLedger`) and orphan cleanup.
- **Android native workflow**:
  - Pure Kotlin + Jetpack Compose backed by the shared Rust core via `UniFFI`.
  - Appears in **both Share (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) and Open with (`ACTION_VIEW`, e.g., WeChat documents)**, popping up an edge-to-edge half-screen device picker sheet (including a pinned `Agent Inbox` target).
  - Foreground service standby mode (`connectedDevice`) and on-demand `WifiLock` / `WakeLock` / `MulticastLock`.
- **Controlled MCP integration for AI Agents**:
  - Single-engine desktop host exposes `127.0.0.1:41920/mcp` (Streamable HTTP + Bearer token + Origin validation); `portallan-mcp-bridge` forwards `stdio` without spawning a second engine.
  - Immutable sensitive-path hard blacklist (`.ssh`, `.gnupg`, `.aws`, `.env*`, `*.pem`, `*.key`, browser credentials, etc.), handle-locked TOCTOU verification (`GetFinalPathNameByHandleW`), component-level whitelist, popup confirmation for paths outside whitelist, and an isolated read-only `<receive_root>/agent-inbox/`.
- **Extensible i18n**: Ships with `English` and `简体中文` on both desktop and Android, designed for one-file language additions.

## Screenshots

| Desktop (Light) | Desktop (Dark) | Settings (Folder Picker & Context Menu) | Explorer Quick-Send Popup |
| :---: | :---: | :---: | :---: |
| <img src="docs/preview/en/desktop_light.png" width="220" alt="Desktop Light" /> | <img src="docs/preview/en/desktop_dark.png" width="220" alt="Desktop Dark" /> | <img src="docs/preview/en/desktop_settings.png" width="220" alt="Desktop Settings" /> | <img src="docs/preview/en/desktop_toast_pick.png" width="220" alt="Quick Send Toast" /> |

| Android (Light) | Android (Dark) | Android (QR Pairing) | Android (`ACTION_VIEW` Sheet) |
| :---: | :---: | :---: | :---: |
| <img src="docs/preview/en/android_light.png" width="190" alt="Android Light" /> | <img src="docs/preview/en/android_dark.png" width="190" alt="Android Dark" /> | <img src="docs/preview/en/android_qr.png" width="190" alt="Android QR" /> | <img src="docs/preview/en/android_view_sheet.png" width="190" alt="Android Open-with Sheet" /> |

## Architecture

```mermaid
flowchart LR
  subgraph Core["Shared Rust Core (crates/)"]
    Proto["portallan-proto\nFrames · CBOR · Sanitize"]
    Crypto["portallan-crypto\nNoise_XX/IK · AEAD · BLAKE3"]
    Engine["portallan-core\nEngine · Storage · Ledger · DB"]
    Mcp["portallan-mcp\n127.0.0.1 Streamable HTTP"]
    Bridge["portallan-mcp-bridge\nstdio ↔ HTTP"]
    Ffi["portallan-ffi\nUniFFI Kotlin bindings"]
  end

  Win["apps/desktop\nTauri v2 · React 19 · TS"]
  And["apps/android\nKotlin · Jetpack Compose"]
  Agent["AI Agent\n(Claude / Cursor / etc.)"]

  Win --> Engine
  Win --> Mcp
  Agent --> Bridge --> Mcp
  And --> Ffi --> Engine
  Engine --> Crypto --> Proto
```

## Quick Build

See [docs/building.md](docs/building.md) for full platform setup details.

```bash
# 1. Run Rust workspace unit & integration tests
cargo test --workspace

# 2. Build Windows desktop app + MCP bridge
pnpm install
pnpm build:desktop
cargo build --release -p portallan-mcp-bridge
cargo build --release --manifest-path apps/desktop/src-tauri/Cargo.toml

# 3. Build Android APK (after cross-compiling libportallan_ffi.so via cargo-ndk)
cd apps/android && gradle :app:assembleDebug
```

## MCP Configuration

Copy the generated JSON snippet from **Settings → Copy Bridge Config** in the desktop app:

```json
{
  "mcpServers": {
    "portallan": {
      "command": "C:\\path\\to\\portallan-mcp-bridge.exe",
      "args": ["--config", "C:\\Users\\<User>\\AppData\\Local\\PortalLAN\\mcp.json"]
    }
  }
}
```

See [docs/mcp-guide.md](docs/mcp-guide.md) for tools, permissions, timeouts, and security guarantees.

## Documentation

- [Protocol v1 Specification](docs/protocol-v1.md)
- [Threat Model & Security Guarantees](docs/threat-model.md)
- [MCP Integration Guide](docs/mcp-guide.md)
- [Building from Source](docs/building.md)
- [Adding a Language (i18n)](docs/i18n.md)
- [Design Tokens (v2)](docs/design-tokens.md)
- [Contributing](CONTRIBUTING.md)
- [Security Policy](SECURITY.md)
- [Changelog](CHANGELOG.md)

## Known Limitations

- **Windows 11 right-click menu**: The registration-free per-user HKCU entry appears under **Show more options** (`Shift+F10`) on Windows 11 (top-level on Windows 10). Moving it to the primary Windows 11 menu requires a signed MSIX/sparse package implementing `IExplorerCommand`.
- **Android custom directories**: Currently publishes received files via `MediaStore` into `Downloads/PortalLAN` (and `agent-inbox/`) without requiring broad storage permissions.
- **Physical-device validation**: Live WeChat `content://` authorization, OEM lock-screen keep-alive policies, and Windows Clash/TUN LAN routing quirks should be tested on target hardware.

## License

Released under the [MIT License](LICENSE).
