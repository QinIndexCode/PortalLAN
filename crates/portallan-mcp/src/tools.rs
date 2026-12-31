use crate::guard::{prepare_send_file, ConfirmRequest, GuardError, GuardPolicy};
use crate::inbox::{list_inbox_files_bounded, read_inbox_file, HARD_MAX_READ_BYTES};
use portallan_core::storage::db::{now_unix, AgentAuditRecord, PairedDeviceRecord};
use portallan_core::transfer::{FileSendOutcome, SendItem};
use portallan_core::PortalNode;
use portallan_proto::message::{
    encode_cbor, ReceiveDestination, TextMsg, TransferOfferMsg, TransferSource,
};
use portallan_proto::MAX_FRAME_PAYLOAD_LEN;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex, Notify};

const DEFAULT_WAIT_MS: u64 = 3_000;
const MAX_WAIT_MS: u64 = 30_000;
const TERMINAL_TASK_TTL: Duration = Duration::from_secs(3_600);
const MAX_RETAINED_TASKS: usize = 200;
const MAX_CLIENT_LABEL_CHARS: usize = 64;
const MAX_ERROR_SUMMARY_CHARS: usize = 512;

/// Safe inline UTF-8 byte ceiling leaving headroom for CBOR + Noise frame headers.
pub const MAX_MCP_TEXT_BYTES: usize = 64_000;
pub const MAX_MCP_NOTE_BYTES: usize = 16_384;
/// Maximum number of local files allowed in a single `send_file` call (bounds open handles).
pub const MAX_SEND_FILES: usize = 256;

/// Coordinates cancellation when an SSE client disconnects mid-request.
/// Detaches cleanly once `send_file` returns `task_id` so normal response close
/// does not cancel a background transfer.
#[derive(Default)]
pub struct RequestCancel {
    cancelled: AtomicBool,
    notify: Notify,
    attached_task: std::sync::Mutex<Option<Arc<AtomicBool>>>,
}

