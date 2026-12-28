use crate::guard::{open_and_verify_send_file, GuardError, GuardPolicy};
use crate::inbox::{list_inbox_files, read_inbox_file};
use portallan_core::storage::db::{now_unix, AgentAuditRecord, PairedDeviceRecord};
use portallan_core::transfer::{FileSendOutcome, SendItem};
use portallan_core::PortalNode;
use portallan_proto::message::{ReceiveDestination, TransferSource};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, Mutex};

const DEFAULT_WAIT_MS: u64 = 3_000;
const MAX_WAIT_MS: u64 = 30_000;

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

struct LiveTask {
    snapshot: Mutex<TaskSnapshot>,
    started_at: Instant,
    bytes_sent: Arc<AtomicU64>,
    cancel_flag: Arc<AtomicBool>,
    done_notify: tokio::sync::Notify,
}

pub struct McpState {
    pub node: Arc<PortalNode>,
    pub policy: tokio::sync::RwLock<GuardPolicy>,
    tasks: Mutex<HashMap<String, Arc<LiveTask>>>,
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

    fn audit(
        &self,
        client_label: &str,
        tool: &str,
        target: Option<&str>,
        item: Option<&str>,
        decision: &str,
        outcome: &str,
    ) {
        let _ = self.node.db().record_audit(&AgentAuditRecord {
            id: uuid::Uuid::new_v4().to_string(),
            ts_unix: now_unix(),
            client_label: client_label.to_string(),
            tool_name: tool.to_string(),
            target_device: target.map(str::to_string),
            path_or_item: item.map(str::to_string),
            decision: decision.to_string(),
            outcome: outcome.to_string(),
        });
    }

