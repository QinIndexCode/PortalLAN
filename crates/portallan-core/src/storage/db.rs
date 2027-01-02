use portallan_proto::message::{DeviceKind, ReceiveDestination, RemoteScope, TransferSource};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceivePolicy {
    Ask,
    Auto,
    Reject,
}

impl ReceivePolicy {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Auto => "auto",
            Self::Reject => "reject",
        }
    }

    fn from_str(s: &str) -> Self {
        match s {
            "auto" => Self::Auto,
            "reject" => Self::Reject,
            "ask" => Self::Ask,
            unknown => {
                // Fail closed to Ask on corrupted/unknown DB values rather than silently auto-accepting.
                tracing::warn!("unknown receive_policy value {unknown:?}; failing closed to ask");
                Self::Ask
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDeviceRecord {
    pub device_id: String,
    pub static_pk: [u8; 32],
    pub alias: String,
    pub device_kind: DeviceKind,
    pub last_addr: Option<String>,
    pub last_seen_unix: i64,
    pub receive_policy: ReceivePolicy,
    pub agent_send_allowed: bool,
    pub revoked: bool,
    pub paired_at_unix: i64,
    pub remote_control_allowed: bool,
    /// Known scopes only; unknown/corrupt DB tokens are dropped fail-closed on read.
    pub remote_control_scopes: Vec<RemoteScope>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingTransferRecord {
    pub id: String,
    pub peer_device_id: String,
    pub local_path: String,
    pub rel_path: String,
    pub destination: ReceiveDestination,
    pub source: TransferSource,
    pub created_at_unix: i64,
    pub expires_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferHistoryRecord {
    pub id: String,
    pub batch_id: String,
    pub peer_device_id: String,
    pub direction: String,
    pub rel_path: String,
    pub final_path: Option<String>,
    pub size_bytes: u64,
    pub blake3_hex: Option<String>,
    pub source: TransferSource,
    pub destination: ReceiveDestination,
    pub status: String,
    pub error: Option<String>,
    pub created_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentAuditRecord {
    pub id: String,
    pub ts_unix: i64,
    pub client_label: String,
    pub tool_name: String,
    pub target_device: Option<String>,
    pub path_or_item: Option<String>,
    pub decision: String,
    pub outcome: String,
}

#[derive(Clone)]
pub struct StateDb {
    conn: Arc<Mutex<Connection>>,
}

impl StateDb {
    pub fn open(path: &Path) -> Result<Self, rusqlite::Error> {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self, rusqlite::Error> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute_batch(
            "
            PRAGMA busy_timeout = 5000;
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS paired_devices (
                device_id TEXT PRIMARY KEY,
                static_pk BLOB NOT NULL,
                alias TEXT NOT NULL,
                device_kind TEXT NOT NULL,
                last_addr TEXT,
                last_seen_unix INTEGER NOT NULL,
                receive_policy TEXT NOT NULL DEFAULT 'auto',
                agent_send_allowed INTEGER NOT NULL DEFAULT 0,
                revoked INTEGER NOT NULL DEFAULT 0,
                paired_at_unix INTEGER NOT NULL,
                remote_control_allowed INTEGER NOT NULL DEFAULT 0,
                remote_control_scopes TEXT NOT NULL DEFAULT ''
            );
            CREATE TABLE IF NOT EXISTS transfer_history (
                id TEXT PRIMARY KEY,
                batch_id TEXT NOT NULL,
                peer_device_id TEXT NOT NULL,
                direction TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                final_path TEXT,
                size_bytes INTEGER NOT NULL,
                blake3_hex TEXT,
                source TEXT NOT NULL,
                destination TEXT NOT NULL,
                status TEXT NOT NULL,
                error TEXT,
                created_at_unix INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_queue (
                id TEXT PRIMARY KEY,
                peer_device_id TEXT NOT NULL,
                local_path TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                destination TEXT NOT NULL,
                source TEXT NOT NULL,
                created_at_unix INTEGER NOT NULL,
                expires_at_unix INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS received_dedup (
                destination TEXT NOT NULL,
                blake3_hex TEXT NOT NULL,
                final_path TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                created_at_unix INTEGER NOT NULL,
                PRIMARY KEY (destination, blake3_hex)
            );
            CREATE TABLE IF NOT EXISTS agent_audit_log (
                id TEXT PRIMARY KEY,
                ts_unix INTEGER NOT NULL,
                client_label TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                target_device TEXT,
                path_or_item TEXT,
                decision TEXT NOT NULL,
                outcome TEXT NOT NULL
            );
            ",
        )?;
        // Idempotent migrations for databases created before remote control existed.
        ensure_column(
            &conn,
            "paired_devices",
            "remote_control_allowed",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        ensure_column(
            &conn,
            "paired_devices",
            "remote_control_scopes",
            "TEXT NOT NULL DEFAULT ''",
        )?;
        Ok(())
    }

    /// Clears every paired device's remote-control permission (emergency stop / fail-safe).
    /// Returns the number of rows that changed.
    pub fn clear_all_remote_control(&self) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices
             SET remote_control_allowed = 0, remote_control_scopes = ''
             WHERE remote_control_allowed != 0 OR remote_control_scopes != ''",
            [],
        )
    }

    /// Persists the remote-control policy for a paired device. Unknown scopes are never stored.
    pub fn set_remote_control_policy(
        &self,
        device_id: &str,
        allowed: bool,
        scopes: &[RemoteScope],
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let canonical = encode_remote_scopes(scopes);
        conn.execute(
            "UPDATE paired_devices
             SET remote_control_allowed = ?2, remote_control_scopes = ?3
             WHERE device_id = ?1",
            params![device_id, allowed as i64, canonical],
        )?;
        Ok(())
    }

    pub fn upsert_paired_device(&self, rec: &PairedDeviceRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let kind = serde_json::to_string(&rec.device_kind).unwrap_or_else(|_| "\"other\"".into());
        conn.execute(
            "INSERT INTO paired_devices (
                device_id, static_pk, alias, device_kind, last_addr, last_seen_unix,
                receive_policy, agent_send_allowed, revoked, paired_at_unix,
                remote_control_allowed, remote_control_scopes
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
            ON CONFLICT(device_id) DO UPDATE SET
                static_pk = excluded.static_pk,
                alias = excluded.alias,
                device_kind = excluded.device_kind,
                last_addr = COALESCE(excluded.last_addr, paired_devices.last_addr),
                last_seen_unix = excluded.last_seen_unix,
                receive_policy = CASE WHEN paired_devices.revoked = 1 THEN excluded.receive_policy ELSE paired_devices.receive_policy END,
                agent_send_allowed = CASE WHEN paired_devices.revoked = 1 THEN excluded.agent_send_allowed ELSE paired_devices.agent_send_allowed END,
                remote_control_allowed = CASE WHEN paired_devices.revoked = 1 THEN excluded.remote_control_allowed ELSE paired_devices.remote_control_allowed END,
                remote_control_scopes = CASE WHEN paired_devices.revoked = 1 THEN excluded.remote_control_scopes ELSE paired_devices.remote_control_scopes END,
                revoked = excluded.revoked",
            params![
                rec.device_id,
                rec.static_pk.as_slice(),
                rec.alias,
                kind.trim_matches('"'),
                rec.last_addr,
                rec.last_seen_unix,
                rec.receive_policy.as_str(),
                rec.agent_send_allowed as i64,
                rec.revoked as i64,
                rec.paired_at_unix,
                rec.remote_control_allowed as i64,
                encode_remote_scopes(&rec.remote_control_scopes),
            ],
        )?;
        Ok(())
    }

    pub fn get_paired_device(
        &self,
        device_id: &str,
    ) -> Result<Option<PairedDeviceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT device_id, static_pk, alias, device_kind, last_addr, last_seen_unix,
                    receive_policy, agent_send_allowed, revoked, paired_at_unix,
                    remote_control_allowed, remote_control_scopes
             FROM paired_devices WHERE device_id = ?1",
            params![device_id],
            row_to_paired_device,
        )
        .optional()
    }

    pub fn list_paired_devices(&self) -> Result<Vec<PairedDeviceRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT device_id, static_pk, alias, device_kind, last_addr, last_seen_unix,
                    receive_policy, agent_send_allowed, revoked, paired_at_unix,
                    remote_control_allowed, remote_control_scopes
             FROM paired_devices WHERE revoked = 0 ORDER BY last_seen_unix DESC",
        )?;
        let rows = stmt.query_map([], row_to_paired_device)?;
        rows.collect()
    }

    pub fn update_last_addr(
        &self,
        device_id: &str,
        addr: &str,
        seen_unix: i64,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET last_addr = ?2, last_seen_unix = ?3 WHERE device_id = ?1",
            params![device_id, addr, seen_unix],
        )?;
        Ok(())
    }

    pub fn update_last_seen(&self, device_id: &str, seen_unix: i64) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET last_seen_unix = ?2 WHERE device_id = ?1",
            params![device_id, seen_unix],
        )?;
        Ok(())
    }

    pub fn set_revoked(&self, device_id: &str, revoked: bool) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET revoked = ?2 WHERE device_id = ?1",
            params![device_id, revoked as i64],
        )?;
        Ok(())
    }

    pub fn set_agent_send_allowed(
        &self,
        device_id: &str,
        allowed: bool,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET agent_send_allowed = ?2 WHERE device_id = ?1",
            params![device_id, allowed as i64],
        )?;
        Ok(())
    }

    pub fn set_device_alias(
        &self,
        device_id: &str,
        alias: &str,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET alias = ?2 WHERE device_id = ?1",
            params![device_id, alias],
        )?;
        Ok(())
    }

    pub fn set_receive_policy(
        &self,
        device_id: &str,
        policy: ReceivePolicy,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE paired_devices SET receive_policy = ?2 WHERE device_id = ?1",
            params![device_id, policy.as_str()],
        )?;
        Ok(())
    }

    pub fn list_history(&self, limit: usize) -> Result<Vec<TransferHistoryRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, batch_id, peer_device_id, direction, rel_path, final_path, size_bytes,
                    blake3_hex, source, destination, status, error, created_at_unix
             FROM transfer_history ORDER BY created_at_unix DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let src_s: String = r.get(8)?;
            let dest_s: String = r.get(9)?;
            Ok(TransferHistoryRecord {
                id: r.get(0)?,
                batch_id: r.get(1)?,
                peer_device_id: r.get(2)?,
                direction: r.get(3)?,
                rel_path: r.get(4)?,
                final_path: r.get(5)?,
                size_bytes: r.get::<_, i64>(6)? as u64,
                blake3_hex: r.get(7)?,
                source: if src_s == "mcp" {
                    TransferSource::Mcp
                } else {
                    TransferSource::User
                },
                destination: if dest_s == "agent_inbox" {
                    ReceiveDestination::AgentInbox
                } else {
                    ReceiveDestination::Default
                },
                status: r.get(10)?,
                error: r.get(11)?,
                created_at_unix: r.get(12)?,
            })
        })?;
        rows.collect()
    }

    pub fn clear_history(&self) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM transfer_history", [])
    }

    pub fn delete_history_item(&self, id: &str) -> Result<Option<String>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let path: Option<String> = conn
            .query_row(
                "SELECT final_path FROM transfer_history WHERE id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        conn.execute("DELETE FROM transfer_history WHERE id = ?1", params![id])?;
        Ok(path)
    }

    pub fn record_audit(&self, rec: &AgentAuditRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO agent_audit_log (
                id, ts_unix, client_label, tool_name, target_device, path_or_item, decision, outcome
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rec.id,
                rec.ts_unix,
                rec.client_label,
                rec.tool_name,
                rec.target_device,
                rec.path_or_item,
                rec.decision,
                rec.outcome,
            ],
        )?;
        Ok(())
    }

    pub fn list_audit_logs(&self, limit: usize) -> Result<Vec<AgentAuditRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, ts_unix, client_label, tool_name, target_device, path_or_item, decision, outcome
             FROM agent_audit_log ORDER BY ts_unix DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            Ok(AgentAuditRecord {
                id: r.get(0)?,
                ts_unix: r.get(1)?,
                client_label: r.get(2)?,
                tool_name: r.get(3)?,
                target_device: r.get(4)?,
                path_or_item: r.get(5)?,
                decision: r.get(6)?,
                outcome: r.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub fn enqueue_pending(&self, rec: &PendingTransferRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let dest = match rec.destination {
            ReceiveDestination::Default => "default",
            ReceiveDestination::AgentInbox => "agent_inbox",
        };
        let src = match rec.source {
            TransferSource::User => "user",
            TransferSource::Mcp => "mcp",
        };
        conn.execute(
            "INSERT INTO pending_queue (
                id, peer_device_id, local_path, rel_path, destination, source, created_at_unix, expires_at_unix
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rec.id,
                rec.peer_device_id,
                rec.local_path,
                rec.rel_path,
                dest,
                src,
                rec.created_at_unix,
                rec.expires_at_unix,
            ],
        )?;
        Ok(())
    }

    pub fn peek_active_pending_for_peer(
        &self,
        peer_device_id: &str,
        now_ts: i64,
    ) -> Result<Vec<PendingTransferRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM pending_queue WHERE expires_at_unix <= ?1",
            params![now_ts],
        )?;
        let mut stmt = conn.prepare(
            "SELECT id, peer_device_id, local_path, rel_path, destination, source, created_at_unix, expires_at_unix
             FROM pending_queue
             WHERE peer_device_id = ?1 AND expires_at_unix > ?2
             ORDER BY created_at_unix ASC",
        )?;
        let items: Vec<PendingTransferRecord> = stmt
            .query_map(params![peer_device_id, now_ts], |r| {
                let dest_s: String = r.get(4)?;
                let src_s: String = r.get(5)?;
                Ok(PendingTransferRecord {
                    id: r.get(0)?,
                    peer_device_id: r.get(1)?,
                    local_path: r.get(2)?,
                    rel_path: r.get(3)?,
                    destination: if dest_s == "agent_inbox" {
                        ReceiveDestination::AgentInbox
                    } else {
                        ReceiveDestination::Default
                    },
                    source: if src_s == "mcp" {
                        TransferSource::Mcp
                    } else {
                        TransferSource::User
                    },
                    created_at_unix: r.get(6)?,
                    expires_at_unix: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(items)
    }

    pub fn delete_pending_ids(&self, ids: &[String]) -> Result<usize, rusqlite::Error> {
        if ids.is_empty() {
            return Ok(0);
        }
        let conn = self.conn.lock().unwrap();
        let mut removed = 0usize;
        let mut stmt = conn.prepare("DELETE FROM pending_queue WHERE id = ?1")?;
        for id in ids {
            removed += stmt.execute(params![id])?;
        }
        Ok(removed)
    }

    pub fn take_active_pending_for_peer(
        &self,
        peer_device_id: &str,
        now_ts: i64,
    ) -> Result<Vec<PendingTransferRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        // Prune expired items first.
        conn.execute(
            "DELETE FROM pending_queue WHERE expires_at_unix <= ?1",
            params![now_ts],
        )?;
        let mut stmt = conn.prepare(
            "SELECT id, peer_device_id, local_path, rel_path, destination, source, created_at_unix, expires_at_unix
             FROM pending_queue WHERE peer_device_id = ?1 AND expires_at_unix > ?2
             ORDER BY created_at_unix ASC",
        )?;
        let items: Vec<PendingTransferRecord> = stmt
            .query_map(params![peer_device_id, now_ts], |r| {
                let dest_s: String = r.get(4)?;
                let src_s: String = r.get(5)?;
                Ok(PendingTransferRecord {
                    id: r.get(0)?,
                    peer_device_id: r.get(1)?,
                    local_path: r.get(2)?,
                    rel_path: r.get(3)?,
                    destination: if dest_s == "agent_inbox" {
                        ReceiveDestination::AgentInbox
                    } else {
                        ReceiveDestination::Default
                    },
                    source: if src_s == "mcp" {
                        TransferSource::Mcp
                    } else {
                        TransferSource::User
                    },
                    created_at_unix: r.get(6)?,
                    expires_at_unix: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        conn.execute(
            "DELETE FROM pending_queue WHERE peer_device_id = ?1",
            params![peer_device_id],
        )?;
        Ok(items)
    }

    pub fn prune_expired_pending(&self, now_ts: i64) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM pending_queue WHERE expires_at_unix <= ?1",
            params![now_ts],
        )
    }

    pub fn list_pending(&self, now_ts: i64) -> Result<Vec<PendingTransferRecord>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, peer_device_id, local_path, rel_path, destination, source, created_at_unix, expires_at_unix
             FROM pending_queue WHERE expires_at_unix > ?1 ORDER BY created_at_unix ASC",
        )?;
        let rows = stmt.query_map(params![now_ts], |r| {
            let dest_s: String = r.get(4)?;
            let src_s: String = r.get(5)?;
            Ok(PendingTransferRecord {
                id: r.get(0)?,
                peer_device_id: r.get(1)?,
                local_path: r.get(2)?,
                rel_path: r.get(3)?,
                destination: if dest_s == "agent_inbox" {
                    ReceiveDestination::AgentInbox
                } else {
                    ReceiveDestination::Default
                },
                source: if src_s == "mcp" {
                    TransferSource::Mcp
                } else {
                    TransferSource::User
                },
                created_at_unix: r.get(6)?,
                expires_at_unix: r.get(7)?,
            })
        })?;
        rows.collect()
    }

    pub fn record_history(&self, rec: &TransferHistoryRecord) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let dest = match rec.destination {
            ReceiveDestination::Default => "default",
            ReceiveDestination::AgentInbox => "agent_inbox",
        };
        let src = match rec.source {
            TransferSource::User => "user",
            TransferSource::Mcp => "mcp",
        };
        conn.execute(
            "INSERT INTO transfer_history (
                id, batch_id, peer_device_id, direction, rel_path, final_path, size_bytes,
                blake3_hex, source, destination, status, error, created_at_unix
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                rec.id,
                rec.batch_id,
                rec.peer_device_id,
                rec.direction,
                rec.rel_path,
                rec.final_path,
                rec.size_bytes as i64,
                rec.blake3_hex,
                src,
                dest,
                rec.status,
                rec.error,
                rec.created_at_unix,
            ],
        )?;
        Ok(())
    }

    pub fn prune_history_older_than(&self, cutoff_unix: i64) -> Result<usize, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM transfer_history WHERE created_at_unix < ?1",
            params![cutoff_unix],
        )
    }

    pub fn record_dedup(
        &self,
        destination: ReceiveDestination,
        blake3_hex: &str,
        final_path: &str,
        size_bytes: u64,
    ) -> Result<(), rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let dest = match destination {
            ReceiveDestination::Default => "default",
            ReceiveDestination::AgentInbox => "agent_inbox",
        };
        conn.execute(
            "INSERT OR REPLACE INTO received_dedup (destination, blake3_hex, final_path, size_bytes, created_at_unix)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![dest, blake3_hex, final_path, size_bytes as i64, now_unix()],
        )?;
        Ok(())
    }

    pub fn load_dedup_entries(&self) -> Result<Vec<(ReceiveDestination, String)>, rusqlite::Error> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT destination, blake3_hex FROM received_dedup")?;
        let rows = stmt.query_map([], |r| {
            let d: String = r.get(0)?;
            let h: String = r.get(1)?;
            let dest = if d == "agent_inbox" {
                ReceiveDestination::AgentInbox
            } else {
                ReceiveDestination::Default
            };
            Ok((dest, h))
        })?;
        rows.collect()
    }
}

