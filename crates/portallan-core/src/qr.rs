use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use portallan_proto::message::{decode_cbor, encode_cbor};
use serde::{Deserialize, Serialize};
use std::net::IpAddr;

pub const QR_URI_PREFIX: &str = "portallan://pair?v=1&p=";
pub const MAX_QR_CANDIDATE_IPS: usize = 6;
pub const MAX_QR_URI_BYTES: usize = 2048;
pub const MAX_QR_RAW_CBOR_BYTES: usize = 1024;
pub const MAX_QR_TOKEN_BYTES: usize = 64;

/// Compact pairing QR payload carrying prioritized LAN candidate IPs, port, static key, and one-time token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrPayload {
    pub v: u8,
    pub ips: Vec<String>,
    pub port: u16,
    #[serde(with = "bytes_32")]
    pub pk: [u8; 32],
    pub tok: Vec<u8>,
    pub exp: u64,
}

mod bytes_32 {
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(val: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_bytes(val)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let v: Vec<u8> = serde::Deserialize::deserialize(d)?;
        v.try_into()
            .map_err(|_| serde::de::Error::custom("expected 32-byte static_pk"))
    }
}

impl QrPayload {
    pub fn new(ips: Vec<IpAddr>, port: u16, pk: [u8; 32], tok: Vec<u8>, exp: u64) -> Self {
        let ips = ips
            .into_iter()
            .take(MAX_QR_CANDIDATE_IPS)
            .map(|ip| ip.to_string())
            .collect();
        Self {
            v: 1,
            ips,
            port,
            pk,
            tok,
            exp,
        }
    }

    pub fn encode_uri(&self) -> Result<String, String> {
        let raw = encode_cbor(self).map_err(|e| e.to_string())?;
        Ok(format!("{QR_URI_PREFIX}{}", URL_SAFE_NO_PAD.encode(raw)))
    }

    pub fn decode_uri(uri: &str) -> Result<Self, String> {
        if uri.len() > MAX_QR_URI_BYTES {
            return Err("QR URI exceeds maximum length".to_string());
        }
        let b64 = uri
            .strip_prefix(QR_URI_PREFIX)
            .ok_or_else(|| "invalid PortalLAN QR URI prefix".to_string())?;
        let raw = URL_SAFE_NO_PAD
            .decode(b64)
            .map_err(|e| format!("invalid base64url: {e}"))?;
        if raw.len() > MAX_QR_RAW_CBOR_BYTES {
            return Err("QR CBOR payload exceeds maximum length".to_string());
        }
        let payload: Self = decode_cbor(&raw).map_err(|e| e.to_string())?;
        if payload.v != 1 {
            return Err(format!("unsupported QR version: {}", payload.v));
        }
        if payload.port == 0 {
            return Err("QR payload has invalid port 0".to_string());
        }
        let now_unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        // Allow up to 60s clock skew between devices before rejecting as expired.
        if payload.exp == 0 || now_unix > payload.exp.saturating_add(60) {
            return Err("QR pairing code expired".to_string());
        }
        if payload.ips.is_empty() {
            return Err("QR payload has no candidate IPs".to_string());
        }
        if payload.ips.len() > MAX_QR_CANDIDATE_IPS {
            return Err(format!(
                "QR payload exceeds max candidate IPs ({})",
                MAX_QR_CANDIDATE_IPS
            ));
        }
        if payload.tok.len() < 16 || payload.tok.len() > MAX_QR_TOKEN_BYTES {
            return Err("QR pair token length out of bounds".to_string());
        }
        Ok(payload)
    }

    pub fn candidate_socket_addrs(&self) -> Vec<std::net::SocketAddr> {
        self.ips
            .iter()
            .filter_map(|s| s.parse::<IpAddr>().ok())
            .map(|ip| std::net::SocketAddr::new(ip, self.port))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_payload_roundtrip() {
        let q = QrPayload::new(
            vec!["192.168.1.10".parse().unwrap(), "10.0.0.5".parse().unwrap()],
            41_900,
            [9u8; 32],
            vec![1u8; 16],
            1_900_000_000,
        );
        let uri = q.encode_uri().unwrap();
        let parsed = QrPayload::decode_uri(&uri).unwrap();
        assert_eq!(parsed, q);
        assert_eq!(parsed.candidate_socket_addrs().len(), 2);

        let expired = QrPayload::new(
            vec!["192.168.1.10".parse().unwrap()],
            41_900,
            [9u8; 32],
            vec![1u8; 16],
            1,
        )
        .encode_uri()
        .unwrap();
        assert!(QrPayload::decode_uri(&expired).is_err());

        let zero_port = QrPayload::new(
            vec!["192.168.1.10".parse().unwrap()],
            0,
            [9u8; 32],
            vec![1u8; 16],
            1_900_000_000,
        )
        .encode_uri()
        .unwrap();
        assert!(QrPayload::decode_uri(&zero_port).is_err());
    }
}