impl RequestCancel {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
        if let Ok(guard) = self.attached_task.lock() {
            if let Some(flag) = guard.as_ref() {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    pub fn attach_task(&self, flag: Arc<AtomicBool>) -> bool {
        if let Ok(mut guard) = self.attached_task.lock() {
            *guard = Some(flag.clone());
        }
        if self.is_cancelled() {
            flag.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    pub fn detach_task(&self) {
        if let Ok(mut guard) = self.attached_task.lock() {
            *guard = None;
        }
    }

    pub async fn cancelled(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        if self.is_cancelled() {
            return;
        }
        notified.await;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub task_id: String,
    pub target_device_id: String,
    pub target_alias: String,
    pub status: String, // "in_progress" | "completed" | "failed" | "cancelled"
    pub bytes_sent: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub file_count: usize,
    pub error: Option<String>,
    pub destination: String,
}

struct TaskInner {
    snapshot: TaskSnapshot,
    finished_at: Option<Instant>,
}

struct LiveTask {
    inner: Mutex<TaskInner>,
    started_at: Instant,
    bytes_sent: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    done_notify: Notify,
}

pub struct McpState {
    pub node: Arc<PortalNode>,
    pub policy: tokio::sync::RwLock<GuardPolicy>,
    tasks: Mutex<HashMap<String, Arc<LiveTask>>>,
}

pub(crate) fn sanitize_client_label(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_CLIENT_LABEL_CHARS)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "mcp-client".to_string()
    } else {
        trimmed.to_string()
    }
}

fn validate_text_frame_limit(text: &str, as_clipboard: bool) -> Result<(), String> {
    if text.len() > MAX_MCP_TEXT_BYTES {
        return Err(format!(
            "text too large ({} bytes > max {MAX_MCP_TEXT_BYTES} bytes); use send_file for larger content",
            text.len()
        ));
    }
    let probe = TextMsg {
        msg_id: "00000000-0000-0000-0000-000000000000".to_string(),
        text: text.to_string(),
        as_clipboard,
        source: TransferSource::Mcp,
    };
    let encoded = encode_cbor(&probe).map_err(|e| format!("failed to encode text message: {e}"))?;
    if encoded.len() > MAX_FRAME_PAYLOAD_LEN {
        return Err(format!(
            "encoded text message exceeds frame limit ({} bytes > {MAX_FRAME_PAYLOAD_LEN} bytes); use send_file for larger content",
            encoded.len()
        ));
    }
    Ok(())
}

fn validate_note_frame_limit(
    note: &Option<String>,
    file_count: u32,
    destination: ReceiveDestination,
) -> Result<(), String> {
    let Some(ref n) = note else {
        return Ok(());
    };
    if n.len() > MAX_MCP_NOTE_BYTES {
        return Err(format!(
            "note too large ({} bytes > max {MAX_MCP_NOTE_BYTES} bytes)",
            n.len()
        ));
    }
    let probe = TransferOfferMsg {
        batch_id: "00000000-0000-0000-0000-000000000000".to_string(),
        file_count,
        total_known_bytes: u64::MAX,
        has_unknown_size: false,
        destination,
        source: TransferSource::Mcp,
        note: Some(n.clone()),
    };
    let encoded = encode_cbor(&probe).map_err(|e| format!("failed to encode transfer offer: {e}"))?;
    if encoded.len() > MAX_FRAME_PAYLOAD_LEN {
        return Err(format!(
            "encoded transfer offer note exceeds frame limit ({} bytes > {MAX_FRAME_PAYLOAD_LEN} bytes)",
            encoded.len()
        ));
    }
    Ok(())
}

fn format_device_list(devices: &[&PairedDeviceRecord]) -> String {
    devices
        .iter()
        .map(|d| format!("{} ({})", d.alias, d.device_id))
        .collect::<Vec<_>>()
        .join(", ")
}

fn summarize_outcomes(outcomes: &[FileSendOutcome]) -> (&'static str, Option<String>) {
    let mut failed_msgs = Vec::new();
    let mut cancelled_msgs = Vec::new();

    for o in outcomes {
        match o {
            FileSendOutcome::Completed { .. } | FileSendOutcome::SkippedDuplicate { .. } => {}
            FileSendOutcome::Failed {
                rel_path, error, ..
            } => failed_msgs.push(format!("{rel_path}: {error:?}")),
            FileSendOutcome::Rejected {
                rel_path, reason, ..
            } => failed_msgs.push(format!("{rel_path}: rejected ({reason:?})")),
            FileSendOutcome::Cancelled {
                rel_path, reason, ..
            } => cancelled_msgs.push(format!("{rel_path}: cancelled ({reason})")),
        }
    }

    if !failed_msgs.is_empty() {
        let mut s = failed_msgs.join("; ");
        if !cancelled_msgs.is_empty() {
            s.push_str("; ");
            s.push_str(&cancelled_msgs.join("; "));
        }
        if s.chars().count() > MAX_ERROR_SUMMARY_CHARS {
            s = format!("{}...", s.chars().take(MAX_ERROR_SUMMARY_CHARS).collect::<String>());
        }
        ("failed", Some(s))
    } else if !cancelled_msgs.is_empty() {
        let mut s = cancelled_msgs.join("; ");
        if s.chars().count() > MAX_ERROR_SUMMARY_CHARS {
            s = format!("{}...", s.chars().take(MAX_ERROR_SUMMARY_CHARS).collect::<String>());
        }
        ("cancelled", Some(s))
    } else {
        ("completed", None)
    }
}

fn parse_destination(args: &Value) -> Result<(&'static str, ReceiveDestination), String> {
    match args.get("destination") {
        None | Some(Value::Null) => Ok(("default", ReceiveDestination::Default)),
        Some(Value::String(s)) if s == "default" => Ok(("default", ReceiveDestination::Default)),
        Some(Value::String(s)) if s == "agent_inbox" => {
            Ok(("agent_inbox", ReceiveDestination::AgentInbox))
        }
        Some(other) => Err(format!(
            "invalid 'destination': expected 'default' or 'agent_inbox', got {other}"
        )),
    }
}

fn parse_wait_ms(args: &Value) -> Result<u64, String> {
    match args.get("wait_ms") {
        None | Some(Value::Null) => Ok(DEFAULT_WAIT_MS),
        Some(v) => v
            .as_u64()
            .map(|n| n.min(MAX_WAIT_MS))
            .ok_or_else(|| format!("invalid 'wait_ms': expected integer 0..={MAX_WAIT_MS}")),
    }
}

fn parse_max_bytes(args: &Value) -> Result<Option<usize>, String> {
    match args.get("max_bytes") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => {
            let n = v.as_u64().ok_or_else(|| {
                format!("invalid 'max_bytes': expected integer 1..={HARD_MAX_READ_BYTES}")
            })?;
            if n == 0 {
                return Err(format!(
                    "invalid 'max_bytes': must be between 1 and {HARD_MAX_READ_BYTES}"
                ));
            }
            Ok(Some(n.min(HARD_MAX_READ_BYTES as u64) as usize))
        }
    }
}

impl McpState {
    pub fn new(node: Arc<PortalNode>, policy: GuardPolicy) -> Arc<Self> {
        Arc::new(Self {
            node,
            policy: tokio::sync::RwLock::new(policy),
            tasks: Mutex::new(HashMap::new()),
        })
    }

    pub async fn update_policy(&self, policy: GuardPolicy) {
        *self.policy.write().await = policy;
    }

    async fn audit_async(
        &self,
        client_label: &str,
        tool: &str,
        target: Option<&str>,
        item: Option<&str>,
        decision: &str,
        outcome: &str,
    ) {
        let node = self.node.clone();
        let rec = AgentAuditRecord {
            id: uuid::Uuid::new_v4().to_string(),
            ts_unix: now_unix(),
            client_label: sanitize_client_label(client_label),
            tool_name: tool.to_string(),
            target_device: target.map(str::to_string),
            path_or_item: item.map(str::to_string),
            decision: decision.to_string(),
            outcome: outcome.to_string(),
        };
        let _ = tokio::task::spawn_blocking(move || {
            let _ = node.db().record_audit(&rec);
        })
        .await;
    }

    async fn list_paired_devices_async(&self) -> Result<Vec<PairedDeviceRecord>, String> {
        let node = self.node.clone();
        tokio::task::spawn_blocking(move || node.db().list_paired_devices())
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    async fn resolve_target(&self, target: Option<&str>) -> Result<PairedDeviceRecord, String> {
        let all_paired: Vec<PairedDeviceRecord> = self
            .list_paired_devices_async()
            .await?
            .into_iter()
            .filter(|d| !d.revoked)
            .collect();
        let allowed: Vec<&PairedDeviceRecord> =
            all_paired.iter().filter(|d| d.agent_send_allowed).collect();

        match target.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                if allowed.len() == 1 {
                    Ok(allowed[0].clone())
                } else if allowed.is_empty() {
                    Err("no paired devices have agent_send_allowed enabled".into())
                } else {
                    Err(format!(
                        "multiple agent-allowed devices found ({}); please specify target device_id",
                        format_device_list(&allowed)
                    ))
                }
            }
            Some(q) => {
                // Priority: exact device_id -> unique exact alias (case-insensitive) -> unique substring match.
                if let Some(d) = allowed.iter().find(|d| d.device_id.eq_ignore_ascii_case(q)) {
                    return Ok((*d).clone());
                }
                let q_lower = q.to_lowercase();
                let exact_aliases: Vec<&PairedDeviceRecord> = allowed
                    .iter()
                    .copied()
                    .filter(|d| d.alias.to_lowercase() == q_lower)
                    .collect();
                if exact_aliases.len() == 1 {
                    return Ok(exact_aliases[0].clone());
                }
                if exact_aliases.len() > 1 {
                    return Err(format!(
                        "ambiguous target '{q}' matches multiple devices: {}; please specify device_id",
                        format_device_list(&exact_aliases)
                    ));
                }

                let sub_matches: Vec<&PairedDeviceRecord> = allowed
                    .iter()
                    .copied()
                    .filter(|d| d.alias.to_lowercase().contains(&q_lower))
                    .collect();
                if sub_matches.len() == 1 {
                    return Ok(sub_matches[0].clone());
                }
                if sub_matches.len() > 1 {
                    return Err(format!(
                        "ambiguous target '{q}' matches multiple devices: {}; please specify device_id",
                        format_device_list(&sub_matches)
                    ));
                }

                // Provide clear feedback if the device exists but agent sending is disabled.
                if let Some(disabled) = all_paired.iter().find(|d| {
                    !d.agent_send_allowed
                        && (d.device_id.eq_ignore_ascii_case(q)
                            || d.alias.to_lowercase() == q_lower
                            || d.alias.to_lowercase().contains(&q_lower))
                }) {
                    return Err(format!(
                        "paired device '{}' ({}) exists, but AI Agent sending is disabled for it; enable it in PortalLAN Settings",
                        disabled.alias, disabled.device_id
                    ));
                }

                Err(format!("no agent-allowed paired device matches '{q}'"))
            }
        }
    }

    async fn prune_tasks(&self) {
        let mut map = self.tasks.lock().await;
        let mut terminal: Vec<(String, Instant)> = Vec::new();
        for (id, task) in map.iter() {
            if let Ok(inner) = task.inner.try_lock() {
                if let Some(done_at) = inner.finished_at {
                    terminal.push((id.clone(), done_at));
                }
            }
        }
        // Evict terminal tasks older than TTL.
        for (id, done_at) in &terminal {
            if done_at.elapsed() >= TERMINAL_TASK_TTL {
                map.remove(id);
            }
        }
        if map.len() <= MAX_RETAINED_TASKS {
            return;
        }
        let mut remaining_terminal: Vec<(String, Instant)> = terminal
            .into_iter()
            .filter(|(id, _)| map.contains_key(id))
            .collect();
        remaining_terminal.sort_by_key(|(_, done_at)| *done_at);
        for (id, _) in remaining_terminal {
            if map.len() <= MAX_RETAINED_TASKS {
                break;
            }
            map.remove(&id);
        }
    }

    pub fn tool_definitions() -> Value {
        json!({
            "tools": [
                {
                    "name": "list_paired_devices",
                    "description": "List paired PortalLAN devices, online status, and whether AI Agent sending is allowed.",
                    "inputSchema": { "type": "object", "properties": {} }
                },
                {
                    "name": "send_file",
                    "description": "Send one or more local files to a paired device over the encrypted PortalLAN tunnel. Waits up to wait_ms (default 3000ms) and emits progress notifications; returns task_id if still in progress.",
                    "inputSchema": {
                        "type": "object",
                        "required": ["paths"],
                        "properties": {
                            "paths": { "type": "array", "maxItems": MAX_SEND_FILES, "items": { "type": "string" } },
                            "target": { "type": "string", "description": "Optional device ID or alias. Can be omitted if exactly one paired device allows agent send." },
                            "destination": { "type": "string", "enum": ["default", "agent_inbox"], "default": "default" },
                            "note": { "type": "string", "maxLength": MAX_MCP_NOTE_BYTES, "description": "Optional note (server enforces max 16384 UTF-8 bytes)." },
                            "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 3000 }
                        }
                    }
                },
                {
                    "name": "send_text",
                    "description": "Send short UTF-8 text or a link to a paired device (max 64000 UTF-8 bytes; use send_file for larger content).",
                    "inputSchema": {
                        "type": "object",
                        "required": ["text"],
                        "properties": {
                            "text": { "type": "string", "maxLength": MAX_MCP_TEXT_BYTES, "description": "UTF-8 text (server enforces max 64000 UTF-8 bytes, fewer for multi-byte chars)." },
                            "target": { "type": "string" },
                            "as_clipboard": { "type": "boolean", "default": false }
                        }
                    }
                },
                {
                    "name": "get_transfer_status",
                    "description": "Query live progress or final outcome of an MCP transfer task.",
                    "inputSchema": {
                        "type": "object",
                        "required": ["task_id"],
                        "properties": { "task_id": { "type": "string" } }
                    }
                },
                {
                    "name": "cancel_transfer",
                    "description": "Cancel an in-progress MCP transfer task.",
                    "inputSchema": {
                        "type": "object",
                        "required": ["task_id"],
                        "properties": { "task_id": { "type": "string" } }
                    }
                },
                {
                    "name": "list_agent_inbox",
                    "description": "List files inside the isolated PortalLAN/agent-inbox/ directory only.",
                    "inputSchema": { "type": "object", "properties": {} }
                },
                {
                    "name": "read_agent_inbox_file",
                    "description": "Read metadata and bounded UTF-8 text preview from a file strictly inside PortalLAN/agent-inbox/.",
                    "inputSchema": {
                        "type": "object",
                        "required": ["rel_path"],
                        "properties": {
                            "rel_path": { "type": "string" },
                            "max_bytes": { "type": "integer", "minimum": 1, "maximum": 262144, "default": 65536 }
                        }
                    }
                }
            ]
        })
    }

    pub async fn call_tool(
        self: &Arc<Self>,
        name: &str,
        args: Value,
        progress_token: Option<Value>,
        progress_tx: Option<mpsc::Sender<Value>>,
        client_label: &str,
    ) -> Result<Value, String> {
        self.call_tool_with_cancel(name, args, progress_token, progress_tx, client_label, None)
            .await
    }

    pub async fn call_tool_with_cancel(
        self: &Arc<Self>,
        name: &str,
        args: Value,
        progress_token: Option<Value>,
        progress_tx: Option<mpsc::Sender<Value>>,
        client_label: &str,
        request_cancel: Option<Arc<RequestCancel>>,
    ) -> Result<Value, String> {
        let client_label = sanitize_client_label(client_label);
        match name {
            "list_paired_devices" => {
                let devices = self.list_paired_devices_async().await?;
                let mut list = Vec::new();
                for d in devices {
                    let online = self.node.is_peer_online(&d.device_id).await;
                    list.push(json!({
                        "device_id": d.device_id,
                        "alias": d.alias,
                        "kind": d.device_kind,
                        "online": online,
                        "agent_send_allowed": d.agent_send_allowed,
                        "last_seen_unix": d.last_seen_unix,
                    }));
                }
                self.audit_async(&client_label, name, None, None, "allow_read", "ok")
                    .await;
                Ok(json!({ "devices": list }))
            }
            "send_file" => {
                self.handle_send_file(
                    args,
                    progress_token,
                    progress_tx,
                    &client_label,
                    request_cancel,
                )
                .await
            }
            "send_text" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'text'".to_string())?
                    .to_string();
                let target_arg = args.get("target").and_then(|v| v.as_str());
                let as_clipboard = match args.get("as_clipboard") {
                    None | Some(Value::Null) => false,
                    Some(Value::Bool(b)) => *b,
                    Some(other) => {
                        return Err(format!(
                            "invalid 'as_clipboard': expected boolean, got {other}"
                        ));
                    }
                };
                validate_text_frame_limit(&text, as_clipboard)?;
                let peer = self.resolve_target(target_arg).await?;
                if !self.node.is_peer_online(&peer.device_id).await {
                    let _ = self.node.connect_paired(&peer.device_id, None).await;
                }
                let res = self
                    .node
                    .send_text(&peer.device_id, text, as_clipboard, TransferSource::Mcp)
                    .await;
                match res {
                    Ok(ack) => {
                        let outcome = if ack.accepted { "completed" } else { "rejected" };
                        self.audit_async(
                            &client_label,
                            name,
                            Some(&peer.alias),
                            Some("text"),
                            "allow",
                            outcome,
                        )
                        .await;
                        Ok(json!({
                            "status": outcome,
                            "target_device_id": peer.device_id,
                            "target_alias": peer.alias,
                            "msg_id": ack.msg_id,
                            "accepted": ack.accepted,
                        }))
                    }
                    Err(e) => {
                        self.audit_async(
                            &client_label,
                            name,
                            Some(&peer.alias),
                            Some("text"),
                            "allow",
                            &format!("error: {e}"),
                        )
                        .await;
                        Err(e.to_string())
                    }
                }
            }
            "get_transfer_status" => {
                let tid = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'task_id'".to_string())?;
                let task = self
                    .tasks
                    .lock()
                    .await
                    .get(tid)
                    .cloned()
                    .ok_or_else(|| format!("unknown task_id: {tid}"))?;
                let mut snap = task.inner.lock().await.snapshot.clone();
                if snap.status == "in_progress" {
                    snap.bytes_sent = task.bytes_sent.load(Ordering::Relaxed);
                    let elapsed = task.started_at.elapsed().as_secs_f64().max(0.001);
                    snap.speed_bps = (snap.bytes_sent as f64 / elapsed) as u64;
                }
                serde_json::to_value(snap).map_err(|e| e.to_string())
            }
            "cancel_transfer" => {
                let tid = args
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'task_id'".to_string())?;
                let task = self
                    .tasks
                    .lock()
                    .await
                    .get(tid)
                    .cloned()
                    .ok_or_else(|| format!("unknown task_id: {tid}"))?;
                let (status, target_alias) = {
                    let inner = task.inner.lock().await;
                    (
                        inner.snapshot.status.clone(),
                        inner.snapshot.target_alias.clone(),
                    )
                };
                if status == "in_progress" {
                    task.cancel_flag.store(true, Ordering::SeqCst);
                    self.audit_async(
                        &client_label,
                        name,
                        Some(&target_alias),
                        Some(tid),
                        "allow",
                        "cancel_requested",
                    )
                    .await;
                    Ok(json!({
                        "task_id": tid,
                        "cancelling": true,
                        "status": status,
                    }))
                } else {
                    Ok(json!({
                        "task_id": tid,
                        "cancelling": false,
                        "status": status,
                    }))
                }
            }
            "list_agent_inbox" => {
                let inbox = self.node.storage().agent_inbox_path();
                let res = tokio::task::spawn_blocking(move || list_inbox_files_bounded(&inbox))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())?;
                self.audit_async(&client_label, name, None, Some("agent-inbox"), "allow_inbox", "ok")
                    .await;
                Ok(json!({ "files": res.files, "truncated": res.truncated }))
            }
            "read_agent_inbox_file" => {
                let rel = args
                    .get("rel_path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'rel_path'".to_string())?
                    .to_string();
                let max_bytes = parse_max_bytes(&args)?;
                let inbox = self.node.storage().agent_inbox_path();
                let rel_for_read = rel.clone();
                let read_res = tokio::task::spawn_blocking(move || {
                    read_inbox_file(&inbox, &rel_for_read, max_bytes)
                })
                .await
                .map_err(|e| e.to_string())?;
                match read_res {
                    Ok(res) => {
                        self.audit_async(&client_label, name, None, Some(&rel), "allow_inbox", "ok")
                            .await;
                        serde_json::to_value(res).map_err(|e| e.to_string())
                    }
                    Err(e) => {
                        self.audit_async(
                            &client_label,
                            name,
                            None,
                            Some(&rel),
                            "deny_inbox",
                            &e.to_string(),
                        )
                        .await;
                        Err(e.to_string())
                    }
                }
            }
            other => Err(format!("unknown tool: {other}")),
        }
    }

    async fn handle_send_file(
        self: &Arc<Self>,
        args: Value,
        progress_token: Option<Value>,
        progress_tx: Option<mpsc::Sender<Value>>,
        client_label: &str,
        request_cancel: Option<Arc<RequestCancel>>,
    ) -> Result<Value, String> {
        let raw_paths = args
            .get("paths")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "missing 'paths' array".to_string())?;
        if raw_paths.is_empty() {
            return Err("'paths' must not be empty".into());
        }
        if raw_paths.len() > MAX_SEND_FILES {
            return Err(format!(
                "too many files in one send_file call ({} > max {MAX_SEND_FILES})",
                raw_paths.len()
            ));
        }
        let mut parsed_paths = Vec::with_capacity(raw_paths.len());
        for rv in raw_paths {
            let p_str = rv
                .as_str()
                .ok_or_else(|| "each entry in 'paths' must be a string".to_string())?;
            parsed_paths.push(PathBuf::from(p_str));
        }

        let (dest_str, destination) = parse_destination(&args)?;
        let note = match args.get("note") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err("invalid 'note': expected string".into()),
        };
        validate_note_frame_limit(&note, parsed_paths.len() as u32, destination)?;
        let wait_ms = parse_wait_ms(&args)?;

        let target_arg = args.get("target").and_then(|v| v.as_str());
        let peer = self.resolve_target(target_arg).await?;

        // Check peer online (attempt quick Noise_IK auto-reconnect first) BEFORE touching files or showing confirmation prompts.
        if !self.node.is_peer_online(&peer.device_id).await {
            if let Err(e) = self.node.connect_paired(&peer.device_id, None).await {
                return Err(format!(
                    "peer '{}' ({}) is offline ({e})",
                    peer.alias, peer.device_id
                ));
            }
        }

        // Phase 1: Validate, blacklist-check, open, and TOCTOU-verify ALL files BEFORE any popup.
        let policy = self.policy.read().await.clone();
        let mut prepared_files = Vec::with_capacity(parsed_paths.len());
        for path in &parsed_paths {
            let p_clone = path.clone();
            let pol_clone = policy.clone();
            let prep_res = tokio::task::spawn_blocking(move || prepare_send_file(&p_clone, &pol_clone))
                .await
                .map_err(|e| GuardError::Io(std::io::Error::other(e)))
                .and_then(|r| r);
            match prep_res {
                Ok(p) => prepared_files.push(p),
                Err(GuardError::BlockedSensitivePath { rule, path }) => {
                    self.audit_async(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&path),
                        "deny_blacklist",
                        &rule,
                    )
                    .await;
                    return Err(format!("blocked_sensitive_path ({rule}): {path}"));
                }
                Err(e) => {
                    self.audit_async(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&path.display().to_string()),
                        "deny_error",
                        &e.to_string(),
                    )
                    .await;
                    return Err(e.to_string());
                }
            }
        }

        // Phase 2: Request user confirmation for non-whitelisted files (cancellable on SSE disconnect).
        let mut send_items = Vec::with_capacity(prepared_files.len());
        let mut approved_audits: Vec<(String, &'static str)> =
            Vec::with_capacity(prepared_files.len());
        let mut total_bytes = 0u64;

        for (idx, prepared) in prepared_files.into_iter().enumerate() {
            let canon_str = prepared.canonical_path.display().to_string();
            let decision_label = if prepared.whitelisted {
                "allow_whitelist"
            } else {
                if request_cancel
                    .as_ref()
                    .is_some_and(|c| c.is_cancelled())
                {
                    self.audit_async(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&canon_str),
                        "deny_cancelled",
                        "client_disconnected",
                    )
                    .await;
                    return Err("cancelled: client disconnected before confirmation".into());
                }
                let req = ConfirmRequest {
                    canonical_path: prepared.canonical_path.clone(),
                    size_bytes: prepared.size_bytes,
                    target_alias: peer.alias.clone(),
                    destination: dest_str.to_string(),
                };
                let approved = if let Some(ref rc) = request_cancel {
                    tokio::select! {
                        ok = policy.confirm_callback.confirm_send(req) => ok,
                        _ = rc.cancelled() => {
                            self.audit_async(
                                client_label,
                                "send_file",
                                Some(&peer.alias),
                                Some(&canon_str),
                                "deny_cancelled",
                                "client_disconnected",
                            ).await;
                            return Err("cancelled: client disconnected during confirmation".into());
                        }
                    }
                } else {
                    policy.confirm_callback.confirm_send(req).await
                };
                if !approved {
                    self.audit_async(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&canon_str),
                        "deny_user",
                        "rejected",
                    )
                    .await;
                    return Err(format!("denied_by_user: {canon_str}"));
                }
                "allow_prompt"
            };

            let fname = prepared
                .canonical_path
                .file_name()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| format!("file_{}", idx + 1));
            let file_for_item = prepared.file;
            let item = tokio::task::spawn_blocking(move || {
                SendItem::from_open_file((idx + 1) as u32, file_for_item, fname)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            let item_bytes = item.total_size.unwrap_or(prepared.size_bytes);
            total_bytes = total_bytes.saturating_add(item_bytes);
            approved_audits.push((canon_str, decision_label));
            send_items.push(item);
        }

        // Re-check peer online in case it disconnected during a confirmation popup (retry quick reconnect once).
        if !self.node.is_peer_online(&peer.device_id).await {
            if self.node.connect_paired(&peer.device_id, None).await.is_err() {
                for (canon_str, _) in approved_audits {
                    self.audit_async(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&canon_str),
                        "deny_offline",
                        "peer_disconnected_during_confirm",
                    )
                    .await;
                }
                return Err(format!("peer '{}' ({}) is offline", peer.alias, peer.device_id));
            }
        }

        for (canon_str, decision_label) in approved_audits {
            self.audit_async(
                client_label,
                "send_file",
                Some(&peer.alias),
                Some(&canon_str),
                decision_label,
                "approved",
            )
            .await;
        }

        let task_id = uuid::Uuid::new_v4().to_string();
        let file_count = send_items.len();
        let bytes_atomic = Arc::new(AtomicU64::new(0));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        if let Some(ref rc) = request_cancel {
            if !rc.attach_task(cancel_flag.clone()) {
                return Err("cancelled: client disconnected before transfer start".into());
            }
        }
        let live = Arc::new(LiveTask {
            inner: Mutex::new(TaskInner {
                snapshot: TaskSnapshot {
                    task_id: task_id.clone(),
                    target_device_id: peer.device_id.clone(),
                    target_alias: peer.alias.clone(),
                    status: "in_progress".into(),
                    bytes_sent: 0,
                    total_bytes,
                    speed_bps: 0,
                    file_count,
                    error: None,
                    destination: dest_str.to_string(),
                },
                finished_at: None,
            }),
            started_at: Instant::now(),
            bytes_sent: bytes_atomic.clone(),
            cancel_flag: cancel_flag.clone(),
            done_notify: Notify::new(),
        });
        self.prune_tasks().await;
        self.tasks.lock().await.insert(task_id.clone(), live.clone());

        // Per-file progress aggregation across pipelined streams.
        let per_file = Arc::new(std::sync::Mutex::new(HashMap::<u32, u64>::new()));
        let bytes_agg = bytes_atomic.clone();
        let pcb = Arc::new(move |fid: u32, sent: u64| {
            if let Ok(mut m) = per_file.lock() {
                m.insert(fid, sent);
                let sum: u64 = m.values().sum();
                bytes_agg.store(sum, Ordering::Relaxed);
            }
        });

        let node = self.node.clone();
        let peer_id = peer.device_id.clone();
        let peer_alias = peer.alias.clone();
        let client_for_bg = client_label.to_string();
        let tid_bg = task_id.clone();
        let tid_audit = task_id.clone();
        let live_bg = live.clone();
        let cflag_bg = cancel_flag.clone();
        let state_bg = self.clone();

        tokio::spawn(async move {
            let res = node
                .send_batch_controlled(
                    &peer_id,
                    tid_bg,
                    send_items,
                    destination,
                    TransferSource::Mcp,
                    note,
                    Some(cflag_bg),
                    Some(pcb),
                )
                .await;
            let (final_status, final_error) = match res {
                Ok(batch) => {
                    let (st, err) = summarize_outcomes(&batch.outcomes);
                    (st, err)
                }
                Err(e) => ("failed", Some(e.to_string())),
            };
            {
                let mut inner = live_bg.inner.lock().await;
                inner.snapshot.bytes_sent = live_bg.bytes_sent.load(Ordering::Relaxed);
                let elapsed = live_bg.started_at.elapsed().as_secs_f64().max(0.001);
                inner.snapshot.speed_bps = (inner.snapshot.bytes_sent as f64 / elapsed) as u64;
                inner.snapshot.status = final_status.into();
                inner.snapshot.error = final_error.clone();
                inner.finished_at = Some(Instant::now());
            }
            live_bg.done_notify.notify_waiters();

            let outcome_msg = match final_error {
                Some(ref err) => format!("{final_status}: {err}"),
                None => final_status.to_string(),
            };
            state_bg
                .audit_async(
                    &client_for_bg,
                    "send_file",
                    Some(&peer_alias),
                    Some(&tid_audit),
                    "transfer_result",
                    &outcome_msg,
                )
                .await;
        });

        // Short wait (`wait_ms`) with periodic MCP progress notifications.
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            // Register waiter BEFORE inspecting status to avoid missed-wakeup latency.
            let notified = live.done_notify.notified();
            tokio::pin!(notified);
            let cur_status = live.inner.lock().await.snapshot.status.clone();
            if cur_status != "in_progress" {
                break;
            }
            if let (Some(tok), Some(tx)) = (&progress_token, &progress_tx) {
                let sent = live.bytes_sent.load(Ordering::Relaxed);
                let notif = json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/progress",
                    "params": {
                        "progressToken": tok,
                        "progress": sent,
                        "total": total_bytes,
                    }
                });
                let _ = tx.try_send(notif);
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let remaining = (deadline - now).min(Duration::from_millis(120));
            let _ = tokio::time::timeout(remaining, notified).await;
        }

        // Detach SSE disconnect cancellation before returning task_id to caller.
        if let Some(ref rc) = request_cancel {
            rc.detach_task();
        }

        let mut snap = live.inner.lock().await.snapshot.clone();
        if snap.status == "in_progress" {
            snap.bytes_sent = live.bytes_sent.load(Ordering::Relaxed);
            let elapsed = live.started_at.elapsed().as_secs_f64().max(0.001);
            snap.speed_bps = (snap.bytes_sent as f64 / elapsed) as u64;
        }
        serde_json::to_value(snap).map_err(|e| e.to_string())
    }
}