fn row_to_paired_device(r: &rusqlite::Row<'_>) -> rusqlite::Result<PairedDeviceRecord> {
    let pk_vec: Vec<u8> = r.get(1)?;
    let static_pk: [u8; 32] = pk_vec.try_into().map_err(|v: Vec<u8>| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Blob,
            Box::new(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("corrupt static_pk length: expected 32, got {}", v.len()),
            )),
        )
    })?;
    let kind_s: String = r.get(3)?;
    let device_kind = match kind_s.as_str() {
        "windows" => DeviceKind::Windows,
        "android" => DeviceKind::Android,
        "linux" => DeviceKind::Linux,
        "mac_os" => DeviceKind::MacOs,
        _ => DeviceKind::Other,
    };
    let pol_s: String = r.get(6)?;
    let scopes_raw: String = r.get(11)?;
    Ok(PairedDeviceRecord {
        device_id: r.get(0)?,
        static_pk,
        alias: r.get(2)?,
        device_kind,
        last_addr: r.get(4)?,
        last_seen_unix: r.get(5)?,
        receive_policy: ReceivePolicy::from_str(&pol_s),
        agent_send_allowed: r.get::<_, i64>(7)? != 0,
        revoked: r.get::<_, i64>(8)? != 0,
        paired_at_unix: r.get(9)?,
        remote_control_allowed: r.get::<_, i64>(10)? != 0,
        remote_control_scopes: decode_remote_scopes(&scopes_raw),
    })
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl: &str,
) -> Result<(), rusqlite::Error> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let names: Vec<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    if !names.iter().any(|n| n == column) {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {ddl};"))?;
    }
    Ok(())
}

