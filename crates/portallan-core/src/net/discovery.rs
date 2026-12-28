use portallan_crypto::discovery::{open_beacon, seal_beacon, BEACON_LEN, ROLE_PROBE, ROLE_REPLY};
use portallan_proto::{DEFAULT_UDP_PORT, MULTICAST_ADDR_V4};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::BTreeMap;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::net::UdpSocket;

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
            let _ = sock.join_multicast_v4(&mcast_ip, &Ipv4Addr::UNSPECIFIED);
        }
        let std_udp: std::net::UdpSocket = sock.into();
        let socket = UdpSocket::from_std(std_udp)?;
        let target_port = if udp_port == 0 {
            socket.local_addr()?.port()
        } else {
            udp_port
        };
        Ok(Self {
            socket: Arc::new(socket),
            multicast_addr: SocketAddr::V4(SocketAddrV4::new(mcast_ip, target_port)),
            paired_keys: Arc::new(RwLock::new(BTreeMap::new())),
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
