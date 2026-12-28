/// Pure protocol session state machine (sans-I/O) used to enforce valid transitions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    PairWindow,
    Discovering,
    Dialing,
    HandshakingXX,
    HandshakingIK,
    SasVerify,
    Authenticated,
    ActiveTransfer,
    ResumingWait,
    Revoked,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    OpenPairWindow,
    ClosePairWindow,
    StartDiscovery,
    BeginDial,
    AcceptXX,
    AcceptIK,
    HandshakeXXDoneSas,
    HandshakeXXDoneQrVerified,
    HandshakeIKDoneTrusted,
    ConfirmSas,
    Reject,
    OfferAccepted,
    TransferFinished,
    ConnectionLostResumable,
    Revoke,
    Close,
}

impl SessionState {
    pub fn transition(self, event: SessionEvent) -> Option<Self> {
        use SessionEvent as E;
        use SessionState as S;
        match (self, event) {
            (S::Idle, E::OpenPairWindow) => Some(S::PairWindow),
            (S::PairWindow, E::ClosePairWindow) => Some(S::Idle),
            (S::Idle, E::StartDiscovery) => Some(S::Discovering),
            (S::Discovering, E::BeginDial) | (S::Idle, E::BeginDial) => Some(S::Dialing),
            (S::PairWindow, E::AcceptXX) => Some(S::HandshakingXX),
            (S::Dialing, E::AcceptXX) => Some(S::HandshakingXX),
            (S::Dialing, E::AcceptIK) | (S::Idle, E::AcceptIK) | (S::ResumingWait, E::AcceptIK) => {
                Some(S::HandshakingIK)
            }
            (S::HandshakingXX, E::HandshakeXXDoneSas) => Some(S::SasVerify),
            (S::HandshakingXX, E::HandshakeXXDoneQrVerified) => Some(S::Authenticated),
            (S::SasVerify, E::ConfirmSas) => Some(S::Authenticated),
            (S::HandshakingIK, E::HandshakeIKDoneTrusted) => Some(S::Authenticated),
            (S::Authenticated, E::OfferAccepted) => Some(S::ActiveTransfer),
            (S::ActiveTransfer, E::TransferFinished) => Some(S::Authenticated),
            (S::ActiveTransfer, E::ConnectionLostResumable) => Some(S::ResumingWait),
            (S::Authenticated, E::Revoke) | (S::ActiveTransfer, E::Revoke) => Some(S::Revoked),
            (_, E::Reject) | (_, E::Close) => Some(S::Closed),
            (S::Closed, E::StartDiscovery) | (S::Closed, E::OpenPairWindow) => Some(S::Idle),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unauthorized_xx_when_idle_is_rejected() {
        assert_eq!(SessionState::Idle.transition(SessionEvent::AcceptXX), None);
        assert_eq!(
            SessionState::PairWindow.transition(SessionEvent::AcceptXX),
            Some(SessionState::HandshakingXX)
        );
    }

    #[test]
    fn valid_transfer_and_resume_cycle() {
        let s = SessionState::Idle
            .transition(SessionEvent::AcceptIK)
            .unwrap()
            .transition(SessionEvent::HandshakeIKDoneTrusted)
            .unwrap()
            .transition(SessionEvent::OfferAccepted)
            .unwrap()
            .transition(SessionEvent::ConnectionLostResumable)
            .unwrap()
            .transition(SessionEvent::AcceptIK)
            .unwrap()
            .transition(SessionEvent::HandshakeIKDoneTrusted)
            .unwrap();
        assert_eq!(s, SessionState::Authenticated);
    }
}
