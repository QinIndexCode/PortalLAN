# Building from Source

## Prerequisites

- **Rust** `1.82+` (`1.94.0` tested locally)
- **Node.js** `20+` and **pnpm** `9+`
- **Windows desktop build**: MSVC Build Tools (recommended for CI) or MinGW-w64 `gcc` (`x86_64-pc-windows-gnu`), plus WebView2 Runtime (preinstalled on Windows 11).
- **Android build**: JDK `17` or `21`, Android SDK (`compileSdk 35`, `minSdk 26`), NDK `27+`, Gradle `8.7`, `cargo-ndk`, and Rust targets `aarch64-linux-android` & `x86_64-linux-android`.

## 1. Rust Core & MCP Tests

```bash
cargo test --workspace
```

> **Windows MinGW note**: If your global `PATH` shadows MinGW DLLs and `gcc.exe` exits silently with code `1`, prepend your MinGW `bin` folder before running `cargo`:
> ```powershell
> $env:PATH = "C:\ProgramData\mingw64\mingw64\bin;$env:PATH"
> ```

## 2. Windows Desktop App & MCP Bridge

```bash
pnpm install
pnpm build:desktop
cargo build --release -p portallan-mcp-bridge
cargo build --release --manifest-path apps/desktop/src-tauri/Cargo.toml
```

Output binaries:
- `apps/desktop/src-tauri/target/release/portallan-desktop.exe`
- `apps/desktop/src-tauri/target/release/WebView2Loader.dll` (required alongside `portallan-desktop.exe` on `x86_64-pc-windows-gnu` MinGW builds; `x86_64-pc-windows-msvc` CI/Release builds statically link `WebView2LoaderStatic.lib` and do not need this DLL)
- `target/release/portallan-mcp-bridge.exe`

Copy `portallan-mcp-bridge.exe` (and `WebView2Loader.dll` for MinGW builds) beside `portallan-desktop.exe` when distributing or installing locally. If a target Windows 10 machine lacks the Microsoft Edge WebView2 Runtime, install the Evergreen Bootstrapper from Microsoft.

To build an NSIS installer bundle via Tauri CLI:

```bash
pnpm --filter @portallan/desktop exec tauri build
```

## 3. Android Native App

1. Add Android Rust targets and install `cargo-ndk`:

```bash
rustup target add aarch64-linux-android x86_64-linux-android
cargo install cargo-ndk
```

2. Cross-compile the UniFFI shared library into `jniLibs`:

```bash
cargo ndk -t arm64-v8a -t x86_64 \
  -o apps/android/core-bridge/src/main/jniLibs \
  build --release -p portallan-ffi
```

3. Build the APK with Gradle:

```bash
cd apps/android
gradle :app:assembleDebug
```

Debug APK output: `apps/android/app/build/outputs/apk/debug/app-debug.apk`.
