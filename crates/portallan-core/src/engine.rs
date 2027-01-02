use crate::error::CoreError;
use crate::net::dialer::dial_direct;
use crate::net::discovery::{should_initiate_ik, StealthDiscovery};
use crate::net::nic::prioritized_candidate_ips;
use crate::net::socket::{bind_tcp_listener, enable_tcp_keepalive};
use crate::qr::QrPayload;
use crate::remote::{audit_remote_event, RemoteControlContext, RemoteInputExecutor};
use crate::storage::db::{
    now_unix, PairedDeviceRecord, PendingTransferRecord, ReceivePolicy, StateDb,
};
use crate::storage::{ReceiveStorage, VolumeSpaceLedger};
use crate::transfer::record_io::{
    read_handshake_mode, read_handshake_msg, read_single_frame, write_handshake_mode,
    write_handshake_msg, write_single_frame,
};
use crate::transfer::session::{ActiveSession, NodeEvent, SliceHook};
use portallan_crypto::identity::{derive_device_id, to_hex, DeviceIdentity};
use portallan_crypto::keystore::{KeystoreVault, SecretVaultData};
use portallan_crypto::noise::NoiseHandshake;
use portallan_crypto::sas::{derive_discovery_key, derive_sas};
use portallan_proto::frame::{Frame, FrameType};
use portallan_proto::message::{
    decode_cbor, encode_cbor, DeviceKind, PairMode, PairResultMsg, PairStatus, PairSubmitMsg,
    ReceiveDestination, RemoteAckMsg, RemoteCommand, RemoteControlCaps, RemoteGrantMsg,
    RemotePointerMsg, RemoteScope, SpeedLimitMode, TextAckMsg, TransferSource,
};
use portallan_proto::{HandshakeMode, DEFAULT_TCP_PORT, OFFLINE_QUEUE_TTL_SECS, PAIR_WINDOW_SECS};
use rand::RngCore;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Mutex, Semaphore};

pub use crate::storage::db::PairedDeviceRecord as PairedDevice;
pub use crate::transfer::session::NodeEvent as EngineEvent;
pub use crate::transfer::{BatchSendResult, FileSendOutcome, SendItem, SendSource};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const SAS_SUBMIT_READ_TIMEOUT: Duration = Duration::from_secs(45);
const SAS_RESULT_READ_TIMEOUT: Duration = Duration::from_secs(40);
const AUTO_RECONNECT_POLL: Duration = Duration::from_secs(10);
const AUTO_RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
const MAX_CONCURRENT_SAS_VERIFIERS: usize = 4;
const MAX_CONCURRENT_SAS_PER_IP: usize = 1;
/// Bounded wait for a superseded session to finish abort/finalize teardown before replacement.
const SESSION_TEARDOWN_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct NodeConfig {
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub bind_ip: IpAddr,
    pub preferred_tcp_port: u16,
    pub enable_udp_discovery: bool,
    pub udp_port: u16,
    /// Reserved switch for future guest web portal (always `false` in v1).
    pub guest_web_enabled: bool,
}

