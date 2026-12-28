# Contributing to PortalLAN

Thank you for contributing to PortalLAN!

## Guidelines

- **Zero-cloud privacy first**: Do not add telemetry, remote analytics, or external HTTP callbacks.
- **Single-engine process model**: On desktop, only the main tray process holds listening sockets, SQLite, and DPAPI secrets.
- **Strict design restraint**: Follow [docs/design-tokens.md](docs/design-tokens.md) — monochrome Warm Alabaster / Matte Obsidian surfaces, `1px` borders, hardware LED indicators, sans-serif prose, and monospace `tabular-nums` strictly for technical values.
- **Keep translations in sync**: When adding UI strings, update both `en` and `zh-CN` dictionaries (see [docs/i18n.md](docs/i18n.md)).

## Local Checks

```bash
cargo test --workspace
pnpm build:desktop
cargo build --release --manifest-path apps/desktop/src-tauri/Cargo.toml
```

For Android changes:

```bash
cd apps/android && gradle :app:assembleDebug
```

## Pull Requests

1. Fork the repository and create a feature branch.
2. Keep changes focused and document any protocol, storage, or permission changes in `docs/`.
3. Verify tests pass and describe how you tested your change (note explicitly if physical-device verification is still pending).
