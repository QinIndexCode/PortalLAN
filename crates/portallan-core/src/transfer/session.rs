use super::rate::{SessionRateControl, SpeedLimitSource};
use super::record_io::{spawn_record_io, SessionWriter};
use super::{BatchSendResult, FileSendOutcome, SendItem, SendSource};
use crate::error::CoreError;
use crate::remote::{
    audit_remote_event, caps_support_scope, check_remote_authorization, scope_supported_by_caps,
    PointerOutbox, RemoteControlContext, REMOTE_POINTER_FRAME_INTERVAL,
};
use crate::storage::{
    db::{ReceivePolicy, StateDb, TransferHistoryRecord},
    FileOpenSpec, FileSink, ReceiveStorage, SpaceRequest, StorageError, VolumeSpaceLedger,
};
use portallan_crypto::hash::StreamHasher;
use portallan_crypto::identity::to_hex;
use portallan_crypto::noise::NoiseTransport;
use portallan_proto::frame::{
    decode_chunk_done, decode_data_slice, decode_stream_eof, encode_chunk_done, encode_data_slice,
    encode_stream_eof, Frame, FrameType, FLAG_AGENT_INBOX, FLAG_SOURCE_MCP, FLAG_UNKNOWN_SIZE,
};
use portallan_proto::message::{
    bitmap_get, decode_cbor, encode_cbor, CancelReason, ChunkAckMsg, DeviceKind, FileAcceptMsg,
    FileDoneMsg, FileOpenMsg, FileTransferError, HelloMsg, ReceiveDestination, RejectReason,
    RemoteAckMsg, RemoteCmdMsg, RemoteCommand, RemoteControlCaps, RemoteErrorCode, RemoteGrantMsg,
    RemotePointerMsg, RemoteScope, SpeedLimitMode, SpeedLimitScope, SpeedLimitUpdateMsg,
    StreamCancelMsg, TextAckMsg, TextMsg, TransferAnswerMsg, TransferOfferMsg, TransferSource,
};
use portallan_proto::sanitize::{is_reserved_agent_inbox_segment, sanitize_relative_path};
use portallan_proto::{
    CHUNK_SIZE, MAX_FRAME_PAYLOAD_LEN, MAX_INFLIGHT_CHUNK_WINDOW, MAX_INFLIGHT_STREAMS,
    MAX_SAFE_FILE_SIZE_BYTES, PROTO_VERSION, SLICE_SIZE, UNKNOWN_SIZE_RECHECK_INTERVAL_BYTES,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify, Semaphore};
use tokio::task::JoinSet;

const FILE_ACCEPT_TIMEOUT: Duration = Duration::from_secs(30);
const CHUNK_ACK_TIMEOUT: Duration = Duration::from_secs(60);
const FILE_DONE_TIMEOUT: Duration = Duration::from_secs(120);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25);
const HEARTBEAT_DEAD_TIMEOUT: Duration = Duration::from_secs(75);
const CANCELLED_STREAM_TTL: Duration = Duration::from_secs(60);
const CANCELLED_STREAM_CAP: usize = 1024;
const MAX_CONCURRENT_FINALIZES: usize = 4;
const MAX_CONTROL_DETAIL_CHARS: usize = 512;
const ACCEPTED_BATCHES_CAP: usize = 256;
/// Sliding sender window cap; matches receiver `MAX_INFLIGHT_CHUNK_WINDOW / CHUNK_SIZE`.
const MAX_SEND_CHUNK_WINDOW: usize = (MAX_INFLIGHT_CHUNK_WINDOW / CHUNK_SIZE as u64) as usize;
const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(80);
const PROGRESS_MIN_BYTES: u64 = 256 * 1024;
/// Auto mode probes transport RTT via Ping/Pong every ~1s while a transfer is active.
const AUTO_RTT_PROBE_INTERVAL: Duration = Duration::from_secs(1);
/// Activity window after which idle sessions stop sending Auto RTT probes.
const AUTO_RTT_ACTIVE_WINDOW: Duration = Duration::from_secs(3);
/// Drop an unanswered RTT probe after this timeout so probing can resume.
const AUTO_RTT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_CMD_RATE_LIMIT_PER_SEC: u32 = 20;
const REMOTE_POINTER_RATE_LIMIT_PER_SEC: u32 = 120;
const REMOTE_CMD_ACK_TIMEOUT: Duration = Duration::from_secs(5);
const REMOTE_ACK_QUEUE_TIMEOUT: Duration = Duration::from_millis(200);
const REMOTE_GRANT_QUEUE_TIMEOUT: Duration = Duration::from_millis(500);
const REMOTE_DENIED_AUDIT_INTERVAL: Duration = Duration::from_secs(1);
const REMOTE_POINTER_ACTIVITY_EVENT_INTERVAL: Duration = Duration::from_millis(500);

struct RemoteRateWindow {
    window_start: Instant,
    cmds: u32,
    pointers: u32,
}

impl RemoteRateWindow {
    fn new(now: Instant) -> Self {
        Self {
            window_start: now,
            cmds: 0,
            pointers: 0,
        }
    }

    fn maybe_reset(&mut self, now: Instant) {
        if now.duration_since(self.window_start) >= Duration::from_secs(1) {
            self.window_start = now;
            self.cmds = 0;
            self.pointers = 0;
        }
    }

    fn allow_cmd(&mut self, now: Instant) -> bool {
        self.maybe_reset(now);
        if self.cmds >= REMOTE_CMD_RATE_LIMIT_PER_SEC {
            false
        } else {
            self.cmds += 1;
            true
        }
    }

    fn allow_pointer(&mut self, now: Instant) -> bool {
        self.maybe_reset(now);
        if self.pointers >= REMOTE_POINTER_RATE_LIMIT_PER_SEC {
            false
        } else {
            self.pointers += 1;
            true
        }
    }
}

struct AcceptedBatches {
    set: HashSet<String>,
    order: VecDeque<String>,
    cap: usize,
}

impl AcceptedBatches {
    fn new(cap: usize) -> Self {
        Self {
            set: HashSet::new(),
            order: VecDeque::new(),
            cap,
        }
    }

    fn insert(&mut self, batch_id: String) {
        if self.set.contains(&batch_id) {
            return;
        }
        if self.order.len() >= self.cap {
            if let Some(evicted) = self.order.pop_front() {
                self.set.remove(&evicted);
            }
        }
        self.order.push_back(batch_id.clone());
        self.set.insert(batch_id);
    }

    fn contains(&self, batch_id: &str) -> bool {
        self.set.contains(batch_id)
    }
}

/// Live check against `paired_devices.receive_policy`. Fails closed if missing, revoked,
/// or not `ReceivePolicy::Auto`.
fn check_receive_policy(db: &StateDb, peer_device_id: &str) -> Result<(), (RejectReason, &'static str)> {
    match db.get_paired_device(peer_device_id) {
        Ok(Some(rec)) if !rec.revoked => match rec.receive_policy {
            ReceivePolicy::Auto => Ok(()),
            ReceivePolicy::Ask => Err((
                RejectReason::PolicyBlocked,
                "approval required (ask policy)",
            )),
            ReceivePolicy::Reject => Err((
                RejectReason::PolicyBlocked,
                "rejected by receive policy",
            )),
        },
        Ok(Some(_)) => Err((RejectReason::PolicyBlocked, "peer device revoked")),
        Ok(None) => Err((RejectReason::PolicyBlocked, "peer device not paired")),
        Err(_) => Err((
            RejectReason::PolicyBlocked,
            "failed to read peer receive policy",
        )),
    }
}

fn is_disk_full_io_error(err: &std::io::Error) -> bool {
    if err.kind() == std::io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(windows)]
    {
        // ERROR_HANDLE_DISK_FULL (39), ERROR_DISK_FULL (112)
        return matches!(err.raw_os_error(), Some(39 | 112));
    }
    #[cfg(not(windows))]
    {
        // ENOSPC (28), EDQUOT (122)
        return matches!(err.raw_os_error(), Some(28 | 122));
    }
}

fn build_hello_msg(
    device_name: &str,
    device_kind: DeviceKind,
    listen_port: u16,
    speed_mode: SpeedLimitMode,
    remote_caps: RemoteControlCaps,
) -> HelloMsg {
    let mode = speed_mode.normalized();
    HelloMsg {
        proto_version: PROTO_VERSION,
        device_name: device_name.to_string(),
        device_kind,
        chunk_size: CHUNK_SIZE as u32,
        slice_size: SLICE_SIZE as u32,
        max_inflight_streams: MAX_INFLIGHT_STREAMS as u16,
        supports_resume: true,
        supports_dedup: true,
        supports_padding: true,
        listen_port,
        app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        max_rx_bps: mode.rx_limit_bps(),
        supports_speed_control: true,
        // This protocol version understands remote frames in both controller and controlled roles;
        // execution capabilities are advertised separately (empty for Noop controllers).
        supports_remote_control: true,
        remote_control_caps: Some(remote_caps),
    }
}

fn truncate_control_detail(s: &str) -> String {
    if s.chars().count() <= MAX_CONTROL_DETAIL_CHARS {
        s.to_string()
    } else {
        let head: String = s.chars().take(MAX_CONTROL_DETAIL_CHARS).collect();
        format!("{head}...")
    }
}

type StreamWaiterEntry = (mpsc::Sender<OutboundStreamEvent>, Arc<AtomicBool>);

/// Events emitted by the core engine for UI / MCP / integration tests.
#[derive(Debug, Clone)]
pub enum NodeEvent {
    PeerConnected {
        device_id: String,
    },
    PeerDisconnected {
        device_id: String,
    },
    FileReceived {
        peer_device_id: String,
        batch_id: String,
        file_id: u32,
        final_path: std::path::PathBuf,
        final_name: String,
        bytes_received: u64,
        destination: ReceiveDestination,
        source: TransferSource,
    },
    TextReceived {
        peer_device_id: String,
        msg_id: String,
        text: String,
        as_clipboard: bool,
        source: TransferSource,
    },
    RekeyCompleted {
        peer_device_id: String,
    },
    EffectiveSpeedLimitChanged {
        peer_device_id: String,
        effective_bps: Option<u64>,
        source: SpeedLimitSource,
    },
    /// Remote-control grant updated for `peer_device_id`. `local_grant == true` means this
    /// device's policy towards the peer (inbound control); `false` means the peer's grant to us.
    RemoteGrantChanged {
        peer_device_id: String,
        local_grant: bool,
        allowed: bool,
        scopes: Vec<RemoteScope>,
        session_active: bool,
        reason: Option<String>,
    },
    /// Emitted for discrete authorized remote commands and throttled pointer activity.
    RemoteControlActivity {
        peer_device_id: String,
        command: String,
        ok: bool,
    },
}

enum OutboundStreamEvent {
    FileAccept(FileAcceptMsg),
    ChunkAck(ChunkAckMsg),
    FileDone(FileDoneMsg),
    Cancel(StreamCancelMsg),
}

struct IncomingStream {
    sink: Box<dyn FileSink>,
    batch_id: String,
    file_id: u32,
    rel_path: String,
    destination: ReceiveDestination,
    source: TransferSource,
    expected_total_size: Option<u64>,
    is_unknown_size: bool,
    bytes_since_space_check: u64,
    volume_key: String,
}

/// Optional test hook allowing deterministic fault injection (e.g. dropping TCP mid-transfer).
pub type SliceHook = Arc<dyn Fn(u32, u32, u32) -> bool + Send + Sync>;

/// Optional callback invoked with `(file_id, bytes_sent_for_file)` as slices are transmitted.
pub type ProgressCallback = Arc<dyn Fn(u32, u64) + Send + Sync>;

pub struct ActiveSession {
    pub peer_device_id: String,
    writer: SessionWriter,
    db: StateDb,
    next_stream_id: AtomicU32,
    offer_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<TransferAnswerMsg>>>>,
    stream_waiters: Arc<Mutex<HashMap<u32, StreamWaiterEntry>>>,
    text_waiters: Arc<Mutex<HashMap<String, oneshot::Sender<TextAckMsg>>>>,
    closed: Arc<AtomicBool>,
    superseded: Arc<AtomicBool>,
    superseded_notify: Arc<Notify>,
    peer_app_version: Arc<std::sync::RwLock<Option<String>>>,
    peer_proto_version: Arc<std::sync::RwLock<Option<u8>>>,
    hello_sent: Arc<AtomicBool>,
    speed_mode: Arc<RwLock<SpeedLimitMode>>,
    rate: Arc<SessionRateControl>,
    peer_supports_speed: Arc<AtomicBool>,
    events: broadcast::Sender<NodeEvent>,
    activated: Arc<AtomicBool>,
    activation_notify: Arc<Notify>,
    terminated: Arc<AtomicBool>,
    terminated_notify: Arc<Notify>,
    remote: Arc<RemoteControlContext>,
    peer_supports_remote: Arc<AtomicBool>,
    peer_remote_caps: Arc<RwLock<Option<RemoteControlCaps>>>,
    peer_remote_grant: Arc<RwLock<Option<RemoteGrantMsg>>>,
    remote_ack_waiters: Arc<Mutex<HashMap<u64, oneshot::Sender<RemoteAckMsg>>>>,
    next_remote_cmd_id: AtomicU64,
    remote_pointer: Arc<PointerOutbox>,
    remote_session_granted: Arc<AtomicBool>,
}

