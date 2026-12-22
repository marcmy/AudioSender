use anyhow::{Context, Result};
use socket2::{Domain, Protocol, Socket, Type};
use std::io::{Error, ErrorKind};
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};

/// Over half a second of PCM, so that a briefly delayed thread loses nothing.
const RECEIVE_BUFFER: usize = 128 * 1024;

/// Socket for streaming. The port is exclusive: a second sender gets an error rather than
/// silently stealing packets.
pub fn stream_socket(addr: SocketAddr) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
    let _ = socket.set_recv_buffer_size(RECEIVE_BUFFER);
    socket.bind(&addr.into()).map_err(|e| match e.kind() {
        ErrorKind::AddrInUse => {
            anyhow::anyhow!("UDP port {} is in use, probably by another AudioSender", addr.port())
        }
        _ => e.into(),
    })?;
    Ok(socket.into())
}

/// Socket for announcements. The port is shared, so that several receivers can run at once.
pub fn discovery_socket(port: u16) -> Result<UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_os = "macos")]
    socket.set_reuse_port(true)?;
    let addr = SocketAddr::from((Ipv4Addr::UNSPECIFIED, port));
    socket.bind(&addr.into()).with_context(|| format!("Cannot listen on UDP port {port}"))?;
    Ok(socket.into())
}

/// Errors after which receiving simply continues.
pub fn is_transient(e: &Error) -> bool {
    // Windows reports a datagram that is larger than our buffer, hence not one of ours.
    const WSAEMSGSIZE: i32 = 10040;
    let oversized = cfg!(windows) && e.raw_os_error() == Some(WSAEMSGSIZE);
    // ConnectionReset: an earlier packet reached a computer where nobody listens.
    oversized
        || matches!(
            e.kind(),
            ErrorKind::WouldBlock
                | ErrorKind::TimedOut
                | ErrorKind::Interrupted
                | ErrorKind::ConnectionReset
        )
}
