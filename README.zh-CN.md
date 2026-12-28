<div align="center">
  <img src="docs/assets/icon.png" width="96" height="96" alt="PortalLAN" />

  <h1>PortalLAN</h1>

  <p>
    <a href="README.md">English</a> · <strong>简体中文</strong>
  </p>

  <p>
    面向 <strong>Windows ↔ Android（以及多台 Windows 互传）</strong> 的轻量、强隐私、零云端局域网文件与文本互传工具，内置受控 <strong>MCP</strong> 能力供 AI Agent 直接发送文件。
  </p>

  <p>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-1A1A1D.svg?style=flat-square" alt="MIT License" /></a>
    <a href="https://github.com/QinIndexCode/PortalLAN/actions/workflows/ci.yml"><img src="https://github.com/QinIndexCode/PortalLAN/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <img src="https://img.shields.io/badge/platform-Windows%20%7C%20Android-2E855A.svg?style=flat-square" alt="Platform" />
    <img src="https://img.shields.io/badge/protocol-Noise__XX%20%2F%20Noise__IK-B8741E.svg?style=flat-square" alt="Protocol" />
  </p>
</div>

---

## 核心特性

- **一次配对，免扫码直发**：首次扫码（携带按优先级排序的多候选 LAN IP、静态公钥指纹与一次性令牌）或手动 `IP:Port` 核对 6 位 SAS 校验码；后续优先直连上次有效地址，失败回退隐身 UDP 探测。
- **定制加密传输协议（`PortalLAN Protocol v1`）**：
  - TCP 首字节区分握手模式（`0x01 = Noise_XX`，`0x02 = Noise_IK`），绑定独立 Prologue（`PortalLAN/1.0/XX`、`PortalLAN/1.0/IK`）。
  - 未开配对窗口且无有效 QR Token 时立即拒绝 `0x01`；QR 配对先校验 `remote_static_pk == qr.pk` 后才发送 `pair_token`。
  - 单向密钥轮换（发送方 `rekey_outgoing()` / 接收方 `rekey_incoming()`），避免全双工竞态。
  - `1 MiB` 逻辑分块、`32 KiB` 切片（精确 `32 × 32768 = 1 MiB`）、最多 `16` 路并发流水线、`.part` + `.resume` 原子落盘与 `BLAKE3` 校验。
  - 48 字节定长 AEAD 隐身 UDP 发现信标（`5 min` 时间片、`±1` 容错，无明文设备名或端口泄露）。
  - 原生支持未知长度流式传输（Android `content://` `detachFd` 零拷贝与 `ByteStreamReader` 回调双路径）。
- **Windows 桌面端体验**：
  - 紧凑无边框托盘贴边面板（`420×600`），暖灰浅色 / 哑光石墨深色与 `1px` 细线描边。
  - 支持拖放至设备卡片直发、原生多选文件/现代文件夹选择器（`IFileOpenDialog` / `GetOpenFileNameW`）与文件夹递归发送。
  - 免管理员用户级 **资源管理器右键菜单**（单实例 IPC 聚合多选文件），在**右下角弹出选设备与实时进度浮窗**（速率、ETA、取消、完成后自动收起）。
  - 设置页可直接点击「选择」唤起现代资源管理器文件夹对话框切换存储目录，并带安全水位线（`VolumeSpaceLedger`）与孤儿缓存清理。
- **Android 原生端体验**：
  - 纯 Kotlin + Jetpack Compose，经 `UniFFI` 复用同一套 Rust 核心引擎。
  - 同时支持系统 **「分享」（`ACTION_SEND` / `ACTION_SEND_MULTIPLE`）** 与 **「用其他应用打开」（`ACTION_VIEW`，如微信文档）**，弹出半屏设备选择浮层（含置顶 `Agent Inbox` 快捷项）。
  - 常驻待命前台服务（`connectedDevice`）与传输/探测按需持锁（`WifiLock` / `WakeLock` / `MulticastLock`）。
- **受控 MCP（AI Agent 协同）**：
  - 桌面主进程唯一持有监听端口与状态，暴露 `127.0.0.1:41920/mcp`（Streamable HTTP + Bearer Token + Origin 校验）；`portallan-mcp-bridge` 提供零双引擎 `stdio` 转发。
  - 不可覆盖的敏感目录硬黑名单（`.ssh`、`.gnupg`、`.aws`、`.env*`、`*.pem`、`*.key`、浏览器凭证等）+ `GetFinalPathNameByHandleW` TOCTOU 句柄校验 + 组件级白名单 + 越界弹窗确认 + 隔离 `agent-inbox/` 读取。
