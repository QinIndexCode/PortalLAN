use portallan_crypto::discovery::{open_beacon, seal_beacon, BEACON_LEN, ROLE_PROBE, ROLE_REPLY};
use portallan_proto::{DEFAULT_UDP_PORT, DISCOVERY_WINDOW_SECS, MULTICAST_ADDR_V4};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::{BTreeMap, HashMap};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;

const REPLAY_CACHE_MAX_ENTRIES: usize = 1024;

pub fn should_initiate_ik(local_device_id: &[u8; 16], remote_device_id: &[u8; 16]) -> bool {
    local_device_id > remote_device_id
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Stealth UDP discovery using 48-byte AEAD beacons bound to 5-minute time windows.
/// Emits no plaintext device name, OS info, or listening port.
pub struct StealthDiscovery {
    socket: Arc<UdpSocket>,
    multicast_addr: SocketAddr,
    paired_keys: Arc<RwLock<BTreeMap<String, [u8; 32]>>>,
    seen_nonces: Arc<Mutex<HashMap<[u8; 16], Instant>>>,
    local_tcp_port: u16,
}

impl StealthDiscovery {
    pub fn bind(
        udp_port: u16,
        local_tcp_port: u16,
        join_multicast: bool,
    ) -> io::Result<Self> {
        let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock.set_reuse_address(true)?;
        sock.set_nonblocking(true)?;
        let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, udp_port);
        sock.bind(&bind_addr.into())?;

        let mcast_ip: Ipv4Addr = MULTICAST_ADDR_V4.parse().unwrap();
        if join_multicast {
            if let Err(e) = sock.join_multicast_v4(&mcast_ip, &Ipv4Addr::UNSPECIFIED) {
                tracing::warn!("join_multicast_v4 failed on {}: {e}", mcast_ip);
            }
        }
        let std_udp: std::net::UdpSocket = sock.into();
        let socket = UdpSocket::from_std(std_udp)?;
        // When bound to ephemeral port 0 (e.g. NodeConfig::default), still probe DEFAULT_UDP_PORT.
        let target_port = if udp_port == 0 {
            DEFAULT_UDP_PORT
        } else {
            udp_port
        };
        Ok(Self {
            socket: Arc::new(socket),
            multicast_addr: SocketAddr::V4(SocketAddrV4::new(mcast_ip, target_port)),
            paired_keys: Arc::new(RwLock::new(BTreeMap::new())),
            seen_nonces: Arc::new(Mutex::new(HashMap::new())),
            local_tcp_port,
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn set_paired_key(&self, device_id_hex: String, key: [u8; 32]) {
        self.paired_keys.write().unwrap().insert(device_id_hex, key);
    }

    pub fn remove_paired_key(&self, device_id_hex: &str) {
        self.paired_keys.write().unwrap().remove(device_id_hex);
    }

    /// Sends one 48-byte stealth beacon per paired device to the multicast group (or custom target for tests).
    pub async fn broadcast_probes(&self, target_override: Option<SocketAddr>) -> io::Result<usize> {
        let keys: Vec<[u8; 32]> = self.paired_keys.read().unwrap().values().copied().collect();
        let target = target_override.unwrap_or(self.multicast_addr);
        let now = unix_now();
        let mut sent = 0usize;
        for key in keys {
            let pkt = seal_beacon(&key, now, self.local_tcp_port, ROLE_PROBE);
            if self.socket.send_to(&pkt, target).await.is_ok() {
                sent += 1;
            }
        }
        Ok(sent)
    }

    /// Receives a single beacon packet, checks paired keys across `{cur-1, cur, cur+1}` windows,
    /// replies unicast with an authenticated beacon if it was a probe, and returns `(device_id_hex, tcp_addr)`.
    pub async fn recv_one(&self) -> io::Result<Option<(String, SocketAddr)>> {
        let mut buf = [0u8; 256];
        let (len, from) = self.socket.recv_from(&mut buf).await?;
        if len != BEACON_LEN {
            return Ok(None);
        }
        let now = unix_now();
        let matched = {
            let guard = self.paired_keys.read().unwrap();
            guard.iter().find_map(|(dev_id, key)| {
                open_beacon(key, now, &buf[..BEACON_LEN]).map(|payload| (dev_id.clone(), *key, payload))
            })
        };
        let Some((device_id, key, payload)) = matched else {
            return Ok(None);
        };
        if payload.tcp_port == 0 {
            return Ok(None);
        }
        // Short replay cache covering the full {-1, 0, +1} 5-minute acceptance span.
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(&buf[..16]);
        {
            let now_inst = Instant::now();
            let ttl = Duration::from_secs(DISCOVERY_WINDOW_SECS * 3);
            let mut cache = self.seen_nonces.lock().unwrap_or_else(|e| e.into_inner());
            cache.retain(|_, seen_at| now_inst.duration_since(*seen_at) < ttl);
            if cache.contains_key(&nonce) {
                return Ok(None);
            }
            if cache.len() >= REPLAY_CACHE_MAX_ENTRIES {
                if let Some(oldest_key) = cache
                    .iter()
                    .min_by_key(|(_, t)| *t)
                    .map(|(k, _)| *k)
                {
                    cache.remove(&oldest_key);
                }
            }
            cache.insert(nonce, now_inst);
        }
        if payload.role_flags == ROLE_PROBE {
            let reply = seal_beacon(&key, now, self.local_tcp_port, ROLE_REPLY);
            let _ = self.socket.send_to(&reply, from).await;
        }
        Ok(Some((
            device_id,
            SocketAddr::new(from.ip(), payload.tcp_port),
        )))
    }

    pub fn default_port() -> u16 {
        DEFAULT_UDP_PORT
    }
}
