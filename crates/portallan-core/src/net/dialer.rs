use super::socket::connect_raw_tcp;
use crate::CoreError;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::task::JoinSet;

/// Staggered concurrent dialer (Happy-Eyeballs style) for multi-candidate QR pairing.
/// First TCP connection that succeeds wins; all remaining attempts are aborted immediately.
pub async fn dial_candidates_concurrent(
    addrs: &[SocketAddr],
    per_attempt_timeout: Duration,
    bind_source_ip: Option<Ipv4Addr>,
    unicast_if_index: Option<u32>,
) -> Result<(TcpStream, SocketAddr), CoreError> {
    if addrs.is_empty() {
        return Err(CoreError::AllCandidatesFailed);
    }
    let mut set = JoinSet::new();
    for (idx, &addr) in addrs.iter().enumerate() {
        let delay = Duration::from_millis((idx as u64) * 50);
        set.spawn(async move {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let res = tokio::time::timeout(
                per_attempt_timeout,
                connect_raw_tcp(addr, bind_source_ip, unicast_if_index),
            )
            .await;
            match res {
                Ok(Ok(stream)) => Ok((stream, addr)),
                _ => Err(addr),
            }
        });
    }

    while let Some(joined) = set.join_next().await {
        if let Ok(Ok(connected)) = joined {
            set.abort_all();
            return Ok(connected);
        }
    }
    Err(CoreError::AllCandidatesFailed)
}

/// Direct manual `IP:Port` connection fallback (for AP isolation / cross-subnet).
pub async fn dial_direct(
    addr: SocketAddr,
    timeout: Duration,
    bind_source_ip: Option<Ipv4Addr>,
    unicast_if_index: Option<u32>,
) -> Result<TcpStream, CoreError> {
    tokio::time::timeout(timeout, connect_raw_tcp(addr, bind_source_ip, unicast_if_index))
        .await
        .map_err(|_| CoreError::Timeout)?
        .map_err(CoreError::Io)
}
