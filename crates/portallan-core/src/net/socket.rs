use portallan_proto::{DEFAULT_TCP_PORT, TCP_PORT_FALLBACK_RANGE};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};

const TCP_KEEPALIVE_IDLE: Duration = Duration::from_secs(20);
const TCP_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
/// Requested kernel socket send/receive buffer size (1 MiB; failures are ignored).
const TCP_SOCKET_BUFFER_BYTES: usize = 1024 * 1024;

/// Enables OS-level TCP keepalive and tunes socket buffers on active sockets (connect + accept).
pub fn enable_tcp_keepalive(stream: &TcpStream) {
    let keepalive = TcpKeepalive::new()
        .with_time(TCP_KEEPALIVE_IDLE)
        .with_interval(TCP_KEEPALIVE_INTERVAL);
    let sock = SockRef::from(stream);
    let _ = sock.set_send_buffer_size(TCP_SOCKET_BUFFER_BYTES);
    let _ = sock.set_recv_buffer_size(TCP_SOCKET_BUFFER_BYTES);
    let _ = sock.set_tcp_keepalive(&keepalive);
}

/// Binds a raw TCP listener on `preferred_port` (or falls back through `41900..=41910`, then ephemeral `0`).
pub async fn bind_tcp_listener(
    bind_ip: IpAddr,
    preferred_port: u16,
) -> io::Result<(TcpListener, u16)> {
    let mut candidates = vec![preferred_port];
    if preferred_port == DEFAULT_TCP_PORT {
        for p in TCP_PORT_FALLBACK_RANGE {
            if p != preferred_port {
                candidates.push(p);
            }
        }
    }
    candidates.push(0);

    let mut last_err = None;
    for port in candidates {
        let addr = SocketAddr::new(bind_ip, port);
        match TcpListener::bind(addr).await {
            Ok(listener) => {
                let actual = listener.local_addr()?.port();
                return Ok((listener, actual));
            }
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                last_err = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::AddrInUse, "no free port")))
}

/// Opens a raw TCP connection bypassing HTTP/SOCKS system proxies.
/// On Windows, when `unicast_if_index` is supplied, pins outbound traffic to that physical NIC
/// to avoid being swallowed by TUN virtual interfaces.
pub async fn connect_raw_tcp(
    target: SocketAddr,
    bind_source_ip: Option<Ipv4Addr>,
    unicast_if_index: Option<u32>,
) -> io::Result<TcpStream> {
    let domain = Domain::for_address(target);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    socket.set_nodelay(true)?;

    if let Some(src_ip) = bind_source_ip {
        if target.is_ipv4() && !target.ip().is_loopback() {
            socket.bind(&SocketAddr::new(IpAddr::V4(src_ip), 0).into())?;
        }
    }

    #[cfg(windows)]
    if let Some(if_idx) = unicast_if_index {
        if target.is_ipv4() && !target.ip().is_loopback() {
            set_windows_unicast_if(&socket, if_idx);
        }
    }
    #[cfg(not(windows))]
    let _ = unicast_if_index;

    let tokio_sock = tokio::net::TcpSocket::from_std_stream(socket.into());
    let stream = tokio_sock.connect(target).await?;
    let _ = stream.set_nodelay(true);
    enable_tcp_keepalive(&stream);
    Ok(stream)
}

#[cfg(windows)]
fn set_windows_unicast_if(socket: &Socket, if_index: u32) {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{setsockopt, IPPROTO_IP, IP_UNICAST_IF};

    // Windows expects network byte order for IP_UNICAST_IF on IPv4.
    let val = if_index.to_be();
    unsafe {
        let _ = setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_UNICAST_IF,
            &val as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        );
    }
}
