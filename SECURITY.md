# Security Policy

PortalLAN is built around local encrypted peer-to-peer transport and strictly sandboxed MCP access.

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities. Instead, report them privately via GitHub Security Advisories on this repository with:

- Affected component (`portallan-proto`, `portallan-crypto`, `portallan-core`, `portallan-mcp`, `apps/desktop`, or `apps/android`)
- Reproduction steps or proof of concept
- Expected vs. actual security impact

## Core Security Boundaries

- **Transport**: TCP with `Noise_XX` (pairing, prologue `PortalLAN/1.0/XX`) and `Noise_IK` (reconnection, prologue `PortalLAN/1.0/IK`), unidirectional rekeying, and `BLAKE3` verification before atomic commit.
- **Secrets at rest**: Windows DPAPI envelope (`%LOCALAPPDATA%\PortalLAN\vault.bin`); Android Keystore AES-256-GCM (StrongBox preferred, TEE fallback, stored in `noBackupFilesDir`).
- **Discovery**: 48-byte fixed-size AEAD UDP probes keyed by per-pair shared discovery secret and 5-minute time window (`±1` skew).
- **Path traversal & disk exhaustion**: Strict relative path sanitization, symlink rejection, reserved Windows filename rejection, and per-volume safety watermarks.
- **MCP sandbox**: `127.0.0.1` loopback binding with Bearer token and Origin checks, immutable sensitive-path hard blacklist, handle-locked TOCTOU verification (`GetFinalPathNameByHandleW`), component-level whitelist, popup confirmation for outside-whitelist sends, and read access restricted to `<receive_root>/agent-inbox/`.
