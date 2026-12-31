use crate::identity::DeviceIdentity;
use crate::CryptoError;
use portallan_proto::{
    HandshakeMode, MAX_FRAME_LEN, MAX_NOISE_RECORD_LEN, NOISE_TAG_LEN, REKEY_BYTES_THRESHOLD,
    REKEY_TIME_THRESHOLD_SECS,
};
use snow::{Builder, HandshakeState, TransportState};
use std::time::Instant;

pub const NOISE_XX_PARAMS: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
pub const NOISE_IK_PARAMS: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";

/// Stateful wrapper over `snow::HandshakeState` enforcing distinct mode prologues.
pub struct NoiseHandshake {
    mode: HandshakeMode,
    state: HandshakeState,
}

impl NoiseHandshake {
    pub fn new_xx_initiator(identity: &DeviceIdentity) -> Result<Self, CryptoError> {
        let mode = HandshakeMode::NoiseXX;
        let state = Builder::new(NOISE_XX_PARAMS.parse()?)
            .local_private_key(identity.static_sk())
            .prologue(mode.prologue())
            .build_initiator()?;
        Ok(Self { mode, state })
    }

    pub fn new_xx_responder(identity: &DeviceIdentity) -> Result<Self, CryptoError> {
        let mode = HandshakeMode::NoiseXX;
        let state = Builder::new(NOISE_XX_PARAMS.parse()?)
            .local_private_key(identity.static_sk())
            .prologue(mode.prologue())
            .build_responder()?;
        Ok(Self { mode, state })
    }

    pub fn new_ik_initiator(
        identity: &DeviceIdentity,
        remote_static_pk: &[u8; 32],
    ) -> Result<Self, CryptoError> {
        let mode = HandshakeMode::NoiseIK;
        let state = Builder::new(NOISE_IK_PARAMS.parse()?)
            .local_private_key(identity.static_sk())
            .remote_public_key(remote_static_pk)
            .prologue(mode.prologue())
            .build_initiator()?;
        Ok(Self { mode, state })
    }

    pub fn new_ik_responder(identity: &DeviceIdentity) -> Result<Self, CryptoError> {
        let mode = HandshakeMode::NoiseIK;
        let state = Builder::new(NOISE_IK_PARAMS.parse()?)
            .local_private_key(identity.static_sk())
            .prologue(mode.prologue())
            .build_responder()?;
        Ok(Self { mode, state })
    }

    pub fn mode(&self) -> HandshakeMode {
        self.mode
    }