    fn resolve_target(&self, target: Option<&str>) -> Result<PairedDeviceRecord, String> {
        let paired: Vec<PairedDeviceRecord> = self
            .node
            .db()
            .list_paired_devices()
            .map_err(|e| e.to_string())?
            .into_iter()
            .filter(|d| d.agent_send_allowed && !d.revoked)
            .collect();

        match target.map(str::trim).filter(|s| !s.is_empty()) {
            None => {
                if paired.len() == 1 {
                    Ok(paired.into_iter().next().unwrap())
                } else if paired.is_empty() {
                    Err("no paired devices have agent_send_allowed enabled".into())
                } else {
                    let names: Vec<_> = paired.iter().map(|d| d.alias.as_str()).collect();
                    Err(format!(
                        "multiple agent-allowed devices found ({}); please specify target",
                        names.join(", ")
                    ))
                }
            }
            Some(q) => {
                // Priority: exact device_id -> exact case-insensitive alias -> unique substring match.
                if let Some(d) = paired.iter().find(|d| d.device_id.eq_ignore_ascii_case(q)) {
                    return Ok(d.clone());
                }
                let q_lower = q.to_ascii_lowercase();
                if let Some(d) = paired
                    .iter()
                    .find(|d| d.alias.to_ascii_lowercase() == q_lower)
                {
                    return Ok(d.clone());
                }
                let matches: Vec<_> = paired
                    .iter()
                    .filter(|d| d.alias.to_ascii_lowercase().contains(&q_lower))
                    .collect();
                if matches.len() == 1 {
                    Ok(matches[0].clone())
                } else if matches.is_empty() {
                    Err(format!("no agent-allowed paired device matches '{q}'"))
                } else {
                    Err(format!("ambiguous target '{q}' matches multiple devices"))
                }
            }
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
                            "paths": { "type": "array", "items": { "type": "string" } },
                            "target": { "type": "string", "description": "Optional device ID or alias. Can be omitted if exactly one paired device allows agent send." },
                            "destination": { "type": "string", "enum": ["default", "agent_inbox"], "default": "default" },
                            "note": { "type": "string" },
                            "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "default": 3000 }
                        }
                    }
                },
                {
                    "name": "send_text",
                    "description": "Send short UTF-8 text or a link to a paired device.",
                    "inputSchema": {
                        "type": "object",
                        "required": ["text"],
                        "properties": {
                            "text": { "type": "string" },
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
        match name {
            "list_paired_devices" => {
                let devices = self
                    .node
                    .db()
                    .list_paired_devices()
                    .map_err(|e| e.to_string())?;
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
                self.audit(client_label, name, None, None, "allow_read", "ok");
                Ok(json!({ "devices": list }))
            }
            "send_file" => {
                self.handle_send_file(args, progress_token, progress_tx, client_label)
                    .await
            }
            "send_text" => {
                let text = args
                    .get("text")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'text'".to_string())?
                    .to_string();
                let target_arg = args.get("target").and_then(|v| v.as_str());
                let as_clipboard = args
                    .get("as_clipboard")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let peer = self.resolve_target(target_arg)?;
                let res = self
                    .node
                    .send_text(&peer.device_id, text, as_clipboard, TransferSource::Mcp)
                    .await;
                match res {
                    Ok(ack) => {
                        self.audit(
                            client_label,
                            name,
                            Some(&peer.alias),
                            Some("text"),
                            "allow",
                            "completed",
                        );
                        Ok(json!({
                            "status": "completed",
                            "target_device_id": peer.device_id,
                            "target_alias": peer.alias,
                            "msg_id": ack.msg_id,
                            "accepted": ack.accepted,
                        }))
                    }
                    Err(e) => {
                        self.audit(
                            client_label,
                            name,
                            Some(&peer.alias),
                            Some("text"),
                            "allow",
                            &format!("error: {e}"),
                        );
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
                let mut snap = task.snapshot.lock().await.clone();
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
                task.cancel_flag.store(true, Ordering::SeqCst);
                self.audit(client_label, name, None, Some(tid), "allow", "cancelled");
                Ok(json!({ "task_id": tid, "cancelling": true }))
            }
            "list_agent_inbox" => {
                let inbox = self.node.storage().agent_inbox_path();
                let entries = list_inbox_files(&inbox).map_err(|e| e.to_string())?;
                self.audit(client_label, name, None, Some("agent-inbox"), "allow_inbox", "ok");
                Ok(json!({ "files": entries }))
            }
            "read_agent_inbox_file" => {
                let rel = args
                    .get("rel_path")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "missing 'rel_path'".to_string())?;
                let max_bytes = args
                    .get("max_bytes")
                    .and_then(|v| v.as_u64())
                    .map(|n| n as usize);
                let inbox = self.node.storage().agent_inbox_path();
                match read_inbox_file(&inbox, rel, max_bytes) {
                    Ok(res) => {
                        self.audit(client_label, name, None, Some(rel), "allow_inbox", "ok");
                        serde_json::to_value(res).map_err(|e| e.to_string())
                    }
                    Err(e) => {
                        self.audit(
                            client_label,
                            name,
                            None,
                            Some(rel),
                            "deny_inbox",
                            &e.to_string(),
                        );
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
    ) -> Result<Value, String> {
        let raw_paths = args
            .get("paths")
            .and_then(|v| v.as_array())
            .ok_or_else(|| "missing 'paths' array".to_string())?;
        if raw_paths.is_empty() {
            return Err("'paths' must not be empty".into());
        }
        let target_arg = args.get("target").and_then(|v| v.as_str());
        let peer = self.resolve_target(target_arg)?;

        let dest_str = args
            .get("destination")
            .and_then(|v| v.as_str())
            .unwrap_or("default");
        let destination = if dest_str == "agent_inbox" {
            ReceiveDestination::AgentInbox
        } else {
            ReceiveDestination::Default
        };
        let note = args.get("note").and_then(|v| v.as_str()).map(str::to_string);
        let wait_ms = args
            .get("wait_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_WAIT_MS)
            .min(MAX_WAIT_MS);

        // Verify ALL requested files via canonicalize + hard blacklist + TOCTOU open handle FIRST.
        let policy = self.policy.read().await.clone();
        let mut send_items = Vec::new();
        let mut total_bytes = 0u64;
        for (idx, rv) in raw_paths.iter().enumerate() {
            let p_str = rv
                .as_str()
                .ok_or_else(|| "each entry in 'paths' must be a string".to_string())?;
            let path = PathBuf::from(p_str);
            match open_and_verify_send_file(&path, &policy, &peer.alias, dest_str).await {
                Ok(decision) => {
                    let fname = decision
                        .canonical_path
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_else(|| format!("file_{}", idx + 1));
                    total_bytes = total_bytes.saturating_add(decision.size_bytes);
                    self.audit(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&decision.canonical_path.display().to_string()),
                        decision.decision_label,
                        "approved",
                    );
                    let item = SendItem::from_open_file((idx + 1) as u32, decision.file, fname)
                        .map_err(|e| e.to_string())?;
                    send_items.push(item);
                }
                Err(GuardError::BlockedSensitivePath { rule, path }) => {
                    self.audit(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&path),
                        "deny_blacklist",
                        &rule,
                    );
                    return Err(format!("blocked_sensitive_path ({rule}): {path}"));
                }
                Err(GuardError::DeniedByUser(p)) => {
                    self.audit(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(&p),
                        "deny_user",
                        "rejected",
                    );
                    return Err(format!("denied_by_user: {p}"));
                }
                Err(e) => {
                    self.audit(
                        client_label,
                        "send_file",
                        Some(&peer.alias),
                        Some(p_str),
                        "deny_error",
                        &e.to_string(),
                    );
                    return Err(e.to_string());
                }
            }
        }

        if !self.node.is_peer_online(&peer.device_id).await {
            return Err(format!("peer '{}' ({}) is offline", peer.alias, peer.device_id));
        }

        let task_id = uuid::Uuid::new_v4().to_string();
        let file_count = send_items.len();
        let bytes_atomic = Arc::new(AtomicU64::new(0));
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let live = Arc::new(LiveTask {
            snapshot: Mutex::new(TaskSnapshot {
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
            }),
            started_at: Instant::now(),
            bytes_sent: bytes_atomic.clone(),
            cancel_flag: cancel_flag.clone(),
            done_notify: tokio::sync::Notify::new(),
        });
        self.tasks.lock().await.insert(task_id.clone(), live.clone());

        // Per-file progress aggregation across pipelined streams.
        let per_file = Arc::new(std::sync::Mutex::new(HashMap::<u32, u64>::new()));
        let bytes_agg = bytes_atomic.clone();
        let pcb = Arc::new(move |fid: u32, sent: u64| {
            let mut m = per_file.lock().unwrap();
            m.insert(fid, sent);
            let sum: u64 = m.values().sum();
            bytes_agg.store(sum, Ordering::Relaxed);
        });

        let node = self.node.clone();
        let peer_id = peer.device_id.clone();
        let tid_bg = task_id.clone();
        let live_bg = live.clone();
        let cflag_bg = cancel_flag.clone();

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
            let mut snap = live_bg.snapshot.lock().await;
            snap.bytes_sent = live_bg.bytes_sent.load(Ordering::Relaxed);
            let elapsed = live_bg.started_at.elapsed().as_secs_f64().max(0.001);
            snap.speed_bps = (snap.bytes_sent as f64 / elapsed) as u64;
            match res {
                Ok(batch) => {
                    let any_failed = batch
                        .outcomes
                        .iter()
                        .any(|o| !matches!(o, FileSendOutcome::Completed { .. } | FileSendOutcome::SkippedDuplicate { .. }));
                    if !any_failed {
                        snap.status = "completed".into();
                    } else if batch
                        .outcomes
                        .iter()
                        .any(|o| matches!(o, FileSendOutcome::Cancelled { .. }))
                    {
                        snap.status = "cancelled".into();
                        snap.error = Some(format!("{:?}", batch.outcomes));
                    } else {
                        snap.status = "failed".into();
                        snap.error = Some(format!("{:?}", batch.outcomes));
                    }
                }
                Err(e) => {
                    snap.status = "failed".into();
                    snap.error = Some(e.to_string());
                }
            }
            drop(snap);
            live_bg.done_notify.notify_waiters();
        });

        // Short wait (`wait_ms`) with periodic MCP progress notifications.
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        loop {
            let cur_status = live.snapshot.lock().await.status.clone();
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
            let _ = tokio::time::timeout(remaining, live.done_notify.notified()).await;
        }

        let mut snap = live.snapshot.lock().await.clone();
        if snap.status == "in_progress" {
            snap.bytes_sent = live.bytes_sent.load(Ordering::Relaxed);
            let elapsed = live.started_at.elapsed().as_secs_f64().max(0.001);
            snap.speed_bps = (snap.bytes_sent as f64 / elapsed) as u64;
        }
        serde_json::to_value(snap).map_err(|e| e.to_string())
    }
}
