//! Finding senders: each one broadcasts a small JSON message every second.

use super::protocol::{DiscoveryMessage, DISCOVERY_PORT, STREAM_PORT};
use super::socket::discovery_socket;
use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::mpsc::{channel, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

const INTERVAL: Duration = Duration::from_secs(1);

/// Broadcasts a sender's presence until dropped.
pub struct Announcer {
    stop: Option<Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Announcer {
    pub fn start(name: &str, stream_port: u16) -> Result<Self> {
        let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_broadcast(true)?;
        let message = serde_json::to_vec(&DiscoveryMessage {
            server_name: name.to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            port: Some(stream_port),
        })?;
        let (stop, stopped) = channel();
        let thread = thread::Builder::new().name("announce".into()).spawn(move || loop {
            for addr in broadcast_addresses() {
                // Fails while a network is down; the next round may succeed.
                let _ = socket.send_to(&message, (addr, DISCOVERY_PORT));
            }
            if stopped.recv_timeout(INTERVAL) != Err(RecvTimeoutError::Timeout) {
                return;
            }
        })?;
        Ok(Self { stop: Some(stop), thread: Some(thread) })
    }
}

impl Drop for Announcer {
    fn drop(&mut self) {
        self.stop.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// The global broadcast address leaves through one network only, which may be a virtual
/// adapter, so every network is addressed by itself as well.
fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let mut all = vec![Ipv4Addr::BROADCAST];
    for interface in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = interface.addr {
            if let (false, Some(addr)) = (v4.ip.is_loopback(), v4.broadcast) {
                if !all.contains(&addr) {
                    all.push(addr);
                }
            }
        }
    }
    all
}

#[derive(Clone, Debug, PartialEq)]
pub struct FoundSender {
    pub name: String,
    pub addr: SocketAddr,
}

/// Listens for senders.
pub struct Browser(UdpSocket);

impl Browser {
    pub fn new() -> Result<Self> {
        let socket = discovery_socket(DISCOVERY_PORT)?;
        socket.set_nonblocking(true)?;
        Ok(Self(socket))
    }

    /// Returns an announcement if one is waiting.
    pub fn poll(&self) -> Option<FoundSender> {
        let mut buf = [0u8; 1024];
        loop {
            let (n, from) = self.0.recv_from(&mut buf).ok()?;
            if let Some(found) = parse(&buf[..n], from.ip()) {
                return Some(found);
            }
        }
    }
}

fn parse(data: &[u8], from: IpAddr) -> Option<FoundSender> {
    let message: DiscoveryMessage = serde_json::from_slice(data).ok()?;
    let addr = SocketAddr::new(from, message.port.unwrap_or(STREAM_PORT));
    Some(FoundSender { name: message.server_name, addr })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FROM: IpAddr = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2));

    #[test]
    fn understands_announcements_from_0_1_0() {
        let found = parse(br#"{"server_name":"PC","version":"0.1.0"}"#, FROM).unwrap();
        assert_eq!((&*found.name, found.addr), ("PC", SocketAddr::new(FROM, 59200)));
    }

    #[test]
    fn ignores_other_traffic() {
        assert_eq!(parse(b"M-SEARCH * HTTP/1.1", FROM), None);
    }
}
