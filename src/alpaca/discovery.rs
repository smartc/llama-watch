use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use tokio::task;
use tracing::{info, error, warn};

/// Standard ASCOM Alpaca discovery port.
pub const DISCOVERY_PORT: u16 = 32227;

/// Bind the discovery socket with SO_REUSEADDR so other Alpaca servers on this
/// host can answer discovery too.  On Linux every socket sharing the port gets
/// a copy of each broadcast, so each server replies with its own AlpacaPort.
/// Run alone, llama-watch behaves exactly as with a plain bind.  SO_REUSEPORT
/// is deliberately not set: it only works between sockets of the same user
/// and would load-balance probes rather than copy them.
pub fn bind_discovery_socket(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.set_broadcast(true)?;
    socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
    Ok(socket.into())
}

/// ASCOM Alpaca Discovery Service
/// Listens on UDP port 32227 for discovery broadcasts and responds with server information
pub struct DiscoveryService {
    alpaca_port: u16,
}

impl DiscoveryService {
    pub fn new(alpaca_port: u16) -> Self {
        Self { alpaca_port }
    }

    /// Start the discovery service in a background task
    pub fn start(self: Arc<Self>) {
        task::spawn_blocking(move || {
            if let Err(e) = self.run() {
                error!("Discovery service error: {}", e);
            }
        });
    }

    /// Run the discovery service (blocking)
    fn run(&self) -> Result<(), Box<dyn std::error::Error>> {
        // Bind to all interfaces on port 32227, shareable with other Alpaca servers
        let socket = bind_discovery_socket(DISCOVERY_PORT)?;

        info!("ASCOM Alpaca discovery service listening on UDP port 32227");

        let mut buf = [0u8; 1024];

        loop {
            match socket.recv_from(&mut buf) {
                Ok((len, src)) => {
                    let data = &buf[..len];

                    // ASCOM Alpaca discovery packet is "alpacadiscovery1"
                    if data == b"alpacadiscovery1" {
                        info!("Received Alpaca discovery request from {}", src);
                        self.send_response(&socket, src);
                    } else {
                        warn!("Received unknown discovery packet from {}: {:?}", src,
                              String::from_utf8_lossy(data));
                    }
                }
                Err(e) => {
                    error!("Error receiving discovery packet: {}", e);
                }
            }
        }
    }

    /// Send discovery response
    fn send_response(&self, socket: &UdpSocket, dest: SocketAddr) {
        // Response format: {"AlpacaPort": port_number}
        let response = serde_json::json!({
            "AlpacaPort": self.alpaca_port
        });

        let response_bytes = response.to_string().into_bytes();

        match socket.send_to(&response_bytes, dest) {
            Ok(_) => {
                info!("Sent discovery response to {}: AlpacaPort={}", dest, self.alpaca_port);
            }
            Err(e) => {
                error!("Failed to send discovery response to {}: {}", dest, e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn two_servers_can_share_the_discovery_port() {
        // Pick a free port, then bind it twice as two Alpaca servers would.
        let port = UdpSocket::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let a = bind_discovery_socket(port).expect("first bind");
        let b = bind_discovery_socket(port).expect("second bind on the same port");
        drop(b);
        // The remaining socket still receives on its own.
        a.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.send_to(b"alpacadiscovery1", ("127.0.0.1", port)).unwrap();
        let mut buf = [0u8; 64];
        let (n, _) = a.recv_from(&mut buf).expect("probe received");
        assert_eq!(&buf[..n], b"alpacadiscovery1");
    }
}