/// Canonicalizes scopes into known, de-duplicated comma-separated tokens.
fn encode_remote_scopes(scopes: &[RemoteScope]) -> String {
    RemoteScope::all()
        .into_iter()
        .filter(|s| scopes.contains(s))
        .map(RemoteScope::as_str)
        .collect::<Vec<_>>()
        .join(",")
}

/// Parses persisted scopes fail-closed: unknown tokens are ignored.
fn decode_remote_scopes(raw: &str) -> Vec<RemoteScope> {
    let parsed: Vec<RemoteScope> = raw
        .split(',')
        .filter_map(RemoteScope::parse_strict)
        .collect();
    RemoteScope::all()
        .into_iter()
        .filter(|s| parsed.contains(s))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy_db(path: &Path) {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE paired_devices (
                device_id TEXT PRIMARY KEY,
                static_pk BLOB NOT NULL,
                alias TEXT NOT NULL,
                device_kind TEXT NOT NULL,
                last_addr TEXT,
                last_seen_unix INTEGER NOT NULL,
                receive_policy TEXT NOT NULL DEFAULT 'auto',
                agent_send_allowed INTEGER NOT NULL DEFAULT 0,
                revoked INTEGER NOT NULL DEFAULT 0,
                paired_at_unix INTEGER NOT NULL
            );
            INSERT INTO paired_devices VALUES ('dev1', zeroblob(32), 'old', 'windows', NULL, 1, 'auto', 1, 0, 1);",
        )
        .unwrap();
    }

    #[test]
    fn migration_defaults_remote_control_off_and_unknown_scopes_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        legacy_db(&path);
        let db = StateDb::open(&path).unwrap();
        let rec = db.get_paired_device("dev1").unwrap().unwrap();
        assert!(!rec.remote_control_allowed);
        assert!(rec.remote_control_scopes.is_empty());

        // Corrupt scope tokens and unknown text must be dropped; known scopes survive.
        {
            let conn = db.conn.lock().unwrap();
            conn.execute(
                "UPDATE paired_devices SET remote_control_scopes = 'media,shell,bogus,power,media' WHERE device_id = 'dev1'",
                [],
            )
            .unwrap();
        }
        let rec = db.get_paired_device("dev1").unwrap().unwrap();
        assert_eq!(
            rec.remote_control_scopes,
            vec![RemoteScope::Media, RemoteScope::Power]
        );

        db.set_remote_control_policy(
            "dev1",
            true,
            &[RemoteScope::Pointer, RemoteScope::Media, RemoteScope::Media],
        )
        .unwrap();
        let rec = db.get_paired_device("dev1").unwrap().unwrap();
        assert!(rec.remote_control_allowed);
        assert_eq!(
            rec.remote_control_scopes,
            vec![RemoteScope::Media, RemoteScope::Pointer]
        );
        let listed = db.list_paired_devices().unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].remote_control_allowed);

        let changed = db.clear_all_remote_control().unwrap();
        assert_eq!(changed, 1);
        let rec = db.get_paired_device("dev1").unwrap().unwrap();
        assert!(!rec.remote_control_allowed);
        assert!(rec.remote_control_scopes.is_empty());
        assert_eq!(db.clear_all_remote_control().unwrap(), 0);
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        legacy_db(&path);
        let _db = StateDb::open(&path).unwrap();
        drop(_db);
        let db = StateDb::open(&path).unwrap();
        let rec = db.get_paired_device("dev1").unwrap().unwrap();
        assert!(!rec.remote_control_allowed);
    }
}