    pub fn is_handshake_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }

    pub fn write_message(&mut self, payload: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut buf = vec![0u8; MAX_NOISE_RECORD_LEN];
        let n = self.state.write_message(payload, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    pub fn read_message(&mut self, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
        let mut buf = vec![0u8; MAX_NOISE_RECORD_LEN];
        let n = self.state.read_message(message, &mut buf)?;
        buf.truncate(n);
        Ok(buf)
    }

    /// Peek remote static key once available (e.g. after IK message 1 on responder).
    pub fn remote_static_pk(&self) -> Option<[u8; 32]> {
        let slice = self.state.get_remote_static()?;
        slice.try_into().ok()
    }

    /// Transition into encrypted transport mode returning the peer static key and handshake hash.
    pub fn into_transport(self) -> Result<(NoiseTransport, [u8; 32], [u8; 32]), CryptoError> {
        if !self.state.is_handshake_finished() {
            return Err(CryptoError::HandshakeIncomplete);
        }
        let remote_pk: [u8; 32] = self
            .state
            .get_remote_static()
            .ok_or(CryptoError::MissingRemoteStatic)?
            .try_into()
            .map_err(|_| CryptoError::MissingRemoteStatic)?;
        let raw_hash = self.state.get_handshake_hash();
        let mut handshake_hash = [0u8; 32];
        let copy_len = raw_hash.len().min(32);
        handshake_hash[..copy_len].copy_from_slice(&raw_hash[..copy_len]);
        let transport = self.state.into_transport_mode()?;
        Ok((
            NoiseTransport {
                state: transport,
                bytes_sent: 0,
                bytes_recv: 0,
                last_rekey_at: Instant::now(),
                last_rekey_sent: 0,
            },
            remote_pk,
            handshake_hash,
        ))
    }
}

/// Encrypted full-duplex Noise transport with unidirectional rekeying.
pub struct NoiseTransport {
    state: TransportState,
    bytes_sent: u64,
    bytes_recv: u64,
    last_rekey_at: Instant,
    last_rekey_sent: u64,
}

impl NoiseTransport {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if plaintext.len() > MAX_FRAME_LEN {
            return Err(CryptoError::PlaintextTooLarge(plaintext.len()));
        }
        let mut out = vec![0u8; plaintext.len() + NOISE_TAG_LEN];
        let n = self.state.write_message(plaintext, &mut out)?;
        out.truncate(n);
        self.bytes_sent = self.bytes_sent.saturating_add(n as u64);
        Ok(out)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, CryptoError> {
        if ciphertext.len() < NOISE_TAG_LEN || ciphertext.len() > MAX_NOISE_RECORD_LEN {
            return Err(CryptoError::CiphertextInvalidLength(ciphertext.len()));
        }
        let mut out = vec![0u8; ciphertext.len()];
        let n = self.state.read_message(ciphertext, &mut out)?;
        out.truncate(n);
        self.bytes_recv = self.bytes_recv.saturating_add(ciphertext.len() as u64);
        Ok(out)
    }

    /// Sender-side unidirectional rekey: call strictly AFTER sending `REKEY` control frame.
    pub fn rekey_outgoing(&mut self) {
        self.state.rekey_outgoing();
        self.last_rekey_sent = self.bytes_sent;
        self.last_rekey_at = Instant::now();
    }

    /// Receiver-side unidirectional rekey: call strictly UPON receiving `REKEY` control frame.
    pub fn rekey_incoming(&mut self) {
        self.state.rekey_incoming();
    }

    pub fn should_rekey_outgoing(&self) -> bool {
        self.should_rekey_outgoing_at(Instant::now())
    }

    pub fn should_rekey_outgoing_at(&self, now: Instant) -> bool {
        let elapsed_secs = now
            .saturating_duration_since(self.last_rekey_at)
            .as_secs();
        self.bytes_sent.saturating_sub(self.last_rekey_sent) >= REKEY_BYTES_THRESHOLD
            || elapsed_secs >= REKEY_TIME_THRESHOLD_SECS
    }

    pub fn bytes_sent(&self) -> u64 {
        self.bytes_sent
    }

    pub fn bytes_recv(&self) -> u64 {
        self.bytes_recv
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noise_xx_and_unidirectional_rekey() {
        let a = DeviceIdentity::generate().unwrap();
        let b = DeviceIdentity::generate().unwrap();

        let mut init = NoiseHandshake::new_xx_initiator(&a).unwrap();
        let mut resp = NoiseHandshake::new_xx_responder(&b).unwrap();

        let m1 = init.write_message(&[]).unwrap();
        resp.read_message(&m1).unwrap();
        let m2 = resp.write_message(&[]).unwrap();
        init.read_message(&m2).unwrap();
        let m3 = init.write_message(&[]).unwrap();
        resp.read_message(&m3).unwrap();

        let (mut ta, b_pk_seen, ha) = init.into_transport().unwrap();
        let (mut tb, a_pk_seen, hb) = resp.into_transport().unwrap();
        assert_eq!(b_pk_seen, *b.static_pk());
        assert_eq!(a_pk_seen, *a.static_pk());
        assert_eq!(ha, hb);

        let ct = ta.encrypt(b"before rekey").unwrap();
        assert_eq!(tb.decrypt(&ct).unwrap(), b"before rekey");

        // Unidirectional rekey A -> B must NOT disturb B -> A.
        let rekey_notice = ta.encrypt(b"REKEY").unwrap();
        assert_eq!(tb.decrypt(&rekey_notice).unwrap(), b"REKEY");
        ta.rekey_outgoing();
        tb.rekey_incoming();

        // Both directions continue cleanly.
        let ct_a2b = ta.encrypt(b"after rekey a->b").unwrap();
        assert_eq!(tb.decrypt(&ct_a2b).unwrap(), b"after rekey a->b");

        let ct_b2a = tb.encrypt(b"unchanged b->a").unwrap();
        assert_eq!(ta.decrypt(&ct_b2a).unwrap(), b"unchanged b->a");
    }

    #[test]
    fn noise_ik_and_prologue_mismatch_rejected() {
        let a = DeviceIdentity::generate().unwrap();
        let b = DeviceIdentity::generate().unwrap();

        let mut init = NoiseHandshake::new_ik_initiator(&a, b.static_pk()).unwrap();
        let mut resp = NoiseHandshake::new_ik_responder(&b).unwrap();
        let m1 = init.write_message(&[]).unwrap();
        resp.read_message(&m1).unwrap();
        assert_eq!(resp.remote_static_pk(), Some(*a.static_pk()));
        let m2 = resp.write_message(&[]).unwrap();
        init.read_message(&m2).unwrap();

        let (mut ta, _, _) = init.into_transport().unwrap();
        let (mut tb, _, _) = resp.into_transport().unwrap();
        let ct = ta.encrypt(b"ik ok").unwrap();
        assert_eq!(tb.decrypt(&ct).unwrap(), b"ik ok");

        // Cross-mode prologue mismatch must fail.
        let mut xx_init = NoiseHandshake::new_xx_initiator(&a).unwrap();
        let mut ik_resp = NoiseHandshake::new_ik_responder(&b).unwrap();
        let xm1 = xx_init.write_message(&[]).unwrap();
        assert!(ik_resp.read_message(&xm1).is_err());
    }

    #[test]
    fn rekey_outgoing_resets_time_threshold() {
        let a = DeviceIdentity::generate().unwrap();
        let b = DeviceIdentity::generate().unwrap();
        let mut init = NoiseHandshake::new_ik_initiator(&a, b.static_pk()).unwrap();
        let mut resp = NoiseHandshake::new_ik_responder(&b).unwrap();
        let m1 = init.write_message(&[]).unwrap();
        resp.read_message(&m1).unwrap();
        let m2 = resp.write_message(&[]).unwrap();
        init.read_message(&m2).unwrap();
        let (mut ta, _, _) = init.into_transport().unwrap();

        let start = Instant::now();
        let after_24h = start + std::time::Duration::from_secs(REKEY_TIME_THRESHOLD_SECS + 1);
        assert!(!ta.should_rekey_outgoing_at(start));
        assert!(ta.should_rekey_outgoing_at(after_24h));
        ta.rekey_outgoing();
        assert!(
            !ta.should_rekey_outgoing(),
            "rekey_outgoing must reset the 24h rekey timer"
        );
        // Advancing another 24h+1s from after rekey triggers rekey again.
        let before_next_24h =
            ta.last_rekey_at + std::time::Duration::from_secs(REKEY_TIME_THRESHOLD_SECS - 1);
        assert!(!ta.should_rekey_outgoing_at(before_next_24h));
        assert!(ta.should_rekey_outgoing_at(
            ta.last_rekey_at + std::time::Duration::from_secs(REKEY_TIME_THRESHOLD_SECS + 1)
        ));
    }
}