- **可扩展多语言（i18n）**：双端内置 `English` 与 `简体中文`，新增语言只需新增一份词典并在单一注册表添加一行。

## 界面预览

| 桌面端（浅色） | 桌面端（深色） | 设置页（文件夹选择与右键菜单） | 右下角快速发送弹窗 |
| :---: | :---: | :---: | :---: |
| <img src="docs/preview/zh-CN/desktop_light.png" width="220" alt="Desktop Light" /> | <img src="docs/preview/zh-CN/desktop_dark.png" width="220" alt="Desktop Dark" /> | <img src="docs/preview/zh-CN/desktop_settings.png" width="220" alt="Desktop Settings" /> | <img src="docs/preview/zh-CN/desktop_toast_pick.png" width="220" alt="Quick Send Toast" /> |

| Android（浅色） | Android（深色） | Android（扫码配对） | Android（`ACTION_VIEW` 浮层） |
| :---: | :---: | :---: | :---: |
| <img src="docs/preview/zh-CN/android_light.png" width="190" alt="Android Light" /> | <img src="docs/preview/zh-CN/android_dark.png" width="190" alt="Android Dark" /> | <img src="docs/preview/zh-CN/android_qr.png" width="190" alt="Android QR" /> | <img src="docs/preview/zh-CN/android_view_sheet.png" width="190" alt="Android Open-with Sheet" /> |

## 架构概览

```mermaid
flowchart LR
  subgraph Core["共享 Rust 核心 (crates/)"]
    Proto["portallan-proto\n帧协议 · CBOR · 路径净化"]
    Crypto["portallan-crypto\nNoise_XX/IK · AEAD · BLAKE3"]
    Engine["portallan-core\n引擎 · 存储抽象 · 账本 · DB"]
    Mcp["portallan-mcp\n127.0.0.1 Streamable HTTP"]
    Bridge["portallan-mcp-bridge\nstdio ↔ HTTP"]
    Ffi["portallan-ffi\nUniFFI Kotlin 绑定"]
  end

  Win["apps/desktop\nTauri v2 · React 19 · TS"]
  And["apps/android\nKotlin · Jetpack Compose"]
  Agent["AI Agent\n(Claude / Cursor 等)"]

  Win --> Engine
  Win --> Mcp
  Agent --> Bridge --> Mcp
  And --> Ffi --> Engine
  Engine --> Crypto --> Proto
```

## 快速构建

完整环境要求与步骤请参阅 [docs/building.md](docs/building.md)。

```bash
# 1. 运行 Rust 工作区单元测试与集成测试
cargo test --workspace

# 2. 构建 Windows 桌面端与 MCP Bridge
pnpm install
pnpm build:desktop
cargo build --release -p portallan-mcp-bridge
cargo build --release --manifest-path apps/desktop/src-tauri/Cargo.toml

# 3. 构建 Android APK（先通过 cargo-ndk 交叉编译 libportallan_ffi.so）
cd apps/android && gradle :app:assembleDebug
```

## MCP 配置示例

在桌面端 **设置 → 复制 Bridge 配置** 可直接获取本机路径配置：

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

更多说明请参阅 [docs/mcp-guide.md](docs/mcp-guide.md)。

## 相关文档

- [协议 v1 规范](docs/protocol-v1.md)
- [威胁模型与安全保障](docs/threat-model.md)
- [MCP 接入指南](docs/mcp-guide.md)
- [源码构建指南](docs/building.md)
- [多语言扩展指南 (i18n)](docs/i18n.md)
- [设计令牌 (v2)](docs/design-tokens.md)
- [参与贡献](CONTRIBUTING.md)
- [安全策略](SECURITY.md)
- [更新日志](CHANGELOG.md)

## 已知限制

- **Windows 11 右键菜单位置**：免管理员、免签名的 HKCU 经典菜单在 Windows 11 位于 **「显示更多选项」（`Shift+F10`）** 中（Windows 10 为一级菜单）；进入 Win11 一级菜单需带签名的 MSIX/Sparse Package 实现 `IExplorerCommand`。
- **Android 接收目录**：当前通过 `MediaStore` 自动落盘至 `Downloads/PortalLAN`（及隔离的 `agent-inbox/`），无需申请宽泛存储权限。
- **真机待验证项**：真实微信 `content://` 授权、国产 ROM 息屏保活与 Clash/TUN 局域网绕过仍需在物理设备环境中实测。

## 开源协议

基于 [MIT License](LICENSE) 开源。
