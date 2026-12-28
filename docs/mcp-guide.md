# MCP Integration Guide

PortalLAN exposes a local-only **Model Context Protocol (MCP)** server so desktop AI Agents (e.g. Claude Desktop, Cursor, or custom CLI agents) can send files/text to paired devices and inspect files dropped into an isolated inbox.

## Process Model (Single Engine)

- The Windows desktop process (`portallan-desktop.exe`) is the **sole owner** of network ports, SQLite state, and DPAPI identity keys.
- It binds a Streamable HTTP endpoint on `127.0.0.1:41920/mcp` (authenticated by a random Bearer token stored in `%LOCALAPPDATA%\PortalLAN\mcp.json` with Origin validation).
- `portallan-mcp-bridge.exe` is a lightweight `stdio ↔ HTTP` forwarder that connects MCP clients using `stdio` transport to the running desktop host without starting a second engine. If the desktop app is not running or `mcp.json` is stale, the bridge fails fast with JSON-RPC error `-32001`.

## Client Configuration

Open **Settings → Copy Bridge Config** in PortalLAN desktop and paste the snippet into your MCP client config:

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

## Available Tools

| Tool | Description |
| :--- | :--- |
| `list_paired_devices` | Lists paired devices, online state, and `agent_send_allowed` flag. |
| `send_file` | Sends local files over the encrypted tunnel (`paths`, optional `target` alias/ID, `destination`: `"default"` \| `"agent_inbox"`, `note`, `wait_ms` default `3000`, max `30000`). Emits SSE `notifications/progress` and returns `task_id` if still running past `wait_ms`. |
| `send_text` | Sends short UTF-8 text or a link (`text`, optional `target`, `as_clipboard`). |
| `get_transfer_status` | Queries live progress or final outcome by `task_id`. |
| `cancel_transfer` | Cancels an in-progress transfer by `task_id`. |
| `list_agent_inbox` | Lists files strictly inside `<receive_root>/agent-inbox/`. |
| `read_agent_inbox_file` | Reads metadata and bounded UTF-8 text preview (`max_bytes` up to `262144`) strictly inside `<receive_root>/agent-inbox/`. |

### Target Device Resolution

- Pass an exact `device_id`, exact case-insensitive `alias`, or unique substring.
- When exactly **one** paired device has `agent_send_allowed = true`, `target` may be omitted.

## Security Guardrails

1. **Immutable hard blacklist** (evaluated before whitelist, cannot be overridden): blocks `.ssh`, `.gnupg`, `.aws`, `.env*`, `*.pem`, `*.key`, browser credential databases, OS credential vaults, and PortalLAN's own config directory (`%LOCALAPPDATA%\PortalLAN`).
2. **TOCTOU handle verification**: Opens the file handle and verifies canonical real path via `GetFinalPathNameByHandleW` on Windows so symlink swaps cannot bypass checks.
3. **Whitelist + confirmation popup**: Paths inside user-configured whitelist directories send automatically. Paths outside the whitelist (but not blacklisted) open a 30-second default-deny confirmation modal in PortalLAN desktop.
4. **Isolated `agent-inbox/`**: Read tools can only access `<receive_root>/agent-inbox/`. Personal received files outside `agent-inbox/` are never exposed to MCP.
5. **Audit log**: Every MCP tool invocation and allow/deny decision is recorded locally and viewable in Settings.