impl Default for NodeConfig {
    fn default() -> Self {
        Self {
            device_name: "PortalLAN Node".to_string(),
            device_kind: DeviceKind::Windows,
            bind_ip: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            preferred_tcp_port: DEFAULT_TCP_PORT,
            enable_udp_discovery: false,
            udp_port: 0,
            guest_web_enabled: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct PairWindowTicket {
    pub expires_at: Instant,
    pub duration_secs: u64,
}

#[derive(Debug, Clone)]
pub struct QrPairingTicket {
    pub uri: String,
    pub payload: QrPayload,
}

struct ActiveQrToken {
    token: Vec<u8>,
    expires_at: Instant,
}

pub type SasVerifier = Arc<
    dyn Fn(String, String) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;

struct PairingGate {
    window_until: Option<Instant>,
    qr_token: Option<ActiveQrToken>,
    /// Optional auto-confirm handler for SAS discovery pairing (used in automated tests).
    auto_confirm_sas: bool,
    /// Optional interactive async SAS verification prompt supplied by desktop/Android UI.
    sas_verifier: Option<SasVerifier>,
    /// Tracks active inbound SAS prompts per source IP so one LAN host cannot exhaust all slots.
    active_sas_ips: HashMap<IpAddr, usize>,
}

impl PairingGate {
    fn allows_xx(&self) -> bool {
        let now = Instant::now();
        let win_ok = self.window_until.is_some_and(|t| now < t);
        let qr_ok = self.qr_token.as_ref().is_some_and(|q| now < q.expires_at);
        win_ok || qr_ok
    }

    fn consume_qr_token(&mut self, supplied: &[u8]) -> bool {
        let now = Instant::now();
        let valid = self
            .qr_token
            .as_ref()
            .is_some_and(|q| now < q.expires_at && constant_time_eq(&q.token, supplied));
        if valid {
            self.qr_token = None;
            true
        } else {
            false
        }
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub struct PortalNode {
    config: NodeConfig,
    identity: Arc<DeviceIdentity>,
    vault: Arc<dyn KeystoreVault>,
    vault_data: Arc<Mutex<SecretVaultData>>,
    db: StateDb,
    storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
    ledger: VolumeSpaceLedger,
    pairing_gate: Arc<Mutex<PairingGate>>,
    sas_sem: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    events: broadcast::Sender<NodeEvent>,
    discovery: Arc<Mutex<Option<Arc<StealthDiscovery>>>>,
    listen_addr: Arc<Mutex<Option<SocketAddr>>>,
    shutdown_tx: broadcast::Sender<()>,
    speed_mode: Arc<std::sync::RwLock<SpeedLimitMode>>,
    remote: Arc<RemoteControlContext>,
}

impl PortalNode {
    pub fn new(
        config: NodeConfig,
        vault: Arc<dyn KeystoreVault>,
        db: StateDb,
        storage: Arc<dyn ReceiveStorage>,
    ) -> Result<Self, CoreError> {
        let mut vault_data = vault.load()?.unwrap_or_default();
        let identity = if let Some(ref ser) = vault_data.identity {
            DeviceIdentity::from_keypair_bytes(&ser.static_sk, &ser.static_pk)?
        } else {
            let id = DeviceIdentity::generate()?;
            vault_data.identity = Some(id.to_serializable());
            vault.save(&vault_data)?;
            id
        };
        let (events, _) = broadcast::channel(256);
        let (shutdown_tx, _) = broadcast::channel(4);

        Ok(Self {
            config,
            identity: Arc::new(identity),
            vault,
            vault_data: Arc::new(Mutex::new(vault_data)),
            db,
            storage: Arc::new(std::sync::RwLock::new(storage)),
            ledger: VolumeSpaceLedger::new(),
            pairing_gate: Arc::new(Mutex::new(PairingGate {
                window_until: None,
                qr_token: None,
                auto_confirm_sas: false,
                sas_verifier: None,
                active_sas_ips: HashMap::new(),
            })),
            sas_sem: Arc::new(Semaphore::new(MAX_CONCURRENT_SAS_VERIFIERS)),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            events,
            discovery: Arc::new(Mutex::new(None)),
            listen_addr: Arc::new(Mutex::new(None)),
            shutdown_tx,
            speed_mode: Arc::new(std::sync::RwLock::new(SpeedLimitMode::Unlimited)),
            remote: Arc::new(RemoteControlContext::new()),
        })
    }

    pub fn device_id(&self) -> [u8; 16] {
        *self.identity.device_id()
    }

    pub fn device_id_hex(&self) -> String {
        self.identity.device_id_hex()
    }

    pub fn static_pk(&self) -> [u8; 32] {
        *self.identity.static_pk()
    }

    pub fn short_fingerprint(&self) -> String {
        self.identity.short_fingerprint()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<NodeEvent> {
        self.events.subscribe()
    }

    pub fn db(&self) -> &StateDb {
        &self.db
    }

    pub fn ledger(&self) -> &VolumeSpaceLedger {
        &self.ledger
    }

    pub fn storage(&self) -> Arc<dyn ReceiveStorage> {
        self.storage.read().unwrap().clone()
    }

    /// Hot-swaps the active `ReceiveStorage` without restarting the node.
    /// In-flight streams finish cleanly on their previously held `Arc`.
    pub fn swap_storage(&self, new_storage: Arc<dyn ReceiveStorage>) {
        *self.storage.write().unwrap() = new_storage;
    }

    /// Registers an interactive SAS verification handler for incoming discovery/manual pairing.
    pub async fn set_sas_verifier(&self, verifier: Option<SasVerifier>) {
        self.pairing_gate.lock().await.sas_verifier = verifier;
    }

    /// Triggers one stealth UDP multicast probe cycle across all paired devices.
    pub async fn probe_discovery_once(&self) -> usize {
        let guard = self.discovery.lock().await;
        if let Some(disc) = guard.as_ref() {
            disc.broadcast_probes(None).await.unwrap_or(0)
        } else {
            0
        }
    }

    pub async fn local_addr(&self) -> Option<SocketAddr> {
        *self.listen_addr.lock().await
    }

    /// Starts TCP listener (with port fallback) and optional stealth UDP discovery loop.
    pub async fn start(&self) -> Result<SocketAddr, CoreError> {
        let (listener, port) =
            bind_tcp_listener(self.config.bind_ip, self.config.preferred_tcp_port).await?;
        let local = listener.local_addr()?;
        *self.listen_addr.lock().await = Some(local);

        // Optional stealth UDP discovery.
        if self.config.enable_udp_discovery {
            match StealthDiscovery::bind(self.config.udp_port, port, true) {
                Ok(disc) => {
                    let disc = Arc::new(disc);
                    let vd = self.vault_data.lock().await;
                    for (id, key) in &vd.discovery_keys {
                        disc.set_paired_key(id.clone(), *key);
                    }
                    drop(vd);
                    *self.discovery.lock().await = Some(disc.clone());

                    let mut sd_rx = self.shutdown_tx.subscribe();
                    let db = self.db.clone();
                    let local_id = *self.identity.device_id();
                    let id_d = self.identity.clone();
                    let st_d = self.storage.clone();
                    let lg_d = self.ledger.clone();
                    let ss_d = self.sessions.clone();
                    let ev_d = self.events.clone();
                    let sm_d = self.speed_mode.clone();
                    let rm_d = self.remote.clone();
                    tokio::spawn(async move {
                        loop {
                            tokio::select! {
                                _ = sd_rx.recv() => break,
                                res = disc.recv_one() => {
                                    match res {
                                        Ok(Some((peer_id_hex, addr))) => {
                                            let _ = db.update_last_addr(&peer_id_hex, &addr.to_string(), now_unix());
                                            let already_online = ss_d
                                                .lock()
                                                .await
                                                .get(&peer_id_hex)
                                                .is_some_and(|s| !s.is_closed());
                                            if !already_online {
                                                let should_dial = portallan_crypto::identity::from_hex(&peer_id_hex)
                                                    .filter(|b| b.len() == 16)
                                                    .map(|b| {
                                                        let mut pid = [0u8; 16];
                                                        pid.copy_from_slice(&b);
                                                        should_initiate_ik(&local_id, &pid)
                                                    })
                                                    .unwrap_or(true);
                                                if should_dial {
                                                    let id2 = id_d.clone();
                                                    let db2 = db.clone();
                                                    let st2 = st_d.clone();
                                                    let lg2 = lg_d.clone();
                                                    let ss2 = ss_d.clone();
                                                    let ev2 = ev_d.clone();
                                                    let sm2 = sm_d.clone();
                                                    let rm2 = rm_d.clone();
                                                    tokio::spawn(async move {
                                                        let _ = connect_paired_with(
                                                            &id2, &db2, &st2, &lg2, &ss2, &ev2, &peer_id_hex, Some(addr), &sm2, &rm2,
                                                        ).await;
                                                    });
                                                }
                                            }
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
                                            tracing::debug!("discovery recv error: {e}");
                                        }
                                    }
                                }
                            }
                        }
                    });

                    // Periodic keep-warm reconnect loop for offline paired peers with a known `last_addr`.
                    let mut sd_rc = self.shutdown_tx.subscribe();
                    let id_rc = self.identity.clone();
                    let db_rc = self.db.clone();
                    let st_rc = self.storage.clone();
                    let lg_rc = self.ledger.clone();
                    let ss_rc = self.sessions.clone();
                    let ev_rc = self.events.clone();
                    let sm_rc = self.speed_mode.clone();
                    let rm_rc = self.remote.clone();
                    tokio::spawn(async move {
                        let mut fail_counts: HashMap<String, u32> = HashMap::new();
                        let mut next_try: HashMap<String, Instant> = HashMap::new();
                        // Short initial grace period so listeners finish binding before first dial.
                        tokio::select! {
                            _ = sd_rc.recv() => return,
                            _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                        }
                        loop {
                            let peers = db_rc.list_paired_devices().unwrap_or_default();
                            let now = Instant::now();
                            for peer in peers {
                                if peer.revoked {
                                    continue;
                                }
                                let online = ss_rc
                                    .lock()
                                    .await
                                    .get(&peer.device_id)
                                    .is_some_and(|s| !s.is_closed());
                                if online {
                                    fail_counts.remove(&peer.device_id);
                                    next_try.remove(&peer.device_id);
                                    continue;
                                }
                                if peer.last_addr.as_deref().is_none_or(|s| s.trim().is_empty()) {
                                    continue;
                                }
                                if next_try.get(&peer.device_id).is_some_and(|t| now < *t) {
                                    continue;
                                }
                                match connect_paired_with(
                                    &id_rc, &db_rc, &st_rc, &lg_rc, &ss_rc, &ev_rc, &peer.device_id, None, &sm_rc, &rm_rc,
                                ).await {
                                    Ok(()) => {
                                        fail_counts.remove(&peer.device_id);
                                        next_try.remove(&peer.device_id);
                                    }
                                    Err(e) => {
                                        tracing::debug!(peer = %peer.device_id, "auto-reconnect failed: {e}");
                                        let c = fail_counts.entry(peer.device_id.clone()).or_insert(0);
                                        *c = c.saturating_add(1);
                                        let delay = if *c >= 3 {
                                            AUTO_RECONNECT_BACKOFF_MAX
                                        } else {
                                            AUTO_RECONNECT_POLL
                                        };
                                        next_try.insert(peer.device_id, Instant::now() + delay);
                                    }
                                }
                            }
                            tokio::select! {
                                _ = sd_rc.recv() => break,
                                _ = tokio::time::sleep(AUTO_RECONNECT_POLL) => {}
                            }
                        }
                    });
                }
                Err(e) => {
                    tracing::warn!("stealth UDP discovery failed to bind: {e}");
                }
            }
        }

        // Accept loop.
        let mut sd_rx = self.shutdown_tx.subscribe();
        let identity = self.identity.clone();
        let vault = self.vault.clone();
        let vault_data = self.vault_data.clone();
        let db = self.db.clone();
        let storage = self.storage.clone();
        let ledger = self.ledger.clone();
        let gate = self.pairing_gate.clone();
        let sas_sem = self.sas_sem.clone();
        let sessions = self.sessions.clone();
        let events = self.events.clone();
        let discovery = self.discovery.clone();
        let config = self.config.clone();
        let speed_mode = self.speed_mode.clone();
        let remote = self.remote.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sd_rx.recv() => break,
                    accepted = listener.accept() => {
                        let (stream, remote_addr) = match accepted {
                            Ok(pair) => pair,
                            Err(e) => {
                                tracing::warn!("TCP accept error (retrying): {e}");
                                tokio::time::sleep(Duration::from_millis(50)).await;
                                continue;
                            }
                        };
                        enable_tcp_keepalive(&stream);
                        let id = identity.clone();
                        let v = vault.clone();
                        let vd = vault_data.clone();
                        let db2 = db.clone();
                        let st = storage.clone();
                        let lg = ledger.clone();
                        let gt = gate.clone();
                        let ssem = sas_sem.clone();
                        let ss = sessions.clone();
                        let ev = events.clone();
                        let dc = discovery.clone();
                        let cfg = config.clone();
                        let sm = speed_mode.clone();
                        let rm = remote.clone();
                        tokio::spawn(async move {
                            if let Err(e) = handle_incoming_tcp(
                                stream, remote_addr, port, cfg, id, v, vd, db2, st, lg, gt, ssem, ss, ev, dc, sm, rm
                            ).await {
                                tracing::debug!("incoming TCP {remote_addr} rejected/failed: {e}");
                            }
                        });
                    }
                }
            }
        });

        Ok(local)
    }

    pub async fn open_pair_window(&self, duration_secs: u64, auto_confirm_sas: bool) -> PairWindowTicket {
        let dur = if duration_secs == 0 {
            PAIR_WINDOW_SECS
        } else {
            duration_secs
        };
        let expires_at = Instant::now() + Duration::from_secs(dur);
        let mut g = self.pairing_gate.lock().await;
        g.window_until = Some(expires_at);
        g.auto_confirm_sas = auto_confirm_sas;
        PairWindowTicket {
            expires_at,
            duration_secs: dur,
        }
    }

    pub async fn close_pair_window(&self) {
        let mut g = self.pairing_gate.lock().await;
        g.window_until = None;
        g.qr_token = None;
    }

    /// Generates a pairing QR ticket embedding prioritized candidate LAN IPs (or explicit override).
    pub async fn create_qr_pairing(
        &self,
        override_ips: Option<Vec<IpAddr>>,
        ttl_secs: u64,
    ) -> Result<QrPairingTicket, CoreError> {
        let local = self
            .listen_addr
            .lock()
            .await
            .ok_or_else(|| CoreError::InvalidArgument("node not started".into()))?;
        let ips = override_ips.unwrap_or_else(prioritized_candidate_ips);
        let mut tok = vec![0u8; 16];
        rand::thread_rng().fill_bytes(&mut tok);
        let exp = (now_unix() as u64).saturating_add(ttl_secs);

        let payload = QrPayload::new(ips, local.port(), *self.identity.static_pk(), tok.clone(), exp);
        let uri = payload.encode_uri().map_err(CoreError::Qr)?;

        let mut g = self.pairing_gate.lock().await;
        g.qr_token = Some(ActiveQrToken {
            token: tok,
            expires_at: Instant::now() + Duration::from_secs(ttl_secs),
        });

        Ok(QrPairingTicket { uri, payload })
    }

    /// QR pairing initiator flow:
    /// 1. Concurrently dials candidate IPs and runs `0x01` + `Noise_XX` handshake with per-attempt timeout
    ///    (defeats TUN/fake-IP proxies that fake TCP SYN-ACK for unreachable LAN IPs).
    /// 2. Only the winning authenticated connection verifies `remote_static_pk == qr.pk`
    ///    and ONLY THEN submits `pair_token` inside the encrypted Noise channel.
    /// 3. Persists paired device, derived `discovery_key`, and `last_addr`.
    pub async fn pair_via_qr(&self, qr_uri: &str) -> Result<PairedDeviceRecord, CoreError> {
        let qr = QrPayload::decode_uri(qr_uri).map_err(CoreError::Qr)?;
        let addrs: Vec<SocketAddr> = qr
            .candidate_socket_addrs()
            .into_iter()
            .take(crate::qr::MAX_QR_CANDIDATE_IPS)
            .collect();
        if addrs.is_empty() {
            return Err(CoreError::AllCandidatesFailed);
        }

        let mut set = tokio::task::JoinSet::new();
        for (idx, addr) in addrs.into_iter().enumerate() {
            let id = self.identity.clone();
            let expected_pk = qr.pk;
            let delay = Duration::from_millis((idx as u64) * 50);
            set.spawn(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                let attempt = async {
                    let mut stream =
                        dial_direct(addr, Duration::from_secs(3), None, None).await?;
                    write_handshake_mode(&mut stream, HandshakeMode::NoiseXX).await?;
                    let mut hs = NoiseHandshake::new_xx_initiator(&id)?;
                    let m1 = hs.write_message(&[])?;
                    write_handshake_msg(&mut stream, &m1).await?;
                    let m2 = read_handshake_msg(&mut stream).await?;
                    hs.read_message(&m2)?;
                    let m3 = hs.write_message(&[])?;
                    write_handshake_msg(&mut stream, &m3).await?;
                    let (transport, remote_pk, handshake_hash) = hs.into_transport()?;
                    if remote_pk != expected_pk {
                        return Err(CoreError::RemoteKeyMismatch);
                    }
                    Ok::<_, CoreError>((stream, addr, transport, remote_pk, handshake_hash))
                };
                tokio::time::timeout(Duration::from_secs(4), attempt)
                    .await
                    .map_err(|_| CoreError::Timeout)?
            });
        }

        let mut saw_key_mismatch = false;
        let mut winner = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(w)) => {
                    winner = Some(w);
                    set.abort_all();
                    break;
                }
                Ok(Err(CoreError::RemoteKeyMismatch)) => {
                    saw_key_mismatch = true;
                }
                _ => {}
            }
        }
        let Some((mut stream, winning_addr, mut transport, remote_pk, handshake_hash)) = winner else {
            return Err(if saw_key_mismatch {
                CoreError::RemoteKeyMismatch
            } else {
                CoreError::AllCandidatesFailed
            });
        };

        let listen_port = self.listen_addr.lock().await.map(|a| a.port()).unwrap_or(0);
        let submit = PairSubmitMsg {
            mode: PairMode::QrToken,
            pair_token: Some(qr.tok),
            sas_confirmed: true,
            device_name: self.config.device_name.clone(),
            device_kind: self.config.device_kind,
            listen_port,
        };
        let ct = transport.encrypt(&encode_cbor(&submit)?)?;
        write_handshake_msg(&mut stream, &ct).await?;

        let res_ct = tokio::time::timeout(Duration::from_secs(3), read_handshake_msg(&mut stream))
            .await
            .map_err(|_| CoreError::Timeout)??;
        let res_plain = transport.decrypt(&res_ct)?;
        let result: PairResultMsg = decode_cbor(&res_plain)?;
        if result.status != PairStatus::Accepted {
            return Err(CoreError::PairingRejected(
                result.reason.unwrap_or_else(|| format!("{:?}", result.status)),
            ));
        }

        let disc_key = derive_discovery_key(&handshake_hash);
        let peer_id_hex = to_hex(&derive_device_id(&remote_pk));
        let rec = PairedDeviceRecord {
            device_id: peer_id_hex.clone(),
            static_pk: remote_pk,
            alias: result.device_name.unwrap_or_else(|| "Peer".into()),
            device_kind: result.device_kind.unwrap_or(DeviceKind::Other),
            last_addr: Some(winning_addr.to_string()),
            last_seen_unix: now_unix(),
            receive_policy: ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: now_unix(),
            remote_control_allowed: false,
            remote_control_scopes: Vec::new(),
        };
        self.persist_paired_device(&rec, *disc_key).await?;

        let session = ActiveSession::spawn_with_speed(
            peer_id_hex.clone(),
            stream,
            transport,
            self.storage.clone(),
            self.ledger.clone(),
            self.db.clone(),
            self.events.clone(),
            self.speed_mode.clone(),
            self.remote.clone(),
        );
        install_session(&self.sessions, &self.db, &peer_id_hex, session.clone(), false).await;
        session
            .send_hello(&self.config.device_name, self.config.device_kind, listen_port)
            .await;
        Ok(rec)
    }

    /// Manual `IP:Port` SAS pairing flow (used when AP isolation blocks discovery).
    pub async fn pair_via_sas(
        &self,
        addr: SocketAddr,
        sas_confirm: impl FnOnce(&str) -> bool,
    ) -> Result<(PairedDeviceRecord, String), CoreError> {
        self.pair_via_sas_async(addr, move |sas, _peer_addr| {
            let ok = sas_confirm(&sas);
            async move { ok }
        })
        .await
    }

    /// Async manual `IP:Port` SAS pairing flow supporting interactive UI verification modals.
    pub async fn pair_via_sas_async<F, Fut>(
        &self,
        addr: SocketAddr,
        sas_confirm: F,
    ) -> Result<(PairedDeviceRecord, String), CoreError>
    where
        F: FnOnce(String, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let mut stream = dial_direct(addr, Duration::from_secs(3), None, None).await?;
        let (mut transport, remote_pk, handshake_hash) = tokio::time::timeout(
            HANDSHAKE_TIMEOUT,
            async {
                write_handshake_mode(&mut stream, HandshakeMode::NoiseXX).await?;
                let mut hs = NoiseHandshake::new_xx_initiator(&self.identity)?;
                let m1 = hs.write_message(&[])?;
                write_handshake_msg(&mut stream, &m1).await?;
                let m2 = read_handshake_msg(&mut stream).await?;
                hs.read_message(&m2)?;
                let m3 = hs.write_message(&[])?;
                write_handshake_msg(&mut stream, &m3).await?;
                hs.into_transport().map_err(CoreError::Crypto)
            },
        )
        .await
        .map_err(|_| CoreError::Timeout)??;
        let sas = derive_sas(&handshake_hash);
        let confirmed = sas_confirm(sas.clone(), addr.to_string()).await;

        let listen_port = self.listen_addr.lock().await.map(|a| a.port()).unwrap_or(0);
        let submit = PairSubmitMsg {
            mode: PairMode::DiscoverySas,
            pair_token: None,
            sas_confirmed: confirmed,
            device_name: self.config.device_name.clone(),
            device_kind: self.config.device_kind,
            listen_port,
        };
        let ct = transport.encrypt(&encode_cbor(&submit)?)?;
        tokio::time::timeout(HANDSHAKE_TIMEOUT, write_handshake_msg(&mut stream, &ct))
            .await
            .map_err(|_| CoreError::Timeout)??;

        if !confirmed {
            return Err(CoreError::PairingRejected("user rejected SAS".into()));
        }

        let res_ct = tokio::time::timeout(SAS_RESULT_READ_TIMEOUT, read_handshake_msg(&mut stream))
            .await
            .map_err(|_| CoreError::Timeout)??;
        let res_plain = transport.decrypt(&res_ct)?;
        let result: PairResultMsg = decode_cbor(&res_plain)?;
        if result.status != PairStatus::Accepted {
            return Err(CoreError::PairingRejected(
                result.reason.unwrap_or_else(|| format!("{:?}", result.status)),
            ));
        }

        let disc_key = derive_discovery_key(&handshake_hash);
        let peer_id_hex = to_hex(&derive_device_id(&remote_pk));
        let rec = PairedDeviceRecord {
            device_id: peer_id_hex.clone(),
            static_pk: remote_pk,
            alias: result.device_name.unwrap_or_else(|| "Peer".into()),
            device_kind: result.device_kind.unwrap_or(DeviceKind::Other),
            last_addr: Some(addr.to_string()),
            last_seen_unix: now_unix(),
            receive_policy: ReceivePolicy::Auto,
            agent_send_allowed: true,
            revoked: false,
            paired_at_unix: now_unix(),
            remote_control_allowed: false,
            remote_control_scopes: Vec::new(),
        };
        self.persist_paired_device(&rec, *disc_key).await?;

        let session = ActiveSession::spawn_with_speed(
            peer_id_hex.clone(),
            stream,
            transport,
            self.storage.clone(),
            self.ledger.clone(),
            self.db.clone(),
            self.events.clone(),
            self.speed_mode.clone(),
            self.remote.clone(),
        );
        install_session(&self.sessions, &self.db, &peer_id_hex, session.clone(), false).await;
        session
            .send_hello(&self.config.device_name, self.config.device_kind, listen_port)
            .await;
        Ok((rec, sas))
    }

    async fn persist_paired_device(
        &self,
        rec: &PairedDeviceRecord,
        discovery_key: [u8; 32],
    ) -> Result<(), CoreError> {
        commit_paired_device(
            &self.vault,
            &self.vault_data,
            &self.db,
            &self.discovery,
            rec,
            discovery_key,
        )
        .await
    }

    /// Reconnects to a paired device via `Noise_IK` (`0x02`).
    /// Priority: explicit `override_addr` -> persisted `last_addr` -> stealth UDP probe fallback.
    pub async fn connect_paired(
        &self,
        peer_device_id: &str,
        override_addr: Option<SocketAddr>,
    ) -> Result<(), CoreError> {
        connect_paired_with(
            &self.identity,
            &self.db,
            &self.storage,
            &self.ledger,
            &self.sessions,
            &self.events,
            peer_device_id,
            override_addr,
            &self.speed_mode,
            &self.remote,
        )
        .await
    }

    /// Capabilities advertised by the local executor (empty means remote control unsupported).
    pub fn remote_control_caps(&self) -> RemoteControlCaps {
        self.remote.capabilities()
    }

    /// Hot-swaps the platform remote executor. The old executor releases any held inputs.
    pub fn set_remote_executor(&self, executor: Arc<dyn RemoteInputExecutor>) {
        self.remote.set_executor(executor);
    }

    /// Persists the remote-control policy for a peer, audits the change, and pushes a live
    /// `RemoteGrant` to the peer when connected. Removing `Pointer` (or any revocation) releases
    /// held inputs. Policy mutation and executor release are serialized with command execution.
    pub async fn set_peer_remote_control(
        &self,
        peer_device_id: &str,
        allowed: bool,
        scopes: &[RemoteScope],
    ) -> Result<(), CoreError> {
        if self.db.get_paired_device(peer_device_id)?.is_none() {
            return Err(CoreError::InvalidArgument("peer not paired".into()));
        }
        let keep_pointer = allowed && scopes.contains(&RemoteScope::Pointer);
        {
            let _gate = self.remote.exec_guard().await;
            if allowed {
                // Explicit re-enable after an emergency stop is safe because emergency stop also
                // clears every persisted grant, so only this policy can be active.
                self.remote.set_enabled(true);
            }
            self.db
                .set_remote_control_policy(peer_device_id, allowed, scopes)?;
            if !keep_pointer {
                // Linearized under the execution gate: no in-flight pointer can re-press after this.
                self.remote.release_all_held();
            }
        }
        let scopes_text = RemoteScope::all()
            .into_iter()
            .filter(|s| scopes.contains(s))
            .map(RemoteScope::as_str)
            .collect::<Vec<_>>()
            .join(",");
        audit_remote_event(
            &self.db,
            peer_device_id,
            "remote_grant",
            Some(&scopes_text),
            if allowed { "allow" } else { "deny" },
            if allowed { "updated" } else { "revoked" },
        );
        if let Some(s) = self.get_active_session(peer_device_id).await {
            s.push_local_remote_grant(Some(
                if allowed { "policy_updated" } else { "revoked" }.to_string(),
            ))
            .await;
        }
        Ok(())
    }

    /// Emergency stop: disables the runtime remote-control switch, clears every persisted
    /// remote-control grant (survives restart), releases all held inputs, and pushes an explicit
    /// denial grant to every capable online peer.
    pub async fn emergency_stop_remote_control(&self) {
        {
            let _gate = self.remote.exec_guard().await;
            self.remote.emergency_stop();
            match self.db.clear_all_remote_control() {
                Ok(changed) => {
                    audit_remote_event(
                        &self.db,
                        "all",
                        "remote_emergency_stop",
                        Some("all"),
                        "deny",
                        &format!("cleared:{changed}"),
                    );
                }
                Err(e) => {
                    // Runtime kill switch is already engaged; surface the persistence failure.
                    tracing::error!("emergency stop failed to clear persisted remote grants: {e}");
                }
            }
        }
        let sessions: Vec<Arc<ActiveSession>> = self
            .sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect();
        for s in sessions {
            if !s.is_closed() {
                s.push_local_remote_grant(Some("emergency_stop".to_string()))
                    .await;
            }
        }
    }

    pub async fn send_remote_cmd(
        &self,
        peer_device_id: &str,
        cmd: RemoteCommand,
    ) -> Result<RemoteAckMsg, CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.send_remote_cmd(cmd).await
    }

    pub async fn send_remote_pointer(
        &self,
        peer_device_id: &str,
        event: RemotePointerMsg,
    ) -> Result<(), CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.send_remote_pointer(event).await
    }

    /// Returns the peer's advertised remote-control capabilities if online and supported.
    pub async fn get_peer_remote_caps(
        &self,
        peer_device_id: &str,
    ) -> Option<RemoteControlCaps> {
        self.get_active_session(peer_device_id)
            .await
            .and_then(|s| s.peer_remote_caps())
    }

    /// Returns the latest grant received from the peer (authorizing outbound remote control).
    pub async fn get_peer_remote_grant(
        &self,
        peer_device_id: &str,
    ) -> Option<RemoteGrantMsg> {
        self.get_active_session(peer_device_id)
            .await
            .and_then(|s| s.peer_remote_grant())
    }

    /// Returns whether the active session currently allows the peer to remotely control us.
    pub async fn is_remote_session_active(&self, peer_device_id: &str) -> bool {
        self.get_active_session(peer_device_id)
            .await
            .is_some_and(|s| s.local_remote_session_active())
    }

    /// Returns the current local speed-limit preset.
    pub fn speed_limit_mode(&self) -> SpeedLimitMode {
        *self.speed_mode.read().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the active session's negotiated effective rate limit and source, if online.
    pub async fn effective_speed_limit(
        &self,
        peer_device_id: &str,
    ) -> Option<(Option<u64>, crate::transfer::rate::SpeedLimitSource)> {
        let session = self.sessions.lock().await.get(peer_device_id).cloned()?;
        if session.is_closed() {
            return None;
        }
        Some(session.effective_speed_limit())
    }

    /// Updates the local speed-limit preset and pushes a live update to all online capable peers.
    pub async fn set_speed_limit_mode(&self, mode: SpeedLimitMode) {
        let mode = mode.normalized();
        *self.speed_mode.write().unwrap_or_else(|e| e.into_inner()) = mode;
        let sessions: Vec<Arc<ActiveSession>> = self
            .sessions
            .lock()
            .await
            .values()
            .cloned()
            .collect();
        for s in sessions {
            if !s.is_closed() {
                s.refresh_local_speed_mode().await;
            }
        }
    }

    pub async fn disconnect_peer(&self, peer_device_id: &str) {
        // Hold the sessions lock across teardown so a concurrent reconnect cannot install and
        // activate a replacement session while this session is still aborting sinks.
        let mut sessions = self.sessions.lock().await;
        if let Some(s) = sessions.remove(peer_device_id) {
            s.mark_superseded_and_close().await;
            if !s.wait_terminated_timeout(SESSION_TEARDOWN_WAIT).await {
                tracing::warn!(
                    peer = %peer_device_id,
                    "disconnect_peer timed out waiting for session teardown"
                );
            }
        }
    }

    pub async fn revoke_device(&self, peer_device_id: &str) -> Result<(), CoreError> {
        self.db.set_revoked(peer_device_id, true)?;
        {
            let mut vd = self.vault_data.lock().await;
            vd.discovery_keys.remove(peer_device_id);
            self.vault.save(&vd)?;
        }
        if let Some(disc) = self.discovery.lock().await.as_ref() {
            disc.remove_paired_key(peer_device_id);
        }
        self.disconnect_peer(peer_device_id).await;
        Ok(())
    }

    pub async fn force_rekey(&self, peer_device_id: &str) -> Result<(), CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.force_rekey().await
    }

    async fn get_active_session(&self, peer_device_id: &str) -> Option<Arc<ActiveSession>> {
        let guard = self.sessions.lock().await;
        guard.get(peer_device_id).filter(|s| !s.is_closed()).cloned()
    }

    pub async fn send_text(
        &self,
        peer_device_id: &str,
        text: String,
        as_clipboard: bool,
        source: TransferSource,
    ) -> Result<TextAckMsg, CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.send_text(text, as_clipboard, source).await
    }

    pub async fn is_peer_online(&self, peer_device_id: &str) -> bool {
        self.get_active_session(peer_device_id).await.is_some()
    }

    /// Returns `(app_version, proto_version)` reported by a currently connected peer via `Hello`.
    pub async fn peer_version(&self, peer_device_id: &str) -> Option<(Option<String>, Option<u8>)> {
        self.get_active_session(peer_device_id)
            .await
            .map(|s| s.peer_version())
    }

    pub async fn list_online_device_ids(&self) -> Vec<String> {
        self.sessions
            .lock()
            .await
            .iter()
            .filter(|(_, s)| !s.is_closed())
            .map(|(k, _)| k.clone())
            .collect()
    }

    pub async fn send_batch_controlled(
        &self,
        peer_device_id: &str,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        cancel_flag: Option<Arc<std::sync::atomic::AtomicBool>>,
        progress_cb: Option<crate::transfer::session::ProgressCallback>,
    ) -> Result<BatchSendResult, CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.send_batch_controlled(
            batch_id,
            items,
            destination,
            source,
            note,
            None,
            cancel_flag,
            progress_cb,
        )
        .await
    }

    pub async fn send_batch(
        &self,
        peer_device_id: &str,
        batch_id: String,
        items: Vec<SendItem>,
        destination: ReceiveDestination,
        source: TransferSource,
        note: Option<String>,
        slice_hook: Option<SliceHook>,
    ) -> Result<BatchSendResult, CoreError> {
        let s = self
            .get_active_session(peer_device_id)
            .await
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;
        s.send_batch(batch_id, items, destination, source, note, slice_hook)
            .await
    }

    /// Enqueues a reference-only pending transfer when the peer is offline (never copies file bytes).
    pub fn queue_offline_file(
        &self,
        peer_device_id: &str,
        local_path: &std::path::Path,
        rel_path: String,
        destination: ReceiveDestination,
        source: TransferSource,
        ttl_secs: Option<u64>,
    ) -> Result<PendingTransferRecord, CoreError> {
        let now = now_unix();
        let ttl = ttl_secs.unwrap_or(OFFLINE_QUEUE_TTL_SECS) as i64;
        let rec = PendingTransferRecord {
            id: uuid::Uuid::new_v4().to_string(),
            peer_device_id: peer_device_id.to_string(),
            local_path: local_path.to_string_lossy().to_string(),
            rel_path,
            destination,
            source,
            created_at_unix: now,
            expires_at_unix: now.saturating_add(ttl),
        };
        self.db.enqueue_pending(&rec)?;
        Ok(rec)
    }

    pub async fn flush_pending_for_peer(&self, peer_device_id: &str) -> Result<usize, CoreError> {
        let items = self
            .db
            .peek_active_pending_for_peer(peer_device_id, now_unix())?;
        if items.is_empty() {
            return Ok(0);
        }
        // Group queued items by (destination, source) so mixed User/Mcp or AgentInbox items never cross boundaries.
        let mut groups: std::collections::BTreeMap<(u8, u8), Vec<PendingTransferRecord>> =
            std::collections::BTreeMap::new();
        for rec in items {
            let dk = match rec.destination {
                ReceiveDestination::Default => 0,
                ReceiveDestination::AgentInbox => 1,
            };
            let sk = match rec.source {
                TransferSource::User => 0,
                TransferSource::Mcp => 1,
            };
            groups.entry((dk, sk)).or_default().push(rec);
        }

        let mut completed_ids = Vec::new();
        let mut missing_ids = Vec::new();
        let mut first_err: Option<CoreError> = None;

        for (_key, group) in groups {
            let destination = group[0].destination;
            let source = group[0].source;
            let group_meta: Vec<(u32, String, std::path::PathBuf, String)> = group
                .iter()
                .enumerate()
                .map(|(idx, p)| {
                    (
                        (idx + 1) as u32,
                        p.id.clone(),
                        std::path::PathBuf::from(&p.local_path),
                        p.rel_path.clone(),
                    )
                })
                .collect();

            let (send_items, file_id_to_row, group_missing) =
                tokio::task::spawn_blocking(move || {
                    let mut items = Vec::new();
                    let mut id_map = HashMap::new();
                    let mut missing = Vec::new();
                    for (fid, row_id, path, rel) in group_meta {
                        match SendItem::from_path(fid, path.clone(), rel) {
                            Ok(si) => {
                                id_map.insert(fid, row_id);
                                items.push(si);
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                                tracing::warn!(
                                    "pruning missing offline-queued file {} (row {row_id})",
                                    path.display()
                                );
                                missing.push(row_id);
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "offline-queued file {} temporarily unreadable ({e}); retaining for retry",
                                    path.display()
                                );
                            }
                        }
                    }
                    (items, id_map, missing)
                })
                .await
                .map_err(|e| CoreError::Io(std::io::Error::other(e)))?;

            missing_ids.extend(group_missing);
            if send_items.is_empty() {
                continue;
            }
            match self
                .send_batch(
                    peer_device_id,
                    uuid::Uuid::new_v4().to_string(),
                    send_items,
                    destination,
                    source,
                    None,
                    None,
                )
                .await
            {
                Ok(batch) => {
                    for outcome in batch.outcomes {
                        match outcome {
                            FileSendOutcome::Completed { file_id, .. }
                            | FileSendOutcome::SkippedDuplicate { file_id, .. } => {
                                if let Some(row_id) = file_id_to_row.get(&file_id) {
                                    completed_ids.push(row_id.clone());
                                }
                            }
                            other => {
                                tracing::warn!(
                                    "offline flush item did not complete for peer {peer_device_id}: {other:?}"
                                );
                            }
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        "offline flush group ({destination:?}, {source:?}) failed for peer {peer_device_id}: {e}"
                    );
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }

        let mut to_delete = completed_ids.clone();
        to_delete.extend(missing_ids);
        if !to_delete.is_empty() {
            if let Err(e) = self.db.delete_pending_ids(&to_delete) {
                tracing::error!("failed deleting completed/missing pending_queue rows: {e}");
                return Err(e.into());
            }
        }
        if completed_ids.is_empty() {
            if let Some(e) = first_err {
                return Err(e);
            }
        }
        Ok(completed_ids.len())
    }

    pub async fn shutdown(&self) {
        self.remote.release_all_held();
        let _ = self.shutdown_tx.send(());
        let list: Vec<Arc<ActiveSession>> =
            self.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for s in list {
            s.close_gracefully().await;
        }
        // Brief yield so writer tasks can flush Goodbye and reader tasks can abort(.part) cleanly.
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Atomically installs a new session while guarding against concurrent `revoke_device` TOCTOU
/// and cleanly superseding any previously active session for the same peer.
async fn install_session(
    sessions: &Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    db: &StateDb,
    peer_id_hex: &str,
    new_session: Arc<ActiveSession>,
    require_unrevoked: bool,
) -> bool {
    // Serialize session lifecycle per peer by holding the sessions lock across the old
    // session's teardown + activation of the new session. Old teardown never locks `sessions`,
    // so this cannot deadlock, and concurrent installs cannot activate out of order.
    let mut map = sessions.lock().await;
    if require_unrevoked {
        let still_trusted = db
            .get_paired_device(peer_id_hex)
            .ok()
            .flatten()
            .is_some_and(|r| !r.revoked);
        if !still_trusted {
            drop(map);
            new_session.mark_superseded_and_close().await;
            if !new_session.wait_terminated_timeout(SESSION_TEARDOWN_WAIT).await {
                tracing::warn!(
                    peer = %peer_id_hex,
                    "rejected session timed out waiting for teardown"
                );
            }
            return false;
        }
    }
    if let Some(old) = map.get(peer_id_hex).cloned() {
        old.mark_superseded_and_close().await;
        // Wait until the previous session finished aborting its sinks (including
        // `sync_pending_idx` and releasing `ActiveStemGuard`) before the replacement session
        // is allowed to process frames / open the same staging stem.
        if !old.wait_terminated_timeout(SESSION_TEARDOWN_WAIT).await {
            tracing::warn!(
                peer = %peer_id_hex,
                "timed out waiting for superseded session teardown"
            );
        }
    }
    map.insert(peer_id_hex.to_string(), new_session.clone());
    new_session.activate();
    drop(map);
    true
}

/// Serializes pairing vault save + DB upsert + rollback under `vault_data` mutex so
/// concurrent re-pairs for the same peer cannot restore a stale discovery key.
async fn commit_paired_device(
    vault: &Arc<dyn KeystoreVault>,
    vault_data: &Arc<Mutex<SecretVaultData>>,
    db: &StateDb,
    discovery: &Arc<Mutex<Option<Arc<StealthDiscovery>>>>,
    rec: &PairedDeviceRecord,
    discovery_key: [u8; 32],
) -> Result<(), CoreError> {
    {
        let mut vd = vault_data.lock().await;
        let prev = vd
            .discovery_keys
            .insert(rec.device_id.clone(), discovery_key);
        if let Err(e) = vault.save(&vd) {
            match prev {
                Some(k) => {
                    vd.discovery_keys.insert(rec.device_id.clone(), k);
                }
                None => {
                    vd.discovery_keys.remove(&rec.device_id);
                }
            }
            return Err(e.into());
        }
        if let Err(e) = db.upsert_paired_device(rec) {
            match prev {
                Some(k) => {
                    vd.discovery_keys.insert(rec.device_id.clone(), k);
                }
                None => {
                    vd.discovery_keys.remove(&rec.device_id);
                }
            }
            let _ = vault.save(&vd);
            return Err(e.into());
        }
    }
    if let Some(disc) = discovery.lock().await.as_ref() {
        disc.set_paired_key(rec.device_id.clone(), discovery_key);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn connect_paired_with(
    identity: &Arc<DeviceIdentity>,
    db: &StateDb,
    storage: &Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
    ledger: &VolumeSpaceLedger,
    sessions: &Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    events: &broadcast::Sender<NodeEvent>,
    peer_device_id: &str,
    override_addr: Option<SocketAddr>,
    speed_mode: &Arc<std::sync::RwLock<SpeedLimitMode>>,
    remote: &Arc<RemoteControlContext>,
) -> Result<(), CoreError> {
    if let Some(sess) = sessions.lock().await.get(peer_device_id) {
        if !sess.is_closed() {
            return Ok(());
        }
    }
    let rec = db
        .get_paired_device(peer_device_id)?
        .ok_or(CoreError::UntrustedPeer)?;
    if rec.revoked {
        return Err(CoreError::UntrustedPeer);
    }

    let target_addr = override_addr
        .or_else(|| rec.last_addr.as_deref().and_then(|s| s.parse().ok()))
        .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;

    let mut stream = dial_direct(target_addr, Duration::from_secs(3), None, None).await?;
    let (mut transport, remote_pk, _) = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        write_handshake_mode(&mut stream, HandshakeMode::NoiseIK).await?;
        let mut hs = NoiseHandshake::new_ik_initiator(identity, &rec.static_pk)?;
        let m1 = hs.write_message(&[])?;
        write_handshake_msg(&mut stream, &m1).await?;
        let m2 = read_handshake_msg(&mut stream).await?;
        hs.read_message(&m2)?;
        hs.into_transport().map_err(CoreError::Crypto)
    })
    .await
    .map_err(|_| CoreError::Timeout)??;
    if remote_pk != rec.static_pk {
        return Err(CoreError::RemoteKeyMismatch);
    }

    // Send an authenticated transport frame immediately so the responder proves
    // initiator freshness before replacing any existing session or updating `last_addr`.
    let confirm = Frame::new(FrameType::Ping, 0, Vec::new());
    tokio::time::timeout(
        HANDSHAKE_TIMEOUT,
        write_single_frame(&mut stream, &mut transport, &confirm),
    )
    .await
    .map_err(|_| CoreError::Timeout)??;

    let _ = db.update_last_addr(peer_device_id, &target_addr.to_string(), now_unix());

    let session = ActiveSession::spawn_with_speed(
        peer_device_id.to_string(),
        stream,
        transport,
        storage.clone(),
        ledger.clone(),
        db.clone(),
        events.clone(),
        speed_mode.clone(),
        remote.clone(),
    );
    if !install_session(sessions, db, peer_device_id, session.clone(), true).await {
        return Err(CoreError::UntrustedPeer);
    }
    session.send_hello("", DeviceKind::Other, 0).await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn handle_incoming_tcp(
    mut stream: TcpStream,
    remote_addr: SocketAddr,
    local_listen_port: u16,
    config: NodeConfig,
    identity: Arc<DeviceIdentity>,
    vault: Arc<dyn KeystoreVault>,
    vault_data: Arc<Mutex<SecretVaultData>>,
    db: StateDb,
    storage: Arc<std::sync::RwLock<Arc<dyn ReceiveStorage>>>,
    ledger: VolumeSpaceLedger,
    gate: Arc<Mutex<PairingGate>>,
    sas_sem: Arc<Semaphore>,
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    events: broadcast::Sender<NodeEvent>,
    discovery: Arc<Mutex<Option<Arc<StealthDiscovery>>>>,
    speed_mode: Arc<std::sync::RwLock<SpeedLimitMode>>,
    remote: Arc<RemoteControlContext>,
) -> Result<(), CoreError> {
    let mode = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_handshake_mode(&mut stream))
        .await
        .map_err(|_| CoreError::Timeout)??;
    match mode {
        HandshakeMode::NoiseXX => {
            // Reject immediately if neither 60s pair window nor valid QR token is active.
            let allows = gate.lock().await.allows_xx();
            if !allows {
                return Err(CoreError::PairingRejected("pairing window closed".into()));
            }

            let (mut transport, remote_pk, handshake_hash) =
                tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                    let mut hs = NoiseHandshake::new_xx_responder(&identity)?;
                    let m1 = read_handshake_msg(&mut stream).await?;
                    hs.read_message(&m1)?;
                    let m2 = hs.write_message(&[])?;
                    write_handshake_msg(&mut stream, &m2).await?;
                    let m3 = read_handshake_msg(&mut stream).await?;
                    hs.read_message(&m3)?;
                    hs.into_transport().map_err(CoreError::Crypto)
                })
                .await
                .map_err(|_| CoreError::Timeout)??;
            let sub_ct =
                tokio::time::timeout(SAS_SUBMIT_READ_TIMEOUT, read_handshake_msg(&mut stream))
                    .await
                    .map_err(|_| CoreError::Timeout)??;
            let sub_plain = transport.decrypt(&sub_ct)?;
            let submit: PairSubmitMsg = decode_cbor(&sub_plain)?;

            let accepted = match submit.mode {
                PairMode::QrToken => {
                    let Some(tok) = submit.pair_token.as_deref() else {
                        return Err(CoreError::InvalidPairToken);
                    };
                    gate.lock().await.consume_qr_token(tok)
                }
                PairMode::DiscoverySas => {
                    let (window_open, auto_ok, verifier) = {
                        let g = gate.lock().await;
                        (
                            g.window_until.is_some_and(|t| Instant::now() < t),
                            g.auto_confirm_sas,
                            g.sas_verifier.clone(),
                        )
                    };
                    if !submit.sas_confirmed || !window_open {
                        false
                    } else if auto_ok {
                        true
                    } else if let Some(v) = verifier {
                        let ip_ok = {
                            let mut g = gate.lock().await;
                            let entry = g.active_sas_ips.entry(remote_addr.ip()).or_insert(0);
                            if *entry >= MAX_CONCURRENT_SAS_PER_IP {
                                false
                            } else {
                                *entry += 1;
                                true
                            }
                        };
                        if !ip_ok {
                            tracing::warn!(ip = %remote_addr.ip(), "concurrent inbound SAS verifier limit reached for IP; rejecting");
                            false
                        } else {
                            let res = if let Ok(_sas_permit) = sas_sem.clone().try_acquire_owned() {
                                let sas = derive_sas(&handshake_hash);
                                tokio::time::timeout(
                                    Duration::from_secs(35),
                                    v(sas, submit.device_name.clone()),
                                )
                                .await
                                .unwrap_or(false)
                            } else {
                                tracing::warn!("too many concurrent inbound SAS verifiers; rejecting");
                                false
                            };
                            let mut g = gate.lock().await;
                            if let Some(cnt) = g.active_sas_ips.get_mut(&remote_addr.ip()) {
                                *cnt = cnt.saturating_sub(1);
                                if *cnt == 0 {
                                    g.active_sas_ips.remove(&remote_addr.ip());
                                }
                            }
                            res
                        }
                    } else {
                        false
                    }
                }
            };

            let status = if accepted {
                PairStatus::Accepted
            } else if submit.mode == PairMode::QrToken {
                PairStatus::InvalidToken
            } else {
                PairStatus::Rejected
            };

            let reply = PairResultMsg {
                status,
                reason: if accepted {
                    None
                } else {
                    Some("pairing rejected or invalid token".into())
                },
                device_name: Some(config.device_name),
                device_kind: Some(config.device_kind),
                listen_port: Some(local_listen_port),
            };
            let reply_ct = transport.encrypt(&encode_cbor(&reply)?)?;
            tokio::time::timeout(HANDSHAKE_TIMEOUT, write_handshake_msg(&mut stream, &reply_ct))
                .await
                .map_err(|_| CoreError::Timeout)??;

            if !accepted {
                return Err(CoreError::PairingRejected("denied".into()));
            }

            let disc_key = derive_discovery_key(&handshake_hash);
            let peer_id_hex = to_hex(&derive_device_id(&remote_pk));
            let last_addr = if submit.listen_port > 0 {
                Some(SocketAddr::new(remote_addr.ip(), submit.listen_port).to_string())
            } else {
                None
            };
            let rec = PairedDeviceRecord {
                device_id: peer_id_hex.clone(),
                static_pk: remote_pk,
                alias: submit.device_name,
                device_kind: submit.device_kind,
                last_addr,
                last_seen_unix: now_unix(),
                receive_policy: ReceivePolicy::Auto,
                agent_send_allowed: true,
                revoked: false,
                paired_at_unix: now_unix(),
                remote_control_allowed: false,
                remote_control_scopes: Vec::new(),
            };
            commit_paired_device(&vault, &vault_data, &db, &discovery, &rec, *disc_key).await?;

            let session = ActiveSession::spawn_with_speed(
                peer_id_hex.clone(),
                stream,
                transport,
                storage,
                ledger,
                db.clone(),
                events,
                speed_mode,
                remote,
            );
            install_session(&sessions, &db, &peer_id_hex, session, false).await;
            Ok(())
        }
        HandshakeMode::NoiseIK => {
            let mut hs = NoiseHandshake::new_ik_responder(&identity)?;
            let m1 = tokio::time::timeout(HANDSHAKE_TIMEOUT, read_handshake_msg(&mut stream))
                .await
                .map_err(|_| CoreError::Timeout)??;
            hs.read_message(&m1)?;
            let remote_pk = hs.remote_static_pk().ok_or(CoreError::UntrustedPeer)?;
            let peer_id_hex = to_hex(&derive_device_id(&remote_pk));

            // Strictly drop unknown or revoked peers BEFORE sending response message 2!
            let rec = db.get_paired_device(&peer_id_hex)?;
            let trusted_rec = rec
                .filter(|r| !r.revoked && r.static_pk == remote_pk)
                .ok_or(CoreError::UntrustedPeer)?;

            let m2 = hs.write_message(&[])?;
            tokio::time::timeout(HANDSHAKE_TIMEOUT, write_handshake_msg(&mut stream, &m2))
                .await
                .map_err(|_| CoreError::Timeout)??;
            let (mut transport, _, _) = hs.into_transport()?;

            // Require one authenticated encrypted transport frame before updating `last_addr`
            // or superseding an existing active session (defeats replayed `Noise_IK` `m1` packets).
            let first_frame = tokio::time::timeout(
                HANDSHAKE_TIMEOUT,
                read_single_frame(&mut stream, &mut transport),
            )
            .await
            .map_err(|_| CoreError::Timeout)??;

            // Never overwrite `last_addr` port with peer's ephemeral outbound TCP source port;
            // keep the previously known listen port while refreshing IP and last_seen.
            if let Some(prev_port) = trusted_rec
                .last_addr
                .as_deref()
                .and_then(|s| s.parse::<SocketAddr>().ok())
                .map(|a| a.port())
                .filter(|&p| p > 0)
            {
                let refreshed = SocketAddr::new(remote_addr.ip(), prev_port).to_string();
                let _ = db.update_last_addr(&peer_id_hex, &refreshed, now_unix());
            } else {
                let _ = db.update_last_seen(&peer_id_hex, now_unix());
            }
            let session = ActiveSession::spawn_with_initial_frame(
                peer_id_hex.clone(),
                stream,
                transport,
                storage,
                ledger,
                db.clone(),
                events,
                Some(first_frame),
                speed_mode,
                remote,
            );
            if !install_session(&sessions, &db, &peer_id_hex, session, true).await {
                return Err(CoreError::UntrustedPeer);
            }
            Ok(())
        }
    }
}