impl ActiveSession {
    pub fn spawn(
        peer_device_id: String,
        stream: TcpStream,
        transport: NoiseTransport,
        storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
        ledger: VolumeSpaceLedger,
        db: StateDb,
        events: broadcast::Sender<NodeEvent>,
    ) -> Arc<Self> {
        let session = Self::spawn_with_initial_frame(
            peer_device_id,
            stream,
            transport,
            storage,
            ledger,
            db,
            events,
            None,
            Arc::new(RwLock::new(SpeedLimitMode::Unlimited)),
            Arc::new(RemoteControlContext::new()),
        );
        session.activate();
        session
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_speed(
        peer_device_id: String,
        stream: TcpStream,
        transport: NoiseTransport,
        storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
        ledger: VolumeSpaceLedger,
        db: StateDb,
        events: broadcast::Sender<NodeEvent>,
        speed_mode: Arc<RwLock<SpeedLimitMode>>,
        remote: Arc<RemoteControlContext>,
    ) -> Arc<Self> {
        Self::spawn_with_initial_frame(
            peer_device_id,
            stream,
            transport,
            storage,
            ledger,
            db,
            events,
            None,
            speed_mode,
            remote,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_initial_frame(
        peer_device_id: String,
        stream: TcpStream,
        transport: NoiseTransport,
        storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
        ledger: VolumeSpaceLedger,
        db: StateDb,
        events: broadcast::Sender<NodeEvent>,
        mut initial_frame: Option<Frame>,
        speed_mode: Arc<RwLock<SpeedLimitMode>>,
        remote: Arc<RemoteControlContext>,
    ) -> Arc<Self> {
        let (rh, wh) = stream.into_split();
        let (writer, mut incoming_rx) = spawn_record_io(rh, wh, transport);

        let offer_waiters = Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<TransferAnswerMsg>>::new()));
        let stream_waiters = Arc::new(Mutex::new(HashMap::<u32, StreamWaiterEntry>::new()));
        let text_waiters = Arc::new(Mutex::new(HashMap::<String, oneshot::Sender<TextAckMsg>>::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let superseded = Arc::new(AtomicBool::new(false));
        let superseded_notify = Arc::new(Notify::new());
        let activated = Arc::new(AtomicBool::new(false));
        let activation_notify = Arc::new(Notify::new());
        let terminated = Arc::new(AtomicBool::new(false));
        let terminated_notify = Arc::new(Notify::new());
        let peer_app_version = Arc::new(std::sync::RwLock::new(None));
        let peer_proto_version = Arc::new(std::sync::RwLock::new(None));
        let hello_sent = Arc::new(AtomicBool::new(false));
        let finalize_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_FINALIZES));
        let peer_supports_speed = Arc::new(AtomicBool::new(false));
        let peer_supports_remote = Arc::new(AtomicBool::new(false));
        let peer_remote_caps = Arc::new(RwLock::new(None));
        let peer_remote_grant = Arc::new(RwLock::new(None));
        let remote_ack_waiters = Arc::new(Mutex::new(HashMap::<u64, oneshot::Sender<RemoteAckMsg>>::new()));
        let remote_pointer = Arc::new(PointerOutbox::new());
        let remote_session_granted = Arc::new(AtomicBool::new(false));
        let initial_mode = *speed_mode
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let rate = Arc::new(SessionRateControl::new(initial_mode));

        let session = Arc::new(Self {
            peer_device_id: peer_device_id.clone(),
            writer: writer.clone(),
            db: db.clone(),
            next_stream_id: AtomicU32::new(1),
            offer_waiters: offer_waiters.clone(),
            stream_waiters: stream_waiters.clone(),
            text_waiters: text_waiters.clone(),
            closed: closed.clone(),
            superseded: superseded.clone(),
            superseded_notify: superseded_notify.clone(),
            peer_app_version: peer_app_version.clone(),
            peer_proto_version: peer_proto_version.clone(),
            hello_sent: hello_sent.clone(),
            speed_mode: speed_mode.clone(),
            rate: rate.clone(),
            peer_supports_speed: peer_supports_speed.clone(),
            events: events.clone(),
            activated: activated.clone(),
            activation_notify: activation_notify.clone(),
            terminated: terminated.clone(),
            terminated_notify: terminated_notify.clone(),
            remote: remote.clone(),
            peer_supports_remote: peer_supports_remote.clone(),
            peer_remote_caps: peer_remote_caps.clone(),
            peer_remote_grant: peer_remote_grant.clone(),
            remote_ack_waiters: remote_ack_waiters.clone(),
            next_remote_cmd_id: AtomicU64::new(1),
            remote_pointer: remote_pointer.clone(),
            remote_session_granted: remote_session_granted.clone(),
        });
        let session_ref = session.clone();

        // Dedicated pointer pacing task: only coalesced frames from the outbox ever touch the
        // control lane, paced at <= ~111 frames/s so REKEY/Ping/ChunkAck cannot be starved.
        {
            let outbox = remote_pointer.clone();
            let writer_p = writer.clone();
            let closed_p = closed.clone();
            let peer_supports_remote_p = peer_supports_remote.clone();
            tokio::spawn(async move {
                loop {
                    if closed_p.load(Ordering::SeqCst) || outbox.is_closed() {
                        break;
                    }
                    if let Some(event) = outbox.take_next() {
                        if peer_supports_remote_p.load(Ordering::SeqCst) {
                            match encode_cbor(&event) {
                                Ok(payload) if payload.len() <= MAX_FRAME_PAYLOAD_LEN => {
                                    match tokio::time::timeout(
                                        Duration::from_millis(500),
                                        writer_p.send_pointer(Frame::new(
                                            FrameType::RemotePointer,
                                            0,
                                            payload,
                                        )),
                                    )
                                    .await
                                    {
                                        Ok(Ok(())) => {}
                                        Ok(Err(_)) => break,
                                        Err(_) => {
                                            tracing::warn!(
                                                "dropping RemotePointer frame: pointer lane backpressure"
                                            );
                                        }
                                    }
                                }
                                Ok(_) => {
                                    tracing::warn!("dropping oversized RemotePointer frame");
                                }
                                Err(e) => {
                                    tracing::warn!("dropping unencodable RemotePointer frame: {e}");
                                }
                            }
                        }
                        tokio::time::sleep(REMOTE_POINTER_FRAME_INTERVAL).await;
                    } else {
                        tokio::select! {
                            _ = outbox.notified() => {}
                            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                        }
                    }
                }
            });
        }

        tokio::spawn(async move {
            // Engine-managed sessions wait for `install_session` activation, which happens only
            // after any superseded session for the same peer finished aborting sinks / flushing
            // resume state and released its ActiveStemGuard.
            loop {
                if activated.load(Ordering::SeqCst) || superseded.load(Ordering::SeqCst) {
                    break;
                }
                let act = activation_notify.notified();
                let sup = superseded_notify.notified();
                tokio::pin!(act);
                tokio::pin!(sup);
                act.as_mut().enable();
                sup.as_mut().enable();
                if activated.load(Ordering::SeqCst) || superseded.load(Ordering::SeqCst) {
                    break;
                }
                tokio::select! {
                    _ = &mut act => {}
                    _ = &mut sup => {}
                }
            }
            if !superseded.load(Ordering::SeqCst) {
                let _ = events.send(NodeEvent::PeerConnected {
                    device_id: peer_device_id.clone(),
                });
            }

            let mut incoming_streams: HashMap<u32, IncomingStream> = HashMap::new();
            let mut cancelled_streams: HashMap<u32, Instant> = HashMap::new();
            let mut accepted_batches = AcceptedBatches::new(ACCEPTED_BATCHES_CAP);
            let mut last_rx = Instant::now();
            let mut last_activity = Instant::now();
            let mut pending_rtt_probe: Option<(u64, Instant)> = None;
            let mut next_rtt_probe_id: u64 = 1;
            let mut hb_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + HEARTBEAT_INTERVAL,
                HEARTBEAT_INTERVAL,
            );
            hb_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut rtt_tick = tokio::time::interval_at(
                tokio::time::Instant::now() + AUTO_RTT_PROBE_INTERVAL,
                AUTO_RTT_PROBE_INTERVAL,
            );
            rtt_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut remote_rate = RemoteRateWindow::new(Instant::now());
            let mut last_denied_audit = Instant::now()
                .checked_sub(REMOTE_DENIED_AUDIT_INTERVAL)
                .unwrap_or_else(Instant::now);
            let mut last_pointer_activity_event = Instant::now()
                .checked_sub(REMOTE_POINTER_ACTIVITY_EVENT_INTERVAL)
                .unwrap_or_else(Instant::now);
            loop {
                if superseded.load(Ordering::SeqCst) {
                    break;
                }
                let frame = match initial_frame.take() {
                    Some(f) => f,
                    None => {
                        let res = tokio::select! {
                            biased;
                            _ = superseded_notify.notified() => break,
                            _ = hb_tick.tick() => {
                                let idle = last_rx.elapsed();
                                if idle >= HEARTBEAT_DEAD_TIMEOUT {
                                    tracing::debug!(
                                        peer = %peer_device_id,
                                        idle_secs = idle.as_secs(),
                                        "closing stale session after missed heartbeats"
                                    );
                                    break;
                                }
                                if idle >= HEARTBEAT_INTERVAL {
                                    let _ = writer
                                        .send_ctrl(Frame::new(FrameType::Ping, 0, Vec::new()))
                                        .await;
                                }
                                continue;
                            }
                            _ = rtt_tick.tick() => {
                                if let Some((_, sent_at)) = pending_rtt_probe {
                                    if sent_at.elapsed() >= AUTO_RTT_PROBE_TIMEOUT {
                                        pending_rtt_probe = None;
                                    }
                                }
                                if rate.local_mode().is_auto()
                                    && pending_rtt_probe.is_none()
                                    && last_activity.elapsed() <= AUTO_RTT_ACTIVE_WINDOW
                                {
                                    let id = next_rtt_probe_id;
                                    next_rtt_probe_id = next_rtt_probe_id.wrapping_add(1).max(1);
                                    pending_rtt_probe = Some((id, Instant::now()));
                                    let _ = writer
                                        .send_ctrl(Frame::new(
                                            FrameType::Ping,
                                            0,
                                            id.to_be_bytes().to_vec(),
                                        ))
                                        .await;
                                }
                                continue;
                            }
                            r = incoming_rx.recv() => match r {
                                Some(v) => v,
                                None => break,
                            },
                        };
                        if superseded.load(Ordering::SeqCst) {
                            break;
                        }
                        match res {
                            Ok(f) => f,
                            Err(_) => break,
                        }
                    }
                };
                last_rx = Instant::now();
                if !matches!(frame.frame_type, FrameType::Ping | FrameType::Pong) {
                    last_activity = Instant::now();
                }
                match frame.frame_type {
                    FrameType::Hello => {
                        if let Ok(h) = decode_cbor::<HelloMsg>(&frame.payload) {
                            *peer_proto_version.write().unwrap() = Some(h.proto_version);
                            *peer_app_version.write().unwrap() = h
                                .app_version
                                .filter(|v| !v.trim().is_empty() && v.len() <= 32);
                            let mode = *speed_mode.read().unwrap_or_else(|e| e.into_inner());
                            peer_supports_speed.store(h.supports_speed_control, Ordering::SeqCst);
                            peer_supports_remote
                                .store(h.supports_remote_control, Ordering::SeqCst);
                            *peer_remote_caps.write().unwrap() = if h.supports_remote_control {
                                h.remote_control_caps
                            } else {
                                None
                            };
                            let before = rate.effective_limit();
                            let _ = rate.update_local_mode(mode);
                            let (eff, src) = rate.apply_peer_limits(h.max_rx_bps);
                            if before != (eff, src) {
                                let _ = events.send(NodeEvent::EffectiveSpeedLimitChanged {
                                    peer_device_id: peer_device_id.clone(),
                                    effective_bps: eff,
                                    source: src,
                                });
                            }
                            if !hello_sent.swap(true, Ordering::SeqCst) {
                                let reply = build_hello_msg(
                                    "",
                                    DeviceKind::Other,
                                    0,
                                    mode,
                                    remote.capabilities(),
                                );
                                if let Ok(p) = encode_cbor(&reply) {
                                    if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                                        let _ = writer
                                            .send_ctrl(Frame::new(FrameType::Hello, 0, p))
                                            .await;
                                    }
                                }
                            }
                            // Sync the latest local preset once capability is known (covers mode
                            // changes made between Hello emission and peer Hello arrival).
                            if h.supports_speed_control {
                                let upd = SpeedLimitUpdateMsg {
                                    max_rx_bps: mode.rx_limit_bps(),
                                    max_tx_bps: mode.tx_limit_bps(),
                                    scope: SpeedLimitScope::Session,
                                };
                                if let Ok(p) = encode_cbor(&upd) {
                                    if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                                        let _ = writer
                                            .send_ctrl(Frame::new(
                                                FrameType::SpeedLimitUpdate,
                                                0,
                                                p,
                                            ))
                                            .await;
                                    }
                                }
                            }
                            if h.supports_remote_control {
                                session_ref.push_local_remote_grant(None).await;
                            }
                        }
                    }
                    FrameType::Pong => {
                        // Auto congestion control samples pure transport RTT from our own
                        // tagged Ping/Pong probes (never ChunkAck, which includes disk/serialization).
                        if let Some((eff, src)) = handle_rtt_pong(
                            &frame.payload,
                            &mut pending_rtt_probe,
                            &rate,
                            Instant::now(),
                        ) {
                            let _ = events.send(NodeEvent::EffectiveSpeedLimitChanged {
                                peer_device_id: peer_device_id.clone(),
                                effective_bps: eff,
                                source: src,
                            });
                        }
                    }
                    FrameType::SpeedLimitUpdate => {
                        if let Ok(upd) = decode_cbor::<SpeedLimitUpdateMsg>(&frame.payload) {
                            let before = rate.effective_limit();
                            let (eff, src) = rate.apply_peer_limits(upd.max_rx_bps);
                            if before != (eff, src) {
                                let _ = events.send(NodeEvent::EffectiveSpeedLimitChanged {
                                    peer_device_id: peer_device_id.clone(),
                                    effective_bps: eff,
                                    source: src,
                                });
                            }
                        }
                    }
                    FrameType::Rekey => {
                        let _ = events.send(NodeEvent::RekeyCompleted {
                            peer_device_id: peer_device_id.clone(),
                        });
                    }
                    FrameType::Ping => {
                        if superseded.load(Ordering::SeqCst) {
                            break;
                        }
                        let _ = writer
                            .send_ctrl(Frame::new(FrameType::Pong, 0, frame.payload))
                            .await;
                    }
                    FrameType::Goodbye => break,
                    FrameType::TransferOffer => {
                        if let Ok(offer) = decode_cbor::<TransferOfferMsg>(&frame.payload) {
                            let answer = match check_receive_policy(&db, &peer_device_id) {
                                Ok(()) => {
                                    accepted_batches.insert(offer.batch_id.clone());
                                    TransferAnswerMsg {
                                        batch_id: offer.batch_id,
                                        accepted: true,
                                        reject_reason: None,
                                    }
                                }
                                Err((reason, detail)) => {
                                    tracing::info!(
                                        "blocking TransferOffer batch={} from {}: {detail}",
                                        offer.batch_id,
                                        peer_device_id
                                    );
                                    TransferAnswerMsg {
                                        batch_id: offer.batch_id,
                                        accepted: false,
                                        reject_reason: Some(reason),
                                    }
                                }
                            };
                            if let Ok(p) = encode_cbor(&answer) {
                                if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                                    let _ = writer
                                        .send_ctrl(Frame::new(FrameType::TransferAnswer, 0, p))
                                        .await;
                                }
                            }
                        }
                    }
                    FrameType::TransferAnswer => {
                        if let Ok(ans) = decode_cbor::<TransferAnswerMsg>(&frame.payload) {
                            if let Some(tx) = offer_waiters.lock().await.remove(&ans.batch_id) {
                                let _ = tx.send(ans);
                            }
                        }
                    }
                    FrameType::FileOpen => {
                        let cur_storage = storage.read().unwrap().clone();
                        handle_file_open(
                            &peer_device_id,
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &db,
                            &cur_storage,
                            &ledger,
                            &accepted_batches,
                            &superseded,
                            &mut incoming_streams,
                            &mut cancelled_streams,
                        )
                        .await;
                    }
                    FrameType::FileAccept => {
                        if let Ok(msg) = decode_cbor::<FileAcceptMsg>(&frame.payload) {
                            dispatch_stream_event(
                                &stream_waiters,
                                &writer,
                                frame.stream_id,
                                OutboundStreamEvent::FileAccept(msg),
                            )
                            .await;
                        }
                    }
                    FrameType::DataSlice => {
                        let cur_storage = storage.read().unwrap().clone();
                        handle_data_slice(
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &cur_storage,
                            &ledger,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::ChunkDone => {
                        handle_chunk_done(
                            frame.stream_id,
                            &frame.payload,
                            &writer,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::ChunkAck => {
                        if let Ok(msg) = decode_cbor::<ChunkAckMsg>(&frame.payload) {
                            dispatch_stream_event(
                                &stream_waiters,
                                &writer,
                                frame.stream_id,
                                OutboundStreamEvent::ChunkAck(msg),
                            )
                            .await;
                        }
                    }
                    FrameType::StreamEof => {
                        handle_stream_eof(
                            frame.stream_id,
                            &frame.payload,
                            &peer_device_id,
                            &writer,
                            &db,
                            &events,
                            &finalize_sem,
                            &mut incoming_streams,
                        )
                        .await;
                    }
                    FrameType::FileDone => {
                        if let Ok(msg) = decode_cbor::<FileDoneMsg>(&frame.payload) {
                            dispatch_stream_event(
                                &stream_waiters,
                                &writer,
                                frame.stream_id,
                                OutboundStreamEvent::FileDone(msg),
                            )
                            .await;
                        }
                    }
                    FrameType::StreamCancel => {
                        if let Ok(msg) = decode_cbor::<StreamCancelMsg>(&frame.payload) {
                            if let Some(s) = incoming_streams.remove(&frame.stream_id) {
                                let keep = matches!(
                                    msg.reason,
                                    CancelReason::PeerDisconnected | CancelReason::Timeout
                                );
                                if let Err(e) = s.sink.abort(keep).await {
                                    tracing::warn!(
                                        stream_id = frame.stream_id,
                                        "incoming sink abort (keep={keep}) failed: {e}"
                                    );
                                }
                            } else {
                                let dispatched = dispatch_stream_event(
                                    &stream_waiters,
                                    &writer,
                                    frame.stream_id,
                                    OutboundStreamEvent::Cancel(msg),
                                )
                                .await;
                                if !dispatched {
                                    // Record tombstone so a late FileOpen overtaken by StreamCancel cannot leak a sink.
                                    record_cancelled_stream(&mut cancelled_streams, frame.stream_id);
                                }
                            }
                        }
                    }
                    FrameType::TextMsg => {
                        if let Ok(msg) = decode_cbor::<TextMsg>(&frame.payload) {
                            let ack = match check_receive_policy(&db, &peer_device_id) {
                                Ok(()) => {
                                    let _ = events.send(NodeEvent::TextReceived {
                                        peer_device_id: peer_device_id.clone(),
                                        msg_id: msg.msg_id.clone(),
                                        text: msg.text,
                                        as_clipboard: msg.as_clipboard,
                                        source: msg.source,
                                    });
                                    TextAckMsg {
                                        msg_id: msg.msg_id,
                                        accepted: true,
                                        copied: msg.as_clipboard,
                                    }
                                }
                                Err((_, detail)) => {
                                    tracing::info!(
                                        "blocking TextMsg {} from {}: {detail}",
                                        msg.msg_id,
                                        peer_device_id
                                    );
                                    TextAckMsg {
                                        msg_id: msg.msg_id,
                                        accepted: false,
                                        copied: false,
                                    }
                                }
                            };
                            if let Ok(p) = encode_cbor(&ack) {
                                if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                                    let _ = writer.send_ctrl(Frame::new(FrameType::TextAck, 0, p)).await;
                                }
                            }
                        }
                    }
                    FrameType::TextAck => {
                        if let Ok(ack) = decode_cbor::<TextAckMsg>(&frame.payload) {
                            if let Some(tx) = text_waiters.lock().await.remove(&ack.msg_id) {
                                let _ = tx.send(ack);
                            }
                        }
                    }
                    FrameType::RemoteGrant => {
                        if let Ok(mut grant) = decode_cbor::<RemoteGrantMsg>(&frame.payload) {
                            grant.reason = grant.reason.map(|r| truncate_control_detail(&r));
                            let previous = peer_remote_grant
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .clone();
                            *peer_remote_grant.write().unwrap() = Some(grant.clone());
                            let should_emit = grant.allowed
                                || grant.session_active
                                || previous.as_ref().is_some_and(|p| p.allowed || p.session_active || p.scopes != grant.scopes);
                            if should_emit {
                                let _ = events.send(NodeEvent::RemoteGrantChanged {
                                    peer_device_id: peer_device_id.clone(),
                                    local_grant: false,
                                    allowed: grant.allowed,
                                    scopes: grant.scopes,
                                    session_active: grant.session_active,
                                    reason: grant.reason,
                                });
                            }
                        }
                    }
                    FrameType::RemoteAck => {
                        if let Ok(ack) = decode_cbor::<RemoteAckMsg>(&frame.payload) {
                            if let Some(tx) =
                                session_ref.remote_ack_waiters.lock().await.remove(&ack.cmd_id)
                            {
                                let _ = tx.send(ack);
                            }
                        }
                    }
                    FrameType::RemoteCmd => {
                        if let Ok(msg) = decode_cbor::<RemoteCmdMsg>(&frame.payload) {
                            let now = Instant::now();
                            let mut decision = "allow";
                            let ack = if !remote_rate.allow_cmd(now) {
                                decision = "rate_limited";
                                RemoteAckMsg {
                                    cmd_id: msg.cmd_id,
                                    ok: false,
                                    error_code: Some(RemoteErrorCode::RateLimited),
                                }
                            } else {
                                let exec = remote.executor();
                                let caps = exec.capabilities();
                                let scope = msg.cmd.required_scope();
                                let gate = remote.exec_guard().await;
                                let result: Result<(), RemoteErrorCode> =
                                    if !peer_supports_remote.load(Ordering::SeqCst) {
                                        decision = "deny";
                                        Err(RemoteErrorCode::NotSupported)
                                    } else {
                                        match check_remote_authorization(
                                            &db,
                                            &peer_device_id,
                                            remote.is_enabled(),
                                            scope,
                                        ) {
                                            Err(code) => {
                                                decision = "deny";
                                                Err(code)
                                            }
                                            Ok(()) if !scope_supported_by_caps(caps, scope) => {
                                                Err(RemoteErrorCode::NotSupported)
                                            }
                                            Ok(()) => {
                                                let exec2 = exec.clone();
                                                match tokio::task::spawn_blocking(move || {
                                                    exec2.execute_cmd(msg.cmd)
                                                })
                                                .await
                                                {
                                                    Ok(r) => r,
                                                    Err(e) => {
                                                        tracing::warn!(
                                                            "remote command worker failed: {e}"
                                                        );
                                                        Err(RemoteErrorCode::PlatformError)
                                                    }
                                                }
                                            }
                                        }
                                    };
                                drop(gate);
                                match result {
                                    Ok(()) => RemoteAckMsg {
                                        cmd_id: msg.cmd_id,
                                        ok: true,
                                        error_code: None,
                                    },
                                    Err(code) => RemoteAckMsg {
                                        cmd_id: msg.cmd_id,
                                        ok: false,
                                        error_code: Some(code),
                                    },
                                }
                            };
                            let outcome = ack.error_code.map(|c| c.as_str()).unwrap_or("ok");
                            if decision != "rate_limited" {
                                let audit_allowed = decision == "allow"
                                    || now.duration_since(last_denied_audit)
                                        >= REMOTE_DENIED_AUDIT_INTERVAL;
                                if audit_allowed {
                                    audit_remote_event(
                                        &db,
                                        &peer_device_id,
                                        "remote_cmd",
                                        Some(msg.cmd.as_str()),
                                        decision,
                                        outcome,
                                    );
                                    if decision != "allow" {
                                        last_denied_audit = now;
                                    }
                                }
                                let _ = events.send(NodeEvent::RemoteControlActivity {
                                    peer_device_id: peer_device_id.clone(),
                                    command: msg.cmd.as_str().to_string(),
                                    ok: ack.ok,
                                });
                            }
                            if peer_supports_remote.load(Ordering::SeqCst) {
                                if let Ok(p) = encode_cbor(&ack) {
                                    if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                                        match tokio::time::timeout(
                                            REMOTE_ACK_QUEUE_TIMEOUT,
                                            writer
                                                .send_ctrl(Frame::new(FrameType::RemoteAck, 0, p)),
                                        )
                                        .await
                                        {
                                            Ok(Ok(())) => {}
                                            Ok(Err(e)) => {
                                                tracing::debug!("RemoteAck enqueue failed: {e}");
                                            }
                                            Err(_) => {
                                                tracing::warn!(
                                                    "dropping RemoteAck: control lane backpressure"
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    FrameType::RemotePointer => {
                        if let Ok(raw) = decode_cbor::<RemotePointerMsg>(&frame.payload) {
                            let msg = raw.clamped();
                            let now = Instant::now();
                            if !remote_rate.allow_pointer(now) {
                                // Over rate: pure movement is dropped; any button frame is dropped
                                // too but held state is released to prevent stuck keys/buttons.
                                if msg.button.is_some() {
                                    remote.release_all_held();
                                }
                            } else {
                                let is_button = msg.button.is_some();
                                let gate = remote.exec_guard().await;
                                let exec = remote.executor();
                                let caps = exec.capabilities();
                                let authorized = peer_supports_remote.load(Ordering::SeqCst)
                                    && scope_supported_by_caps(caps, RemoteScope::Pointer)
                                    && check_remote_authorization(
                                        &db,
                                        &peer_device_id,
                                        remote.is_enabled(),
                                        RemoteScope::Pointer,
                                    )
                                    .is_ok();
                                if authorized {
                                    let res = exec.apply_pointer(msg);
                                    drop(gate);
                                    if is_button
                                        || now.duration_since(last_pointer_activity_event)
                                            >= REMOTE_POINTER_ACTIVITY_EVENT_INTERVAL
                                    {
                                        let _ = events.send(NodeEvent::RemoteControlActivity {
                                            peer_device_id: peer_device_id.clone(),
                                            command: "pointer".to_string(),
                                            ok: res.is_ok(),
                                        });
                                        last_pointer_activity_event = now;
                                    }
                                } else {
                                    if is_button {
                                        remote.release_all_held();
                                    }
                                    drop(gate);
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            session_ref.on_remote_session_teardown("session_ended").await;
            // Preserve all incomplete `.part` + `.resume` files on disconnect for seamless resume!
            for (stream_id, st) in incoming_streams.drain() {
                if let Err(e) = st.sink.abort(true).await {
                    tracing::warn!(
                        stream_id,
                        "incoming sink abort(true) during teardown failed: {e}"
                    );
                }
            }
            // Also wait for detached finalize tasks so every sink guard (abort + finalize) is
            // released before `terminated` unblocks a replacement session for the same peer.
            let _ = finalize_sem
                .acquire_many(MAX_CONCURRENT_FINALIZES as u32)
                .await;
            closed.store(true, Ordering::SeqCst);
            offer_waiters.lock().await.clear();
            stream_waiters.lock().await.clear();
            text_waiters.lock().await.clear();
            if !superseded.load(Ordering::SeqCst) {
                let _ = events.send(NodeEvent::PeerDisconnected {
                    device_id: peer_device_id,
                });
            }
            terminated.store(true, Ordering::SeqCst);
            terminated_notify.notify_waiters();
        });

        session
    }

    /// Allows the session task to begin processing frames (engine calls this after prior teardown).
    pub(crate) fn activate(&self) {
        if !self.activated.swap(true, Ordering::SeqCst) {
            self.activation_notify.notify_waiters();
        }
    }

    /// Waits until the session task has fully drained/aborted incoming sinks and released guards.
    async fn wait_terminated(&self) {
        loop {
            if self.terminated.load(Ordering::SeqCst) {
                return;
            }
            let notified = self.terminated_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.terminated.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }

    /// Bounded teardown wait so a stuck peer/finalize cannot block session replacement forever.
    pub(crate) async fn wait_terminated_timeout(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, self.wait_terminated())
            .await
            .is_ok()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    pub fn peer_version(&self) -> (Option<String>, Option<u8>) {
        (
            self.peer_app_version.read().unwrap().clone(),
            *self.peer_proto_version.read().unwrap(),
        )
    }

    pub(crate) async fn send_hello(
        &self,
        device_name: &str,
        device_kind: DeviceKind,
        listen_port: u16,
    ) {
        if self.hello_sent.swap(true, Ordering::SeqCst) {
            return;
        }
        let mode = *self.speed_mode.read().unwrap_or_else(|e| e.into_inner());
        let msg = build_hello_msg(
            device_name,
            device_kind,
            listen_port,
            mode,
            self.remote.capabilities(),
        );
        if let Ok(p) = encode_cbor(&msg) {
            if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                let _ = self
                    .writer
                    .send_ctrl(Frame::new(FrameType::Hello, 0, p))
                    .await;
            }
        }
    }

    /// Recomputes the session rate limit after the local speed preset changed and notifies the peer
    /// (only if the peer advertised support for `SpeedLimitUpdate`, keeping old v1 peers connected).
    pub async fn refresh_local_speed_mode(&self) {
        let mode = *self.speed_mode.read().unwrap_or_else(|e| e.into_inner());
        let before = self.rate.effective_limit();
        let (eff, src) = self.rate.update_local_mode(mode);
        if before != (eff, src) {
            let _ = self.events.send(NodeEvent::EffectiveSpeedLimitChanged {
                peer_device_id: self.peer_device_id.clone(),
                effective_bps: eff,
                source: src,
            });
        }
        if self.peer_supports_speed.load(Ordering::SeqCst) {
            let msg = SpeedLimitUpdateMsg {
                max_rx_bps: mode.rx_limit_bps(),
                max_tx_bps: mode.tx_limit_bps(),
                scope: SpeedLimitScope::Session,
            };
            if let Ok(p) = encode_cbor(&msg) {
                if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                    let _ = self
                        .writer
                        .send_ctrl(Frame::new(FrameType::SpeedLimitUpdate, 0, p))
                        .await;
                }
            }
        }
    }

    pub fn effective_speed_limit(&self) -> (Option<u64>, SpeedLimitSource) {
        self.rate.effective_limit()
    }

    /// Capabilities advertised by the connected peer, or `None` if unsupported/offline.
    pub fn peer_remote_caps(&self) -> Option<RemoteControlCaps> {
        if self.closed.load(Ordering::SeqCst) || !self.peer_supports_remote.load(Ordering::SeqCst)
        {
            return None;
        }
        *self.peer_remote_caps.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Latest grant the peer sent to this device (authorizing outbound remote control).
    pub fn peer_remote_grant(&self) -> Option<RemoteGrantMsg> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        self.peer_remote_grant
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Whether this session currently grants the peer active inbound remote control.
    pub fn local_remote_session_active(&self) -> bool {
        !self.closed.load(Ordering::SeqCst) && self.remote_session_granted.load(Ordering::SeqCst)
    }

    fn compute_local_remote_grant(&self, reason: Option<String>) -> RemoteGrantMsg {
        let caps = self.remote.capabilities();
        let session_alive = !self.closed.load(Ordering::SeqCst)
            && !self.superseded.load(Ordering::SeqCst)
            && !self.terminated.load(Ordering::SeqCst);
        let scopes: Vec<RemoteScope> = match self.db.get_paired_device(&self.peer_device_id) {
            Ok(Some(rec))
                if !rec.revoked
                    && rec.remote_control_allowed
                    && self.remote.is_enabled()
                    && session_alive =>
            {
                rec.remote_control_scopes
                    .into_iter()
                    .filter(|s| scope_supported_by_caps(caps, *s))
                    .collect()
            }
            Ok(_) => Vec::new(),
            Err(e) => {
                tracing::warn!(
                    peer = %self.peer_device_id,
                    "remote grant policy lookup failed: {e}"
                );
                Vec::new()
            }
        };
        let allowed = !scopes.is_empty();
        RemoteGrantMsg {
            allowed,
            scopes: if allowed { scopes } else { Vec::new() },
            session_active: allowed,
            reason,
        }
    }

    /// Recomputes the local grant from live DB policy/runtime switch and pushes it to the peer.
    /// Never emits `0x41` to a peer that did not advertise `supports_remote_control`.
    pub async fn push_local_remote_grant(&self, reason: Option<String>) -> Option<RemoteGrantMsg> {
        if !self.peer_supports_remote.load(Ordering::SeqCst) {
            return None;
        }
        let grant = self.compute_local_remote_grant(reason);
        let active = grant.allowed && grant.session_active;
        let was_active = self.remote_session_granted.swap(active, Ordering::SeqCst);
        if !was_active && active {
            audit_remote_event(
                &self.db,
                &self.peer_device_id,
                "remote_session_start",
                Some("granted"),
                "allow",
                "active",
            );
        } else if was_active && !active {
            audit_remote_event(
                &self.db,
                &self.peer_device_id,
                "remote_session_end",
                Some("revoked"),
                "deny",
                "ended",
            );
        }
        if let Ok(p) = encode_cbor(&grant) {
            if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                match tokio::time::timeout(
                    REMOTE_GRANT_QUEUE_TIMEOUT,
                    self.writer
                        .send_ctrl(Frame::new(FrameType::RemoteGrant, 0, p)),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(e)) => {
                        tracing::debug!(peer = %self.peer_device_id, "RemoteGrant enqueue failed: {e}");
                    }
                    Err(_) => {
                        tracing::warn!(peer = %self.peer_device_id, "RemoteGrant enqueue timed out");
                    }
                }
            }
        }
        if active || was_active {
            let _ = self.events.send(NodeEvent::RemoteGrantChanged {
                peer_device_id: self.peer_device_id.clone(),
                local_grant: true,
                allowed: grant.allowed,
                scopes: grant.scopes.clone(),
                session_active: grant.session_active,
                reason: grant.reason.clone(),
            });
        }
        Some(grant)
    }

    async fn on_remote_session_teardown(&self, reason: &str) {
        self.remote_pointer.close();
        let was_active = self.remote_session_granted.swap(false, Ordering::SeqCst);
        if self.peer_supports_remote.load(Ordering::SeqCst) {
            let grant = RemoteGrantMsg {
                allowed: false,
                scopes: Vec::new(),
                session_active: false,
                reason: Some(reason.to_string()),
            };
            if let Ok(p) = encode_cbor(&grant) {
                if p.len() <= MAX_FRAME_PAYLOAD_LEN {
                    let _ = tokio::time::timeout(
                        Duration::from_millis(100),
                        self.writer
                            .send_ctrl(Frame::new(FrameType::RemoteGrant, 0, p)),
                    )
                    .await;
                }
            }
            if was_active {
                let _ = self.events.send(NodeEvent::RemoteGrantChanged {
                    peer_device_id: self.peer_device_id.clone(),
                    local_grant: true,
                    allowed: false,
                    scopes: Vec::new(),
                    session_active: false,
                    reason: Some(reason.to_string()),
                });
            }
        }
        self.remote_ack_waiters.lock().await.clear();
        self.remote.release_all_held();
        if was_active {
            audit_remote_event(
                &self.db,
                &self.peer_device_id,
                "remote_session_end",
                Some(reason),
                "allow",
                "ended",
            );
        }
    }

    /// Sends a whitelisted remote command and waits for the peer's `RemoteAck`.
    pub async fn send_remote_cmd(&self, cmd: RemoteCommand) -> Result<RemoteAckMsg, CoreError> {
        if self.closed.load(Ordering::SeqCst)
            || !self.peer_supports_remote.load(Ordering::SeqCst)
        {
            return Err(CoreError::RemoteNotSupported);
        }
        let caps = *self
            .peer_remote_caps
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if !caps_support_scope(caps, cmd.required_scope()) {
            return Err(CoreError::RemoteNotSupported);
        }
        let cmd_id = self.next_remote_cmd_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.remote_ack_waiters.lock().await.insert(cmd_id, tx);
        let payload = match encode_cbor(&RemoteCmdMsg { cmd_id, cmd }) {
            Ok(p) => p,
            Err(e) => {
                self.remote_ack_waiters.lock().await.remove(&cmd_id);
                return Err(e.into());
            }
        };
        if payload.len() > MAX_FRAME_PAYLOAD_LEN {
            self.remote_ack_waiters.lock().await.remove(&cmd_id);
            return Err(CoreError::InvalidArgument(
                "RemoteCmd frame exceeds payload limit".into(),
            ));
        }
        let deadline = Instant::now() + REMOTE_CMD_ACK_TIMEOUT;
        match tokio::time::timeout(
            REMOTE_CMD_ACK_TIMEOUT,
            self.writer
                .send_ctrl(Frame::new(FrameType::RemoteCmd, 0, payload)),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                self.remote_ack_waiters.lock().await.remove(&cmd_id);
                return Err(e);
            }
            Err(_) => {
                self.remote_ack_waiters.lock().await.remove(&cmd_id);
                return Err(CoreError::Timeout);
            }
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining, rx).await {
            Ok(Ok(ack)) => Ok(ack),
            Ok(Err(_)) => {
                self.remote_ack_waiters.lock().await.remove(&cmd_id);
                Err(CoreError::SessionClosed)
            }
            Err(_) => {
                self.remote_ack_waiters.lock().await.remove(&cmd_id);
                Err(CoreError::Timeout)
            }
        }
    }

    /// Queues a relative pointer event. Pure movement is coalesced; button actions are queued
    /// separately. Rejects peers that do not advertise the remote pointer capability.
    pub async fn send_remote_pointer(&self, event: RemotePointerMsg) -> Result<(), CoreError> {
        if self.closed.load(Ordering::SeqCst)
            || !self.peer_supports_remote.load(Ordering::SeqCst)
        {
            return Err(CoreError::RemoteNotSupported);
        }
        let caps = *self
            .peer_remote_caps
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if !caps_support_scope(caps, RemoteScope::Pointer) {
            return Err(CoreError::RemoteNotSupported);
        }
        self.remote_pointer.enqueue_event(event)
    }

    pub async fn force_rekey(&self) -> Result<(), CoreError> {
        self.writer
            .send_ctrl(Frame::new(FrameType::Rekey, 0, Vec::new()))
            .await
    }

    pub async fn close_gracefully(&self) {
        // Bounded: an unresponsive/low-window peer must not block session replacement or shutdown.
        let _ = tokio::time::timeout(
            Duration::from_millis(500),
            self.writer
                .send_ctrl(Frame::new(FrameType::Goodbye, 0, Vec::new())),
        )
        .await;
        self.closed.store(true, Ordering::SeqCst);
        self.remote_pointer.close();
        self.remote.release_all_held();
    }

    /// Marks this session as replaced by a newer session so it closes immediately without emitting `PeerDisconnected`.
    pub async fn mark_superseded_and_close(&self) {
        self.superseded.store(true, Ordering::SeqCst);
        self.closed.store(true, Ordering::SeqCst);
        self.remote_pointer.close();
        self.remote.release_all_held();
        self.superseded_notify.notify_waiters();
        self.close_gracefully().await;
    }

    pub async fn send_text(
        &self,
        text: String,
        as_clipboard: bool,
        source: TransferSource,
    ) -> Result<TextAckMsg, CoreError> {
        let msg_id = uuid::Uuid::new_v4().to_string();
        let msg = TextMsg {
            msg_id: msg_id.clone(),
            text,
            as_clipboard,
            source,
        };
        let payload = encode_cbor(&msg)?;
        if payload.len() > MAX_FRAME_PAYLOAD_LEN {
            return Err(CoreError::InvalidArgument(format!(
                "text message exceeds single-frame limit ({} > {MAX_FRAME_PAYLOAD_LEN} bytes)",
                payload.len()
            )));
        }
        let (tx, rx) = oneshot::channel();
        self.text_waiters.lock().await.insert(msg_id.clone(), tx);
        let flags = if source == TransferSource::Mcp {
            FLAG_SOURCE_MCP
        } else {
            0
        };
        if let Err(e) = self
            .writer
            .send_ctrl(Frame::new(FrameType::TextMsg, 0, payload).with_flags(flags))
            .await
        {
            self.text_waiters.lock().await.remove(&msg_id);
            return Err(e);
        }
        match tokio::time::timeout(Duration::from_secs(10), rx).await {
            Ok(Ok(ack)) => Ok(ack),
            Ok(Err(_)) => {
                self.text_waiters.lock().await.remove(&msg_id);
                Err(CoreError::SessionClosed)
            }
            Err(_) => {
                self.text_waiters.lock().await.remove(&msg_id);
                Err(CoreError::Timeout)
            }
        }
    }

    pub async fn send_batch(
        &self,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        slice_hook: Option<SliceHook>,
    ) -> Result<BatchSendResult, CoreError> {
        self.send_batch_controlled(
            batch_id,
            items,
            destination,
            source,
            note,
            slice_hook,
            None,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_batch_controlled(
        &self,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        slice_hook: Option<SliceHook>,
        cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        progress_cb: Option<ProgressCallback>,
    ) -> Result<BatchSendResult, CoreError> {
        let total_known_bytes = items
            .iter()
            .filter_map(|i| i.total_size)
            .try_fold(0u64, |acc, n| acc.checked_add(n))
            .ok_or_else(|| CoreError::InvalidArgument("total_known_bytes overflow".to_string()))?;
        let has_unknown_size = items.iter().any(|i| i.total_size.is_none());
        let item_meta: HashMap<u32, (Option<u64>, Option<String>)> = items
            .iter()
            .map(|i| {
                let local_path = match &i.source {
                    SendSource::Path(p) => Some(p.to_string_lossy().to_string()),
                    _ => None,
                };
                (i.file_id, (i.total_size, local_path))
            })
            .collect();

        let offer = TransferOfferMsg {
            batch_id: batch_id.clone(),
            file_count: items.len() as u32,
            total_known_bytes,
            has_unknown_size,
            destination,
            source,
            note,
        };
        let offer_payload = encode_cbor(&offer)?;
        if offer_payload.len() > MAX_FRAME_PAYLOAD_LEN {
            return Err(CoreError::InvalidArgument(format!(
                "transfer offer exceeds single-frame limit ({} > {MAX_FRAME_PAYLOAD_LEN} bytes)",
                offer_payload.len()
            )));
        }
        let (offer_tx, offer_rx) = oneshot::channel();
        self.offer_waiters
            .lock()
            .await
            .insert(batch_id.clone(), offer_tx);
        let mut flags = 0u8;
        if destination == ReceiveDestination::AgentInbox {
            flags |= FLAG_AGENT_INBOX;
        }
        if source == TransferSource::Mcp {
            flags |= FLAG_SOURCE_MCP;
        }
        if let Err(e) = self
            .writer
            .send_ctrl(Frame::new(FrameType::TransferOffer, 0, offer_payload).with_flags(flags))
            .await
        {
            self.offer_waiters.lock().await.remove(&batch_id);
            return Err(e);
        }

        let ans = match tokio::time::timeout(Duration::from_secs(15), offer_rx).await {
            Ok(Ok(ans)) => ans,
            Ok(Err(_)) => {
                self.offer_waiters.lock().await.remove(&batch_id);
                return Err(CoreError::SessionClosed);
            }
            Err(_) => {
                self.offer_waiters.lock().await.remove(&batch_id);
                return Err(CoreError::Timeout);
            }
        };
        if !ans.accepted {
            return Err(CoreError::TransferRejected(
                ans.reject_reason.unwrap_or(RejectReason::UserRejected),
            ));
        }

        // Pipeline up to MAX_INFLIGHT_STREAMS (16) concurrent file streams over this TCP connection.
        let sem = Arc::new(Semaphore::new(MAX_INFLIGHT_STREAMS));
        let mut join_set = JoinSet::new();

        for item in items {
            let permit = sem.clone().acquire_owned().await.unwrap();
            let stream_id = self.next_stream_id.fetch_add(1, Ordering::Relaxed);
            let writer = self.writer.clone();
            let waiters = self.stream_waiters.clone();
            let bid = batch_id.clone();
            let hook = slice_hook.clone();
            let cflag = cancel_flag.clone();
            let pcb = progress_cb.clone();
            let stream_rate = self.rate.clone();

            join_set.spawn(async move {
                let _permit = permit;
                let (ev_tx, ev_rx) = mpsc::channel(64);
                let ev_overflow = Arc::new(AtomicBool::new(false));
                waiters
                    .lock()
                    .await
                    .insert(stream_id, (ev_tx, ev_overflow.clone()));
                let out = send_single_stream(
                    stream_id,
                    bid,
                    item,
                    destination,
                    source,
                    writer,
                    ev_rx,
                    ev_overflow,
                    hook,
                    cflag,
                    pcb,
                    stream_rate,
                )
                .await;
                waiters.lock().await.remove(&stream_id);
                out
            });
        }

        let mut outcomes = Vec::new();
        while let Some(res) = join_set.join_next().await {
            if let Ok(outcome) = res {
                outcomes.push(outcome);
            }
        }
        outcomes.sort_by_key(|o| match o {
            FileSendOutcome::Completed { file_id, .. }
            | FileSendOutcome::SkippedDuplicate { file_id, .. }
            | FileSendOutcome::Rejected { file_id, .. }
            | FileSendOutcome::Cancelled { file_id, .. }
            | FileSendOutcome::Failed { file_id, .. } => *file_id,
        });

        // Persist outbound transfer history rows ("send") for every outcome.
        let history_rows: Vec<TransferHistoryRecord> = outcomes
            .iter()
            .map(|o| {
                let (file_id, rel_path, size_bytes, status, error) = match o {
                    FileSendOutcome::Completed {
                        file_id,
                        rel_path,
                        bytes_sent,
                        ..
                    } => {
                        let known_sz = item_meta.get(file_id).and_then(|(s, _)| *s);
                        (*file_id, rel_path.clone(), known_sz.unwrap_or(*bytes_sent), "completed", None)
                    }
                    FileSendOutcome::SkippedDuplicate { file_id, rel_path } => {
                        let known_sz = item_meta.get(file_id).and_then(|(s, _)| *s).unwrap_or(0);
                        (*file_id, rel_path.clone(), known_sz, "skipped_duplicate", None)
                    }
                    FileSendOutcome::Rejected {
                        file_id,
                        rel_path,
                        reason,
                    } => {
                        let known_sz = item_meta.get(file_id).and_then(|(s, _)| *s).unwrap_or(0);
                        (*file_id, rel_path.clone(), known_sz, "failed", Some(format!("{reason:?}")))
                    }
                    FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason,
                        ..
                    } => {
                        let known_sz = item_meta.get(file_id).and_then(|(s, _)| *s).unwrap_or(0);
                        (*file_id, rel_path.clone(), known_sz, "cancelled", Some(reason.clone()))
                    }
                    FileSendOutcome::Failed {
                        file_id,
                        rel_path,
                        error,
                    } => {
                        let known_sz = item_meta.get(file_id).and_then(|(s, _)| *s).unwrap_or(0);
                        (*file_id, rel_path.clone(), known_sz, "failed", Some(format!("{error:?}")))
                    }
                };
                let final_path = item_meta.get(&file_id).and_then(|(_, p)| p.clone());
                TransferHistoryRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    batch_id: batch_id.clone(),
                    peer_device_id: self.peer_device_id.clone(),
                    direction: "send".to_string(),
                    rel_path,
                    final_path,
                    size_bytes,
                    blake3_hex: None,
                    source,
                    destination,
                    status: status.to_string(),
                    error,
                    created_at_unix: crate::storage::db::now_unix(),
                }
            })
            .collect();
        let db_clone = self.db.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for rec in history_rows {
                let _ = db_clone.record_history(&rec);
            }
        })
        .await;

        Ok(BatchSendResult {
            batch_id,
            outcomes,
            destination,
            source,
        })
    }
}

struct ProgressEmitter {
    cb: Option<ProgressCallback>,
    file_id: u32,
    last_emitted: u64,
    emitted_any: bool,
    pending: Option<u64>,
    last_emit: Instant,
}

impl ProgressEmitter {
    fn new(cb: Option<ProgressCallback>, file_id: u32, initial: Option<u64>) -> Self {
        let mut emitter = Self {
            cb,
            file_id,
            last_emitted: 0,
            emitted_any: false,
            pending: None,
            last_emit: Instant::now()
                .checked_sub(PROGRESS_MIN_INTERVAL)
                .unwrap_or_else(Instant::now),
        };
        if let Some(v) = initial {
            emitter.update(v);
        }
        emitter
    }

    fn update(&mut self, value: u64) {
        if self.cb.is_none() {
            return;
        }
        self.pending = Some(value);
        self.maybe_emit(false);
    }

    fn maybe_emit(&mut self, force: bool) {
        let Some(cb) = self.cb.as_ref() else {
            self.pending = None;
            return;
        };
        let Some(value) = self.pending else {
            return;
        };
        let changed = !self.emitted_any || value != self.last_emitted;
        let due = changed
            && (force
                || self.last_emit.elapsed() >= PROGRESS_MIN_INTERVAL
                || value.abs_diff(self.last_emitted) >= PROGRESS_MIN_BYTES);
        if due {
            cb(self.file_id, value);
            self.last_emitted = value;
            self.emitted_any = true;
            self.last_emit = Instant::now();
            self.pending = None;
        }
    }
}

impl Drop for ProgressEmitter {
    fn drop(&mut self) {
        self.maybe_emit(true);
    }
}

/// Matches a tagged Pong to the outstanding Auto RTT probe and feeds transport RTT into Auto.
fn handle_rtt_pong(
    payload: &[u8],
    pending: &mut Option<(u64, Instant)>,
    rate: &SessionRateControl,
    now: Instant,
) -> Option<(Option<u64>, SpeedLimitSource)> {
    if payload.len() != 8 {
        return None;
    }
    let id = u64::from_be_bytes([
        payload[0], payload[1], payload[2], payload[3], payload[4], payload[5], payload[6],
        payload[7],
    ]);
    let (pending_id, sent_at) = (*pending)?;
    if pending_id != id {
        return None;
    }
    *pending = None;
    let rtt_ms = now
        .saturating_duration_since(sent_at)
        .as_millis()
        .min(u32::MAX as u128) as u32;
    rate.record_rtt_sample(rtt_ms, now)
}

#[derive(Debug)]
enum OutboundStop {
    Cancel(StreamCancelMsg),
    Failed(FileTransferError),
    Closed,
}

fn handle_outbound_event(
    ev: OutboundStreamEvent,
    inflight: &mut VecDeque<u32>,
    window: &mut usize,
) -> Result<(), OutboundStop> {
    match ev {
        OutboundStreamEvent::ChunkAck(ack) => {
            if !ack.ok {
                return Err(OutboundStop::Failed(FileTransferError::StorageIo {
                    message: format!("receiver rejected chunk {}", ack.chunk_idx),
                }));
            }
            *window = (ack.window_credit as usize).clamp(1, MAX_SEND_CHUNK_WINDOW);
            if let Some(pos) = inflight.iter().position(|idx| *idx == ack.chunk_idx) {
                // Auto congestion control intentionally does NOT sample ChunkAck latency.
                inflight.remove(pos);
            }
            Ok(())
        }
        OutboundStreamEvent::Cancel(c) => Err(OutboundStop::Cancel(c)),
        OutboundStreamEvent::FileDone(done) => {
            if done.ok {
                Ok(())
            } else {
                Err(OutboundStop::Failed(
                    done.error.unwrap_or(FileTransferError::HashMismatch),
                ))
            }
        }
        OutboundStreamEvent::FileAccept(_) => Ok(()),
    }
}

fn outcome_from_outbound_stop(
    file_id: u32,
    rel_path: String,
    stop: OutboundStop,
    ev_overflow: &AtomicBool,
    closed_reason: &str,
) -> FileSendOutcome {
    match stop {
        OutboundStop::Cancel(c) => FileSendOutcome::Cancelled {
            file_id,
            rel_path,
            reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
            shortfall_bytes: c.shortfall_bytes,
            reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
        },
        OutboundStop::Failed(error) => FileSendOutcome::Failed {
            file_id,
            rel_path,
            error,
        },
        OutboundStop::Closed => {
            let reason = if ev_overflow.load(Ordering::SeqCst) {
                "stream event queue overflowed (receiver flooded events)"
            } else {
                closed_reason
            };
            FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: reason.into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            }
        }
    }
}

async fn wait_abort_outcome(
    writer: &SessionWriter,
    stream_id: u32,
    file_id: u32,
    rel_path: String,
    abort: WaitAbort,
    waiting_for: &str,
) -> FileSendOutcome {
    match abort {
        WaitAbort::Cancelled => {
            send_cancel(
                writer,
                stream_id,
                CancelReason::UserCancelled,
                "cancelled by caller",
                None,
                None,
            )
            .await;
            FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "cancelled by caller".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            }
        }
        WaitAbort::Timeout => {
            let detail = format!("timed out waiting for {waiting_for}");
            send_cancel(
                writer,
                stream_id,
                CancelReason::Timeout,
                &detail,
                None,
                None,
            )
            .await;
            FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: detail,
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn send_single_stream(
    stream_id: u32,
    batch_id: String,
    item: SendItem,
    destination: ReceiveDestination,
    source: TransferSource,
    writer: SessionWriter,
    mut ev_rx: mpsc::Receiver<OutboundStreamEvent>,
    ev_overflow: Arc<AtomicBool>,
    slice_hook: Option<SliceHook>,
    cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
    progress_cb: Option<ProgressCallback>,
    rate: Arc<SessionRateControl>,
) -> FileSendOutcome {
    let file_id = item.file_id;
    let rel_path = item.rel_path.clone();

    let mut flags = 0u8;
    if item.total_size.is_none() {
        flags |= FLAG_UNKNOWN_SIZE;
    }
    if destination == ReceiveDestination::AgentInbox {
        flags |= FLAG_AGENT_INBOX;
    }
    if source == TransferSource::Mcp {
        flags |= FLAG_SOURCE_MCP;
    }

    let open = FileOpenMsg {
        batch_id,
        file_id,
        rel_path: item.rel_path,
        total_size: item.total_size,
        mime: item.mime,
        mtime_unix: None,
        dedup_hash: item.dedup_hash,
        destination,
        source,
    };
    let Ok(payload) = encode_cbor(&open) else {
        return FileSendOutcome::Failed {
            file_id,
            rel_path,
            error: FileTransferError::StorageIo {
                message: "encode FileOpen failed".into(),
            },
        };
    };
    if payload.len() > MAX_FRAME_PAYLOAD_LEN {
        return FileSendOutcome::Failed {
            file_id,
            rel_path,
            error: FileTransferError::PathRejected {
                message: "FileOpen metadata exceeds single-frame limit".into(),
            },
        };
    }
    // Send FileOpen on ctrl_tx so it shares FIFO ordering with StreamCancel and precedes DataSlice.
    if writer
        .send_ctrl(Frame::new(FrameType::FileOpen, stream_id, payload).with_flags(flags))
        .await
        .is_err()
    {
        return FileSendOutcome::Cancelled {
            file_id,
            rel_path,
            reason: "session closed".into(),
            shortfall_bytes: None,
            reclaimable_orphan_bytes: None,
        };
    }

    let accept = match recv_stream_event_with_timeout(&mut ev_rx, FILE_ACCEPT_TIMEOUT, cancel_flag.as_deref()).await {
        Ok(Some(OutboundStreamEvent::FileAccept(a))) => a,
        Ok(Some(OutboundStreamEvent::Cancel(c))) => {
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                shortfall_bytes: c.shortfall_bytes,
                reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
            };
        }
        Err(WaitAbort::Cancelled) => {
            send_cancel(
                &writer,
                stream_id,
                CancelReason::UserCancelled,
                "cancelled by caller",
                None,
                None,
            )
            .await;
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "cancelled by caller".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }
        Err(WaitAbort::Timeout) => {
            send_cancel(
                &writer,
                stream_id,
                CancelReason::Timeout,
                "timed out waiting for FileAccept",
                None,
                None,
            )
            .await;
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "timed out waiting for FileAccept".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }
        _ => {
            let reason = if ev_overflow.load(Ordering::SeqCst) {
                "stream event queue overflowed (receiver flooded events)"
            } else {
                "no FileAccept received"
            };
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: reason.into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }
    };

    let (verified_bitmap, resumed_bytes) = match accept {
        FileAcceptMsg::AcceptNew => (Vec::new(), 0u64),
        FileAcceptMsg::Resume {
            verified_chunks,
            already_written_bytes,
        } => {
            let clamped = item
                .total_size
                .map_or(already_written_bytes, |ts| already_written_bytes.min(ts));
            (verified_chunks, clamped)
        }
        FileAcceptMsg::SkipDuplicate => {
            return FileSendOutcome::SkippedDuplicate { file_id, rel_path };
        }
        FileAcceptMsg::Reject { reason } => {
            return FileSendOutcome::Rejected {
                file_id,
                rel_path,
                reason,
            };
        }
    };

    // Stream logical 1 MiB chunks split into exact 32 KiB slices (32 slices per full chunk).
    let mut file_hasher = StreamHasher::new();
    let mut total_bytes = 0u64;
    // `bytes_sent` tracks wire bytes transmitted on this attempt; `progress_bytes` tracks cumulative file progress.
    let mut bytes_sent = 0u64;
    let mut progress_bytes = resumed_bytes;
    let mut progress = ProgressEmitter::new(
        progress_cb,
        file_id,
        if resumed_bytes > 0 {
            Some(resumed_bytes)
        } else {
            None
        },
    );
    let mut chunk_idx = 0u32;

    let mut chunk_buf = vec![0u8; CHUNK_SIZE];
    let mut file_reader = match &item.source {
        SendSource::Path(p) => match std::fs::File::open(p) {
            Ok(f) => Some(f),
            Err(e) => {
                send_cancel(
                    &writer,
                    stream_id,
                    CancelReason::ProtocolError,
                    &e.to_string(),
                    None,
                    None,
                )
                .await;
                return FileSendOutcome::Failed {
                    file_id,
                    rel_path,
                    error: FileTransferError::StorageIo {
                        message: e.to_string(),
                    },
                };
            }
        },
        _ => None,
    };
    let mut mem_offset = 0usize;
    let mut inflight: VecDeque<u32> = VecDeque::new();
    let mut window: usize = MAX_SEND_CHUNK_WINDOW;

    loop {
        if cancel_flag
            .as_ref()
            .is_some_and(|f| f.load(Ordering::SeqCst))
        {
            send_cancel(
                &writer,
                stream_id,
                CancelReason::UserCancelled,
                "cancelled by caller",
                None,
                None,
            )
            .await;
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "cancelled by caller".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }

        // Drain already-arrived outbound events before deciding our next step.
        while let Ok(ev) = ev_rx.try_recv() {
            if let Err(stop) = handle_outbound_event(ev, &mut inflight, &mut window) {
                return outcome_from_outbound_stop(
                    file_id,
                    rel_path,
                    stop,
                    &ev_overflow,
                    "connection closed waiting for chunk ack",
                );
            }
        }

        // Sliding window: never keep more than `window` chunks unacknowledged.
        while inflight.len() >= window {
            match recv_stream_event_with_timeout(&mut ev_rx, CHUNK_ACK_TIMEOUT, cancel_flag.as_deref())
                .await
            {
                Ok(Some(ev)) => {
                    if let Err(stop) = handle_outbound_event(ev, &mut inflight, &mut window) {
                        return outcome_from_outbound_stop(
                            file_id,
                            rel_path,
                            stop,
                            &ev_overflow,
                            "connection closed waiting for chunk ack",
                        );
                    }
                }
                Ok(None) => {
                    return outcome_from_outbound_stop(
                        file_id,
                        rel_path,
                        OutboundStop::Closed,
                        &ev_overflow,
                        "connection closed waiting for chunk ack",
                    );
                }
                Err(abort) => {
                    return wait_abort_outcome(
                        &writer,
                        stream_id,
                        file_id,
                        rel_path,
                        abort,
                        "ChunkAck",
                    )
                    .await;
                }
            }
        }

        let n = match &item.source {
            SendSource::Path(_) => {
                let mut f = file_reader.take().unwrap();
                let mut buf = std::mem::take(&mut chunk_buf);
                let (f_back, buf_back, read_res) =
                    match tokio::task::spawn_blocking(move || {
                        let r = read_full_chunk_sync(&mut f, &mut buf);
                        (f, buf, r)
                    })
                    .await
                    {
                        Ok(t) => t,
                        Err(e) => {
                            send_cancel(
                                &writer,
                                stream_id,
                                CancelReason::ProtocolError,
                                &e.to_string(),
                                None,
                                None,
                            )
                            .await;
                            return FileSendOutcome::Failed {
                                file_id,
                                rel_path,
                                error: FileTransferError::StorageIo {
                                    message: e.to_string(),
                                },
                            };
                        }
                    };
                file_reader = Some(f_back);
                chunk_buf = buf_back;
                match read_res {
                    Ok(n) => n,
                    Err(e) => {
                        send_cancel(
                            &writer,
                            stream_id,
                            CancelReason::ProtocolError,
                            &e.to_string(),
                            None,
                            None,
                        )
                        .await;
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
            SendSource::OpenFile { file } => {
                let file_arc = file.clone();
                let mut buf = std::mem::take(&mut chunk_buf);
                let (buf_back, read_res) = match tokio::task::spawn_blocking(move || {
                    let mut f = file_arc.lock().unwrap();
                    let r = read_full_chunk_sync(&mut f, &mut buf);
                    (buf, r)
                })
                .await
                {
                    Ok(t) => t,
                    Err(e) => {
                        send_cancel(
                            &writer,
                            stream_id,
                            CancelReason::ProtocolError,
                            &e.to_string(),
                            None,
                            None,
                        )
                        .await;
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                };
                chunk_buf = buf_back;
                match read_res {
                    Ok(n) => n,
                    Err(e) => {
                        send_cancel(
                            &writer,
                            stream_id,
                            CancelReason::ProtocolError,
                            &e.to_string(),
                            None,
                            None,
                        )
                        .await;
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
            SendSource::Bytes(data) => {
                if mem_offset >= data.len() {
                    0
                } else {
                    let take = (data.len() - mem_offset).min(CHUNK_SIZE);
                    chunk_buf[..take].copy_from_slice(&data[mem_offset..mem_offset + take]);
                    mem_offset += take;
                    take
                }
            }
            SendSource::UnknownStream { reader } => {
                let mut guard = reader.lock().await;
                match read_full_chunk_async(guard.as_mut(), &mut chunk_buf).await {
                    Ok(n) => n,
                    Err(e) => {
                        send_cancel(
                            &writer,
                            stream_id,
                            CancelReason::ProtocolError,
                            &e.to_string(),
                            None,
                            None,
                        )
                        .await;
                        return FileSendOutcome::Failed {
                            file_id,
                            rel_path,
                            error: FileTransferError::StorageIo {
                                message: e.to_string(),
                            },
                        };
                    }
                }
            }
        };

        if n == 0 {
            break;
        }

        file_hasher.update(&chunk_buf[..n]);
        total_bytes = total_bytes.saturating_add(n as u64);

        if bitmap_get(&verified_bitmap, chunk_idx) {
            chunk_idx += 1;
            continue;
        }

        // Send slices of exact 32 KiB (32 slices = 1 MiB).
        let mut slice_offset = 0usize;
        while slice_offset < n {
            // Check asynchronously for early cancel / disk_full / acks from earlier chunks.
            while let Ok(ev) = ev_rx.try_recv() {
                if let Err(stop) = handle_outbound_event(ev, &mut inflight, &mut window) {
                    return outcome_from_outbound_stop(
                        file_id,
                        rel_path,
                        stop,
                        &ev_overflow,
                        "connection closed waiting for chunk ack",
                    );
                }
            }

            if cancel_flag
                .as_ref()
                .is_some_and(|f| f.load(Ordering::SeqCst))
            {
                send_cancel(
                    &writer,
                    stream_id,
                    CancelReason::UserCancelled,
                    "cancelled by caller",
                    None,
                    None,
                )
                .await;
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "cancelled by caller".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }

            let take = (n - slice_offset).min(SLICE_SIZE);
            if let Some(ref hook) = slice_hook {
                if !hook(file_id, chunk_idx, slice_offset as u32) {
                    return FileSendOutcome::Cancelled {
                        file_id,
                        rel_path,
                        reason: "fault injected drop".into(),
                        shortfall_bytes: None,
                        reclaimable_orphan_bytes: None,
                    };
                }
            }

            // Dual-end rate limit: pace payload bytes through the shared token bucket.
            rate.limiter().acquire(take as u64).await;

            let payload = encode_data_slice(
                chunk_idx,
                slice_offset as u32,
                &chunk_buf[slice_offset..slice_offset + take],
            );
            if writer
                .send_data(Frame::new(FrameType::DataSlice, stream_id, payload).with_flags(flags))
                .await
                .is_err()
            {
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "connection dropped".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            slice_offset += take;
            bytes_sent = bytes_sent.saturating_add(take as u64);
            progress_bytes = progress_bytes.saturating_add(take as u64);
            if let Some(ts) = item.total_size {
                progress_bytes = progress_bytes.min(ts);
            }
            progress.update(progress_bytes);
        }

        let mut ch = StreamHasher::new();
        ch.update(&chunk_buf[..n]);
        let chunk_digest = ch.finalize();
        if writer
            .send_data(Frame::new(
                FrameType::ChunkDone,
                stream_id,
                encode_chunk_done(chunk_idx, n as u32, &chunk_digest),
            ))
            .await
            .is_err()
        {
            return FileSendOutcome::Cancelled {
                file_id,
                rel_path,
                reason: "connection dropped".into(),
                shortfall_bytes: None,
                reclaimable_orphan_bytes: None,
            };
        }
        inflight.push_back(chunk_idx);
        chunk_idx += 1;
    }

    // Only send StreamEof after every in-flight chunk has been acknowledged ok.
    while !inflight.is_empty() {
        match recv_stream_event_with_timeout(&mut ev_rx, CHUNK_ACK_TIMEOUT, cancel_flag.as_deref()).await {
            Ok(Some(ev)) => {
                if let Err(stop) = handle_outbound_event(ev, &mut inflight, &mut window) {
                    return outcome_from_outbound_stop(
                        file_id,
                        rel_path,
                        stop,
                        &ev_overflow,
                        "connection closed waiting for chunk ack",
                    );
                }
            }
            Ok(None) => {
                return outcome_from_outbound_stop(
                    file_id,
                    rel_path,
                    OutboundStop::Closed,
                    &ev_overflow,
                    "connection closed waiting for chunk ack",
                );
            }
            Err(abort) => {
                return wait_abort_outcome(&writer, stream_id, file_id, rel_path, abort, "ChunkAck")
                    .await;
            }
        }
    }

    let file_digest = file_hasher.finalize();
    if writer
        .send_data(Frame::new(
            FrameType::StreamEof,
            stream_id,
            encode_stream_eof(total_bytes, &file_digest),
        ))
        .await
        .is_err()
    {
        return FileSendOutcome::Cancelled {
            file_id,
            rel_path,
            reason: "connection dropped before EOF".into(),
            shortfall_bytes: None,
            reclaimable_orphan_bytes: None,
        };
    }

    loop {
        match recv_stream_event_with_timeout(&mut ev_rx, FILE_DONE_TIMEOUT, cancel_flag.as_deref()).await {
            Ok(Some(OutboundStreamEvent::FileDone(done))) => {
                if done.ok {
                    return FileSendOutcome::Completed {
                        file_id,
                        rel_path,
                        final_name: done.final_name.unwrap_or_default(),
                        bytes_sent,
                    };
                } else {
                    return FileSendOutcome::Failed {
                        file_id,
                        rel_path,
                        error: done.error.unwrap_or(FileTransferError::HashMismatch),
                    };
                }
            }
            Ok(Some(OutboundStreamEvent::Cancel(c))) => {
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: c.detail.unwrap_or_else(|| format!("{:?}", c.reason)),
                    shortfall_bytes: c.shortfall_bytes,
                    reclaimable_orphan_bytes: c.reclaimable_orphan_bytes,
                };
            }
            Ok(None) => {
                let reason = if ev_overflow.load(Ordering::SeqCst) {
                    "stream event queue overflowed (receiver flooded events)"
                } else {
                    "connection closed waiting for FileDone"
                };
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: reason.into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            Err(WaitAbort::Cancelled) => {
                send_cancel(
                    &writer,
                    stream_id,
                    CancelReason::UserCancelled,
                    "cancelled by caller",
                    None,
                    None,
                )
                .await;
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "cancelled by caller".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            Err(WaitAbort::Timeout) => {
                send_cancel(
                    &writer,
                    stream_id,
                    CancelReason::Timeout,
                    "timed out waiting for FileDone",
                    None,
                    None,
                )
                .await;
                return FileSendOutcome::Cancelled {
                    file_id,
                    rel_path,
                    reason: "timed out waiting for FileDone".into(),
                    shortfall_bytes: None,
                    reclaimable_orphan_bytes: None,
                };
            }
            _ => {}
        }
    }
}

fn read_full_chunk_sync(file: &mut std::fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

async fn read_full_chunk_async(
    reader: &mut (dyn AsyncRead + Unpin + Send),
    buf: &mut [u8],
) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    Ok(filled)
}

/// Optional helper to compute file SHA/BLAKE3 for sender dedup hints.
pub fn compute_file_blake3(path: &std::path::Path) -> std::io::Result<[u8; 32]> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(0))?;
    let mut hasher = StreamHasher::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize())
}

enum WaitAbort {
    Cancelled,
    Timeout,
}

async fn recv_stream_event_with_timeout(
    ev_rx: &mut mpsc::Receiver<OutboundStreamEvent>,
    total_timeout: Duration,
    cancel_flag: Option<&AtomicBool>,
) -> Result<Option<OutboundStreamEvent>, WaitAbort> {
    let deadline = Instant::now() + total_timeout;
    loop {
        if cancel_flag.is_some_and(|f| f.load(Ordering::SeqCst)) {
            return Err(WaitAbort::Cancelled);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(WaitAbort::Timeout);
        }
        let step = (deadline - now).min(Duration::from_millis(500));
        match tokio::time::timeout(step, ev_rx.recv()).await {
            Ok(ev) => return Ok(ev),
            Err(_) => continue,
        }
    }
}

async fn dispatch_stream_event(
    stream_waiters: &Arc<Mutex<HashMap<u32, StreamWaiterEntry>>>,
    writer: &SessionWriter,
    stream_id: u32,
    ev: OutboundStreamEvent,
) -> bool {
    let entry_opt = stream_waiters.lock().await.get(&stream_id).cloned();
    let Some((tx, ov_flag)) = entry_opt else {
        return false;
    };
    match tx.try_send(ev) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            tracing::warn!("stream {stream_id} event queue full; cancelling stream to prevent HOL deadlock");
            ov_flag.store(true, Ordering::SeqCst);
            stream_waiters.lock().await.remove(&stream_id);
            send_cancel(
                writer,
                stream_id,
                CancelReason::ProtocolError,
                "receiver flooded stream event queue",
                None,
                None,
            )
            .await;
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            stream_waiters.lock().await.remove(&stream_id);
            false
        }
    }
}

fn record_cancelled_stream(cancelled: &mut HashMap<u32, Instant>, stream_id: u32) {
    let now = Instant::now();
    cancelled.retain(|_, ts| now.duration_since(*ts) < CANCELLED_STREAM_TTL);
    if cancelled.len() >= CANCELLED_STREAM_CAP {
        if let Some(oldest) = cancelled.iter().min_by_key(|(_, ts)| *ts).map(|(k, _)| *k) {
            cancelled.remove(&oldest);
        }
    }
    cancelled.insert(stream_id, now);
}

#[allow(clippy::too_many_arguments)]
async fn handle_file_open(
    peer_device_id: &str,
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    db: &StateDb,
    storage: &Arc<dyn ReceiveStorage>,
    ledger: &VolumeSpaceLedger,
    accepted_batches: &AcceptedBatches,
    superseded: &AtomicBool,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
    cancelled_streams: &mut HashMap<u32, Instant>,
) {
    // Drop late FileOpen if StreamCancel arrived first (tombstone check).
    let now = Instant::now();
    cancelled_streams.retain(|_, ts| now.duration_since(*ts) < CANCELLED_STREAM_TTL);
    if cancelled_streams.remove(&stream_id).is_some() {
        return;
    }

    let Ok(open) = decode_cbor::<FileOpenMsg>(payload) else {
        return;
    };
    let send_accept = |msg: FileAcceptMsg| {
        let w = writer.clone();
        async move {
            match encode_cbor(&msg) {
                Ok(p) if p.len() <= MAX_FRAME_PAYLOAD_LEN => {
                    let _ = w
                        .send_ctrl(Frame::new(FrameType::FileAccept, stream_id, p))
                        .await;
                }
                Ok(p) => {
                    tracing::error!(
                        "FileAccept payload ({} bytes) exceeds MAX_FRAME_PAYLOAD_LEN ({MAX_FRAME_PAYLOAD_LEN}) on stream {stream_id}",
                        p.len()
                    );
                }
                Err(e) => {
                    tracing::error!("failed to encode FileAccept on stream {stream_id}: {e}");
                }
            }
        }
    };

    // Enforce live receive policy on every FileOpen before touching storage or dedup.
    if let Err((reason, detail)) = check_receive_policy(db, peer_device_id) {
        tracing::info!(
            "blocking FileOpen batch={} stream={stream_id} from {}: {detail}",
            open.batch_id,
            peer_device_id
        );
        send_accept(FileAcceptMsg::Reject { reason }).await;
        return;
    }

    // Reject offerless FileOpen whose batch_id was never accepted via TransferOffer.
    if !accepted_batches.contains(&open.batch_id) {
        tracing::info!(
            "rejecting offerless FileOpen batch={} stream={stream_id} from {}",
            open.batch_id,
            peer_device_id
        );
        send_accept(FileAcceptMsg::Reject {
            reason: RejectReason::PolicyBlocked,
        })
        .await;
        return;
    }

    // Reject duplicate open on an active stream_id and enforce receiver concurrency cap.
    if incoming_streams.contains_key(&stream_id) {
        send_accept(FileAcceptMsg::Reject {
            reason: RejectReason::InvalidPath {
                message: format!("stream {stream_id} is already open"),
            },
        })
        .await;
        return;
    }
    if incoming_streams.len() >= MAX_INFLIGHT_STREAMS {
        send_accept(FileAcceptMsg::Reject {
            reason: RejectReason::StorageUnavailable {
                message: format!("too many concurrent incoming streams (max {MAX_INFLIGHT_STREAMS})"),
            },
        })
        .await;
        return;
    }

    if open.total_size.is_some_and(|s| s > MAX_SAFE_FILE_SIZE_BYTES) {
        send_accept(FileAcceptMsg::Reject {
            reason: RejectReason::InvalidPath {
                message: "declared file size exceeds protocol safety limit".to_string(),
            },
        })
        .await;
        return;
    }

    let safe_rel = match sanitize_relative_path(&open.rel_path) {
        Ok(p) => p,
        Err(e) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::InvalidPath {
                    message: truncate_control_detail(&e.to_string()),
                },
            })
            .await;
            return;
        }
    };

    // Enforce hard isolation: ReceiveDestination::Default may never target `agent-inbox/`.
    if open.destination == ReceiveDestination::Default && is_reserved_agent_inbox_segment(&safe_rel)
    {
        send_accept(FileAcceptMsg::Reject {
            reason: RejectReason::InvalidPath {
                message: "destination 'default' cannot write into reserved 'agent-inbox/' directory"
                    .to_string(),
            },
        })
        .await;
        return;
    }

    if let Some(ref dedup_hash) = open.dedup_hash {
        if storage
            .find_duplicate(open.destination, dedup_hash)
            .await
            .unwrap_or(false)
        {
            send_accept(FileAcceptMsg::SkipDuplicate).await;
            return;
        }
    }

    let resume = match storage
        .probe_resume_for_peer(
            peer_device_id,
            &open.batch_id,
            open.file_id,
            open.destination,
            &safe_rel,
            open.total_size,
        )
        .await
    {
        Ok(r) => r,
        Err(e @ (StorageError::SymlinkDetected(_) | StorageError::PathRejected(_))) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::InvalidPath {
                    message: truncate_control_detail(&e.to_string()),
                },
            })
            .await;
            return;
        }
        Err(_) => None,
    };

    // Ensure the CBOR-encoded Resume bitmap fits in a single frame; otherwise restart cleanly
    // with AcceptNew so the sender never hangs waiting on a dropped FileAccept frame.
    let resume = match resume {
        Some(r) => {
            let candidate = FileAcceptMsg::Resume {
                verified_chunks: r.verified_chunks.clone(),
                already_written_bytes: r.already_written_bytes,
            };
            match encode_cbor(&candidate) {
                Ok(p) if p.len() <= MAX_FRAME_PAYLOAD_LEN => Some(r),
                Ok(p) => {
                    tracing::warn!(
                        "resume bitmap CBOR payload ({} bytes) exceeds frame limit ({MAX_FRAME_PAYLOAD_LEN}); restarting stream cleanly",
                        p.len()
                    );
                    None
                }
                Err(e) => {
                    tracing::warn!("failed to encode resume bitmap ({e}); restarting stream cleanly");
                    None
                }
            }
        }
        None => None,
    };
    let already_written_bytes = resume.as_ref().map_or(0, |r| r.already_written_bytes);

    let space_info = match storage.query_space() {
        Ok(i) => i,
        Err(e) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::StorageUnavailable {
                    message: truncate_control_detail(&e.to_string()),
                },
            })
            .await;
            return;
        }
    };
    let orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
    let reservation = match ledger.reserve(
        &space_info,
        &SpaceRequest {
            total_size: open.total_size,
            already_written_bytes,
            is_duplicate_skip: false,
        },
        orphans,
    ) {
        Ok(r) => r,
        Err(rej) => {
            send_accept(FileAcceptMsg::Reject {
                reason: RejectReason::DiskFull {
                    shortfall_bytes: rej.shortfall_bytes,
                    available_bytes: rej.available_bytes,
                    required_bytes: rej.required_bytes,
                    reclaimable_orphan_bytes: rej.reclaimable_orphan_bytes,
                },
            })
            .await;
            return;
        }
    };

    let spec = FileOpenSpec {
        batch_id: open.batch_id.clone(),
        file_id: open.file_id,
        safe_rel_path: safe_rel,
        total_size: open.total_size,
        destination: open.destination,
        dedup_hash: open.dedup_hash,
        resume_existing: resume.is_some(),
    };
    let sink = match storage.open_sink_for_peer(peer_device_id, spec, reservation).await {
        Ok(s) => s,
        Err(e) => {
            let reason = match e {
                StorageError::SymlinkDetected(m) | StorageError::PathRejected(m) => {
                    RejectReason::InvalidPath {
                        message: truncate_control_detail(&m),
                    }
                }
                other => RejectReason::StorageUnavailable {
                    message: truncate_control_detail(&other.to_string()),
                },
            };
            send_accept(FileAcceptMsg::Reject { reason }).await;
            return;
        }
    };

    // If session was superseded while opening the sink, abort immediately without replying FileAccept.
    if superseded.load(Ordering::SeqCst) {
        let _ = sink.abort(true).await;
        return;
    }

    let reply = if let Some(r) = resume {
        FileAcceptMsg::Resume {
            verified_chunks: r.verified_chunks,
            already_written_bytes: r.already_written_bytes,
        }
    } else {
        FileAcceptMsg::AcceptNew
    };

    incoming_streams.insert(
        stream_id,
        IncomingStream {
            sink,
            batch_id: open.batch_id,
            file_id: open.file_id,
            rel_path: open.rel_path,
            destination: open.destination,
            source: open.source,
            expected_total_size: open.total_size,
            is_unknown_size: open.total_size.is_none(),
            bytes_since_space_check: 0,
            volume_key: space_info.volume_key,
        },
    );
    send_accept(reply).await;
}

async fn handle_data_slice(
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    storage: &Arc<dyn ReceiveStorage>,
    ledger: &VolumeSpaceLedger,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((chunk_idx, slice_offset, data)) = decode_data_slice(payload) else {
        return;
    };
    if data.len() > SLICE_SIZE || (slice_offset as usize).saturating_add(data.len()) > CHUNK_SIZE {
        if let Some(st) = incoming_streams.remove(&stream_id) {
            let _ = st.sink.abort(false).await;
            send_cancel(writer, stream_id, CancelReason::ProtocolError, "slice out of bounds", None, None).await;
        }
        return;
    }

    let Some(st) = incoming_streams.get_mut(&stream_id) else {
        return;
    };

    let end_opt = (chunk_idx as u64)
        .checked_mul(CHUNK_SIZE as u64)
        .and_then(|o| o.checked_add(slice_offset as u64))
        .and_then(|o| o.checked_add(data.len() as u64));
    if end_opt.is_none_or(|e| e > MAX_SAFE_FILE_SIZE_BYTES) {
        let st = incoming_streams.remove(&stream_id).unwrap();
        let _ = st.sink.abort(false).await;
        send_cancel(
            writer,
            stream_id,
            CancelReason::ProtocolError,
            "data slice exceeds protocol safe file size",
            None,
            None,
        )
        .await;
        return;
    }

    if let Some(expected) = st.expected_total_size {
        if end_opt.is_none_or(|e| e > expected) {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            send_cancel(
                writer,
                stream_id,
                CancelReason::ProtocolError,
                "data slice exceeds declared file size",
                None,
                None,
            )
            .await;
            return;
        }
    }

    if let Err(e) = st.sink.write_slice(chunk_idx, slice_offset, data).await {
        let st = incoming_streams.remove(&stream_id).unwrap();
        let _ = st.sink.abort(false).await;
        let (reason, shortfall, orphans) = match &e {
            StorageError::DiskFull {
                shortfall_bytes,
                reclaimable_orphan_bytes,
                ..
            } => (
                CancelReason::DiskFull,
                Some(*shortfall_bytes),
                Some(*reclaimable_orphan_bytes),
            ),
            StorageError::Io(io_err) if is_disk_full_io_error(io_err) => (
                CancelReason::DiskFull,
                Some(0),
                Some(storage.reclaimable_orphan_bytes().unwrap_or(0)),
            ),
            StorageError::PathRejected(_)
            | StorageError::SizeMismatch { .. }
            | StorageError::SymlinkDetected(_) => (CancelReason::ProtocolError, None, None),
            _ => (CancelReason::ProtocolError, None, None),
        };
        send_cancel(writer, stream_id, reason, &e.to_string(), shortfall, orphans).await;
        return;
    }

    // Periodic disk-headroom guard every 16 MiB for `UNKNOWN_SIZE` streams.
    if st.is_unknown_size {
        st.bytes_since_space_check = st.bytes_since_space_check.saturating_add(data.len() as u64);
        if st.bytes_since_space_check >= UNKNOWN_SIZE_RECHECK_INTERVAL_BYTES {
            st.bytes_since_space_check = 0;
            // Exclude this stream's own remaining reservation so free space isn't double-counted.
            let other_reserved = ledger
                .reserved_for(&st.volume_key)
                .saturating_sub(st.sink.own_reserved_bytes());
            if let Err(rej) = storage.check_unknown_stream_headroom(other_reserved) {
                let st = incoming_streams.remove(&stream_id).unwrap();
                // Abort and delete the active stream's temp file FIRST so orphan count
                // reflects only pre-existing orphan staging files.
                let _ = st.sink.abort(false).await;
                let orphans = storage.reclaimable_orphan_bytes().unwrap_or(0);
                send_cancel(
                    writer,
                    stream_id,
                    CancelReason::DiskFull,
                    "unknown-size stream crossed safety watermark",
                    Some(rej.shortfall_bytes),
                    Some(orphans),
                )
                .await;
            }
        }
    }
}

async fn handle_chunk_done(
    stream_id: u32,
    payload: &[u8],
    writer: &SessionWriter,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((chunk_idx, chunk_len, expected_digest)) = decode_chunk_done(payload) else {
        return;
    };
    let Some(st) = incoming_streams.get_mut(&stream_id) else {
        return;
    };
    if (chunk_len as usize) > CHUNK_SIZE {
        let st = incoming_streams.remove(&stream_id).unwrap();
        let _ = st.sink.abort(false).await;
        send_cancel(
            writer,
            stream_id,
            CancelReason::ProtocolError,
            "chunk_len exceeds CHUNK_SIZE",
            None,
            None,
        )
        .await;
        return;
    }
    if let Some(expected) = st.expected_total_size {
        let end = (chunk_idx as u64)
            .checked_mul(CHUNK_SIZE as u64)
            .and_then(|o| o.checked_add(chunk_len as u64));
        if end.is_none_or(|e| e > expected) {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            send_cancel(
                writer,
                stream_id,
                CancelReason::ProtocolError,
                "chunk_done exceeds declared file size",
                None,
                None,
            )
            .await;
            return;
        }
    }
    match st.sink.commit_chunk(chunk_idx, chunk_len, &expected_digest).await {
        Ok(()) => {
            let ack = ChunkAckMsg {
                chunk_idx,
                ok: true,
                window_credit: 4,
            };
            if let Ok(p) = encode_cbor(&ack) {
                let _ = writer
                    .send_ctrl(Frame::new(FrameType::ChunkAck, stream_id, p))
                    .await;
            }
        }
        Err(StorageError::ChunkHashMismatch(_)) => {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            let done = FileDoneMsg {
                ok: false,
                error: Some(FileTransferError::ChunkHashMismatch { chunk_idx }),
                final_name: None,
                bytes_received: 0,
            };
            if let Ok(p) = encode_cbor(&done) {
                let _ = writer
                    .send_ctrl(Frame::new(FrameType::FileDone, stream_id, p))
                    .await;
            }
        }
        Err(e) => {
            let st = incoming_streams.remove(&stream_id).unwrap();
            let _ = st.sink.abort(false).await;
            let (reason, shortfall, orphans) = match &e {
                StorageError::DiskFull {
                    shortfall_bytes,
                    reclaimable_orphan_bytes,
                    ..
                } => (
                    CancelReason::DiskFull,
                    Some(*shortfall_bytes),
                    Some(*reclaimable_orphan_bytes),
                ),
                StorageError::Io(io_err) if is_disk_full_io_error(io_err) => {
                    (CancelReason::DiskFull, Some(0), None)
                }
                _ => (CancelReason::ProtocolError, None, None),
            };
            send_cancel(writer, stream_id, reason, &e.to_string(), shortfall, orphans).await;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_stream_eof(
    stream_id: u32,
    payload: &[u8],
    peer_device_id: &str,
    writer: &SessionWriter,
    db: &StateDb,
    events: &broadcast::Sender<NodeEvent>,
    finalize_sem: &Arc<Semaphore>,
    incoming_streams: &mut HashMap<u32, IncomingStream>,
) {
    let Ok((final_total_size, expected_digest)) = decode_stream_eof(payload) else {
        return;
    };
    let Some(st) = incoming_streams.remove(&stream_id) else {
        return;
    };
    let writer = writer.clone();
    let db = db.clone();
    let events = events.clone();
    let peer_device_id = peer_device_id.to_string();
    let sem = finalize_sem.clone();

    // Run final whole-file BLAKE3 verification, rename, and SQLite writes off the session
    // reader loop with bounded concurrency so large files never starve keepalives or Tokio workers.
    tokio::spawn(async move {
        let Ok(_permit) = sem.acquire_owned().await else {
            let _ = st.sink.abort(true).await;
            return;
        };
        let batch_id = st.batch_id;
        let file_id = st.file_id;
        let rel_path = st.rel_path;
        let destination = st.destination;
        let source = st.source;

        let done = match st.sink.finalize(final_total_size, &expected_digest).await {
            Ok(fin) => {
                let digest_hex = to_hex(&fin.file_digest);
                let final_path_str = fin.final_path.to_string_lossy().to_string();
                let bytes_received = fin.bytes_received;
                let db_clone = db.clone();
                let batch_for_db = batch_id.clone();
                let peer_for_db = peer_device_id.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = db_clone.record_dedup(
                        destination,
                        &digest_hex,
                        &final_path_str,
                        bytes_received,
                    );
                    let _ = db_clone.record_history(&crate::storage::db::TransferHistoryRecord {
                        id: uuid::Uuid::new_v4().to_string(),
                        batch_id: batch_for_db,
                        peer_device_id: peer_for_db,
                        direction: "recv".to_string(),
                        rel_path,
                        final_path: Some(final_path_str),
                        size_bytes: bytes_received,
                        blake3_hex: Some(digest_hex),
                        source,
                        destination,
                        status: "completed".to_string(),
                        error: None,
                        created_at_unix: crate::storage::db::now_unix(),
                    });
                })
                .await;
                let _ = events.send(NodeEvent::FileReceived {
                    peer_device_id,
                    batch_id,
                    file_id,
                    final_path: fin.final_path,
                    final_name: fin.final_name.clone(),
                    bytes_received: fin.bytes_received,
                    destination,
                    source,
                });
                FileDoneMsg {
                    ok: true,
                    error: None,
                    final_name: Some(fin.final_name),
                    bytes_received: fin.bytes_received,
                }
            }
            Err(e) => {
                let err = match e {
                    StorageError::FileHashMismatch => FileTransferError::HashMismatch,
                    StorageError::SizeMismatch { .. } => FileTransferError::SizeMismatch,
                    StorageError::SymlinkDetected(m) | StorageError::PathRejected(m) => {
                        FileTransferError::PathRejected {
                            message: truncate_control_detail(&m),
                        }
                    }
                    other => FileTransferError::StorageIo {
                        message: truncate_control_detail(&other.to_string()),
                    },
                };
                FileDoneMsg {
                    ok: false,
                    error: Some(err),
                    final_name: None,
                    bytes_received: 0,
                }
            }
        };
        if let Ok(p) = encode_cbor(&done) {
            let _ = writer
                .send_ctrl(Frame::new(FrameType::FileDone, stream_id, p))
                .await;
        }
    });
}

async fn send_cancel(
    writer: &SessionWriter,
    stream_id: u32,
    reason: CancelReason,
    detail: &str,
    shortfall_bytes: Option<u64>,
    reclaimable_orphan_bytes: Option<u64>,
) {
    let msg = StreamCancelMsg {
        reason,
        detail: Some(truncate_control_detail(detail)),
        shortfall_bytes,
        reclaimable_orphan_bytes,
    };
    if let Ok(p) = encode_cbor(&msg) {
        let _ = writer
            .send_ctrl(Frame::new(FrameType::StreamCancel, stream_id, p))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_rate_window_limits_commands_and_pointer_frames() {
        let t0 = Instant::now();
        let mut lim = RemoteRateWindow::new(t0);
        for i in 0..REMOTE_CMD_RATE_LIMIT_PER_SEC {
            assert!(lim.allow_cmd(t0 + Duration::from_millis(i as u64)), "cmd {i}");
        }
        assert!(!lim.allow_cmd(t0 + Duration::from_millis(500)));
        for i in 0..REMOTE_POINTER_RATE_LIMIT_PER_SEC {
            assert!(
                lim.allow_pointer(t0 + Duration::from_millis(i as u64)),
                "pointer {i}"
            );
        }
        assert!(!lim.allow_pointer(t0 + Duration::from_millis(900)));
        // New one-second window resets both counters.
        let t1 = t0 + Duration::from_secs(1);
        assert!(lim.allow_cmd(t1));
        assert!(lim.allow_pointer(t1));
    }

    #[test]
    fn truncate_control_detail_bounds_oversized_messages() {
        let huge = "界".repeat(25_000); // 75 KB UTF-8
        let truncated = truncate_control_detail(&huge);
        assert!(truncated.chars().count() <= MAX_CONTROL_DETAIL_CHARS + 3);
        let msg = StreamCancelMsg {
            reason: CancelReason::ProtocolError,
            detail: Some(truncated),
            shortfall_bytes: None,
            reclaimable_orphan_bytes: None,
        };
        assert!(encode_cbor(&msg).unwrap().len() < MAX_FRAME_PAYLOAD_LEN);
    }

    #[test]
    fn sliding_window_handles_out_of_order_ack_and_credit_clamp() {
        let mut inflight = VecDeque::from([1u32, 2, 3]);
        let mut window = 3usize;
        // Out-of-order ack for chunk 2 with an oversized credit is clamped to receiver window.
        handle_outbound_event(
            OutboundStreamEvent::ChunkAck(ChunkAckMsg { chunk_idx: 2, ok: true, window_credit: 99 }),
            &mut inflight,
            &mut window,
        )
        .unwrap();
        assert_eq!(window, MAX_SEND_CHUNK_WINDOW);
        assert_eq!(inflight.iter().copied().collect::<Vec<_>>(), vec![1, 3]);
        // Credit 0 clamps up to 1; unknown chunk ack is ignored without panicking.
        handle_outbound_event(
            OutboundStreamEvent::ChunkAck(ChunkAckMsg { chunk_idx: 77, ok: true, window_credit: 0 }),
            &mut inflight,
            &mut window,
        )
        .unwrap();
        assert_eq!(window, 1);
        assert_eq!(inflight.len(), 2);
        // ok=false/FileDone(false) stops the stream.
        let stop = handle_outbound_event(
            OutboundStreamEvent::ChunkAck(ChunkAckMsg { chunk_idx: 1, ok: false, window_credit: 4 }),
            &mut inflight,
            &mut window,
        );
        assert!(matches!(stop, Err(OutboundStop::Failed(_))));
        let stop = handle_outbound_event(
            OutboundStreamEvent::FileDone(FileDoneMsg { ok: false, error: None, final_name: None, bytes_received: 0 }),
            &mut inflight,
            &mut window,
        );
        assert!(matches!(stop, Err(OutboundStop::Failed(FileTransferError::HashMismatch))));
    }

    #[test]
    fn auto_rtt_uses_tagged_ping_pong_samples_only() {
        use crate::transfer::rate::AUTO_MAX_CEILING_BPS;
        let rate = SessionRateControl::new(SpeedLimitMode::Auto);
        let t0 = Instant::now();
        // Establish a ~10ms transport baseline via 5 tagged Pong samples.
        for i in 0..5u64 {
            let sent = t0 + Duration::from_millis(i * 100);
            let now = sent + Duration::from_millis(10);
            let mut pending = Some((i + 1, sent));
            let upd = handle_rtt_pong(&(i + 1).to_be_bytes(), &mut pending, &rate, now);
            assert!(upd.is_none());
            assert!(pending.is_none());
        }
        // Mismatched id or wrong payload length is ignored and leaves the probe pending.
        let sent = t0 + Duration::from_secs(1);
        let mut pending = Some((42, sent));
        assert!(handle_rtt_pong(&41u64.to_be_bytes(), &mut pending, &rate, sent).is_none());
        assert!(pending.is_some());
        assert!(handle_rtt_pong(&[], &mut pending, &rate, sent).is_none());
        assert!(pending.is_some());

        // High RTT pongs (40ms > 10ms base + 15ms) back off Auto after two high evaluations.
        let mut backed_off = None;
        let mut t = t0 + Duration::from_secs(2);
        for _ in 0..12 {
            t += Duration::from_millis(100);
            let mut pending = Some((7, t - Duration::from_millis(40)));
            if let Some(update) = handle_rtt_pong(&7u64.to_be_bytes(), &mut pending, &rate, t) {
                backed_off = Some(update);
                break;
            }
        }
        let (eff, src) = backed_off.expect("Ping/Pong RTT samples must drive Auto backoff");
        assert!(eff.unwrap() < AUTO_MAX_CEILING_BPS);
        assert_eq!(src, SpeedLimitSource::Auto);
        // ChunkAck path no longer has access to the Auto controller (signature takes no rate).
    }
}
