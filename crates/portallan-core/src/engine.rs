use crate::error::CoreError;
use crate::net::dialer::dial_direct;
use crate::net::discovery::{should_initiate_ik, StealthDiscovery};
use crate::net::nic::prioritized_candidate_ips;
use crate::net::socket::bind_tcp_listener;
use crate::qr::QrPayload;
use crate::storage::db::{
    now_unix, PairedDeviceRecord, PendingTransferRecord, ReceivePolicy, StateDb,
};
use crate::storage::{ReceiveStorage, VolumeSpaceLedger};
use crate::transfer::record_io::{
    read_handshake_mode, read_handshake_msg, write_handshake_mode, write_handshake_msg,
};
use crate::transfer::session::{ActiveSession, NodeEvent, SliceHook};
use portallan_crypto::identity::{derive_device_id, to_hex, DeviceIdentity};
use portallan_crypto::keystore::{KeystoreVault, SecretVaultData};
use portallan_crypto::noise::NoiseHandshake;
use portallan_crypto::sas::{derive_discovery_key, derive_sas};
use portallan_proto::message::{
    decode_cbor, encode_cbor, DeviceKind, PairMode, PairResultMsg, PairStatus, PairSubmitMsg,
    ReceiveDestination, TextAckMsg, TransferSource,
};
use portallan_proto::{HandshakeMode, DEFAULT_TCP_PORT, OFFLINE_QUEUE_TTL_SECS, PAIR_WINDOW_SECS};
use rand::RngCore;
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, Mutex};

pub use crate::storage::db::PairedDeviceRecord as PairedDevice;
pub use crate::transfer::session::NodeEvent as EngineEvent;
pub use crate::transfer::{BatchSendResult, FileSendOutcome, SendItem, SendSource};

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
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    events: broadcast::Sender<NodeEvent>,
    discovery: Arc<Mutex<Option<Arc<StealthDiscovery>>>>,
    listen_addr: Arc<Mutex<Option<SocketAddr>>>,
    shutdown_tx: broadcast::Sender<()>,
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
            })),
            sessions: Arc::new(Mutex::new(HashMap::new())),
            events,
            discovery: Arc::new(Mutex::new(None)),
            listen_addr: Arc::new(Mutex::new(None)),
            shutdown_tx,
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
            if let Ok(disc) = StealthDiscovery::bind(self.config.udp_port, port, true) {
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
                tokio::spawn(async move {
                    loop {
                        tokio::select! {
                            _ = sd_rx.recv() => break,
                            res = disc.recv_one() => {
                                if let Ok(Some((peer_id_hex, addr))) = res {
                                    let _ = db.update_last_addr(&peer_id_hex, &addr.to_string(), now_unix());
                                    if let Some(peer_bytes) = portallan_crypto::identity::from_hex(&peer_id_hex) {
                                        if peer_bytes.len() == 16 {
                                            let mut pid = [0u8; 16];
                                            pid.copy_from_slice(&peer_bytes);
                                            let _ = should_initiate_ik(&local_id, &pid);
                                        }
                                    }
                                }
                            }
                        }
                    }
                });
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
        let sessions = self.sessions.clone();
        let events = self.events.clone();
        let discovery = self.discovery.clone();
        let config = self.config.clone();

        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = sd_rx.recv() => break,
                    accepted = listener.accept() => {
                        let Ok((stream, remote_addr)) = accepted else { break };
                        let id = identity.clone();
                        let v = vault.clone();
                        let vd = vault_data.clone();
                        let db2 = db.clone();
                        let st = storage.clone();
                        let lg = ledger.clone();
                        let gt = gate.clone();
                        let ss = sessions.clone();
                        let ev = events.clone();
                        let dc = discovery.clone();
                        let cfg = config.clone();
                        tokio::spawn(async move {
                            let _ = handle_incoming_tcp(
                                stream, remote_addr, port, cfg, id, v, vd, db2, st, lg, gt, ss, ev, dc
                            ).await;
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
        let addrs = qr.candidate_socket_addrs();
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
        };
        self.persist_paired_device(&rec, *disc_key).await?;

        let session = ActiveSession::spawn(
            peer_id_hex.clone(),
            stream,
            transport,
            self.storage.clone(),
            self.ledger.clone(),
            self.db.clone(),
            self.events.clone(),
        );
        self.sessions.lock().await.insert(peer_id_hex, session);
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
        write_handshake_mode(&mut stream, HandshakeMode::NoiseXX).await?;

        let mut hs = NoiseHandshake::new_xx_initiator(&self.identity)?;
        let m1 = hs.write_message(&[])?;
        write_handshake_msg(&mut stream, &m1).await?;
        let m2 = tokio::time::timeout(Duration::from_secs(3), read_handshake_msg(&mut stream))
            .await
            .map_err(|_| CoreError::Timeout)??;
        hs.read_message(&m2)?;
        let m3 = hs.write_message(&[])?;
        write_handshake_msg(&mut stream, &m3).await?;

        let (mut transport, remote_pk, handshake_hash) = hs.into_transport()?;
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
        write_handshake_msg(&mut stream, &ct).await?;

        if !confirmed {
            return Err(CoreError::PairingRejected("user rejected SAS".into()));
        }

        let res_ct = tokio::time::timeout(Duration::from_secs(35), read_handshake_msg(&mut stream))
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
        };
        self.persist_paired_device(&rec, *disc_key).await?;

        let session = ActiveSession::spawn(
            peer_id_hex.clone(),
            stream,
            transport,
            self.storage.clone(),
            self.ledger.clone(),
            self.db.clone(),
            self.events.clone(),
        );
        self.sessions.lock().await.insert(peer_id_hex, session);
        Ok((rec, sas))
    }

    async fn persist_paired_device(
        &self,
        rec: &PairedDeviceRecord,
        discovery_key: [u8; 32],
    ) -> Result<(), CoreError> {
        self.db.upsert_paired_device(rec)?;
        {
            let mut vd = self.vault_data.lock().await;
            vd.discovery_keys.insert(rec.device_id.clone(), discovery_key);
            self.vault.save(&vd)?;
        }
        if let Some(disc) = self.discovery.lock().await.as_ref() {
            disc.set_paired_key(rec.device_id.clone(), discovery_key);
        }
        Ok(())
    }

    /// Reconnects to a paired device via `Noise_IK` (`0x02`).
    /// Priority: explicit `override_addr` -> persisted `last_addr` -> stealth UDP probe fallback.
    pub async fn connect_paired(
        &self,
        peer_device_id: &str,
        override_addr: Option<SocketAddr>,
    ) -> Result<(), CoreError> {
        if let Some(sess) = self.sessions.lock().await.get(peer_device_id) {
            if !sess.is_closed() {
                return Ok(());
            }
        }
        let rec = self
            .db
            .get_paired_device(peer_device_id)?
            .ok_or(CoreError::UntrustedPeer)?;
        if rec.revoked {
            return Err(CoreError::UntrustedPeer);
        }

        let target_addr = override_addr
            .or_else(|| rec.last_addr.as_deref().and_then(|s| s.parse().ok()))
            .ok_or_else(|| CoreError::PeerOffline(peer_device_id.to_string()))?;

        let mut stream = dial_direct(target_addr, Duration::from_secs(3), None, None).await?;
        write_handshake_mode(&mut stream, HandshakeMode::NoiseIK).await?;

        let mut hs = NoiseHandshake::new_ik_initiator(&self.identity, &rec.static_pk)?;
        let m1 = hs.write_message(&[])?;
        write_handshake_msg(&mut stream, &m1).await?;
        let m2 = read_handshake_msg(&mut stream).await?;
        hs.read_message(&m2)?;

        let (transport, remote_pk, _) = hs.into_transport()?;
        if remote_pk != rec.static_pk {
            return Err(CoreError::RemoteKeyMismatch);
        }

        let _ = self
            .db
            .update_last_addr(peer_device_id, &target_addr.to_string(), now_unix());

        let session = ActiveSession::spawn(
            peer_device_id.to_string(),
            stream,
            transport,
            self.storage.clone(),
            self.ledger.clone(),
            self.db.clone(),
            self.events.clone(),
        );
        self.sessions
            .lock()
            .await
            .insert(peer_device_id.to_string(), session);
        Ok(())
    }

    pub async fn disconnect_peer(&self, peer_device_id: &str) {
        if let Some(s) = self.sessions.lock().await.remove(peer_device_id) {
            s.close_gracefully().await;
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
            .take_active_pending_for_peer(peer_device_id, now_unix())?;
        if items.is_empty() {
            return Ok(0);
        }
        let mut send_items = Vec::new();
        for (idx, p) in items.iter().enumerate() {
            if let Ok(si) = SendItem::from_path(
                (idx + 1) as u32,
                std::path::PathBuf::from(&p.local_path),
                p.rel_path.clone(),
            ) {
                send_items.push(si);
            }
        }
        let count = send_items.len();
        if count > 0 {
            let _ = self
                .send_batch(
                    peer_device_id,
                    uuid::Uuid::new_v4().to_string(),
                    send_items,
                    items[0].destination,
                    items[0].source,
                    None,
                    None,
                )
                .await?;
        }
        Ok(count)
    }

    pub async fn shutdown(&self) {
        let _ = self.shutdown_tx.send(());
        let list: Vec<Arc<ActiveSession>> = self.sessions.lock().await.drain().map(|(_, s)| s).collect();
        for s in list {
            s.close_gracefully().await;
        }
    }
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
    sessions: Arc<Mutex<HashMap<String, Arc<ActiveSession>>>>,
    events: broadcast::Sender<NodeEvent>,
    discovery: Arc<Mutex<Option<Arc<StealthDiscovery>>>>,
) -> Result<(), CoreError> {
    let mode = read_handshake_mode(&mut stream).await?;
    match mode {
        HandshakeMode::NoiseXX => {
            // Reject immediately if neither 60s pair window nor valid QR token is active.
            let allows = gate.lock().await.allows_xx();
            if !allows {
                return Err(CoreError::PairingRejected("pairing window closed".into()));
            }

            let mut hs = NoiseHandshake::new_xx_responder(&identity)?;
            let m1 = read_handshake_msg(&mut stream).await?;
            hs.read_message(&m1)?;
            let m2 = hs.write_message(&[])?;
            write_handshake_msg(&mut stream, &m2).await?;
            let m3 = read_handshake_msg(&mut stream).await?;
            hs.read_message(&m3)?;

            let (mut transport, remote_pk, handshake_hash) = hs.into_transport()?;
            let sub_ct = tokio::time::timeout(Duration::from_secs(5), read_handshake_msg(&mut stream))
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
                        let sas = derive_sas(&handshake_hash);
                        v(sas, submit.device_name.clone()).await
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
            write_handshake_msg(&mut stream, &reply_ct).await?;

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
            };
            db.upsert_paired_device(&rec)?;
            {
                let mut vd = vault_data.lock().await;
                vd.discovery_keys.insert(peer_id_hex.clone(), *disc_key);
                vault.save(&vd)?;
            }
            if let Some(disc) = discovery.lock().await.as_ref() {
                disc.set_paired_key(peer_id_hex.clone(), *disc_key);
            }

            let session = ActiveSession::spawn(
                peer_id_hex.clone(),
                stream,
                transport,
                storage,
                ledger,
                db,
                events,
            );
            sessions.lock().await.insert(peer_id_hex, session);
            Ok(())
        }
        HandshakeMode::NoiseIK => {
            let mut hs = NoiseHandshake::new_ik_responder(&identity)?;
            let m1 = read_handshake_msg(&mut stream).await?;
            hs.read_message(&m1)?;
            let remote_pk = hs.remote_static_pk().ok_or(CoreError::UntrustedPeer)?;
            let peer_id_hex = to_hex(&derive_device_id(&remote_pk));

            // Strictly drop unknown or revoked peers BEFORE sending response message 2!
            let rec = db.get_paired_device(&peer_id_hex)?;
            let trusted = rec
                .as_ref()
                .is_some_and(|r| !r.revoked && r.static_pk == remote_pk);
            if !trusted {
                return Err(CoreError::UntrustedPeer);
            }

            let m2 = hs.write_message(&[])?;
            write_handshake_msg(&mut stream, &m2).await?;
            let (transport, _, _) = hs.into_transport()?;

            let _ = db.update_last_addr(&peer_id_hex, &remote_addr.to_string(), now_unix());
            let session = ActiveSession::spawn(
                peer_id_hex.clone(),
                stream,
                transport,
                storage,
                ledger,
                db,
                events,
            );
            sessions.lock().await.insert(peer_id_hex, session);
            Ok(())
        }
    }
}
