//! TCP and WebSocket transports, both with DNS, Noise and Yamux.
//!
//! - `/ip4|dns4/…/tcp/N`: plain TCP, between nodes that can reach each
//!   other directly (e.g. inside Render's private network).
//! - `/…/tcp/N/ws` and `/…/tcp/443/wss`: libp2p over WebSocket. Hosts that
//!   only expose HTTP(S) publicly (Render web services) can still accept
//!   peers this way: the platform terminates TLS on 443 and forwards a plain
//!   WebSocket to the node's `/ws` listener. Dialing `wss` verifies the
//!   server certificate against the standard web roots. Noise still
//!   authenticates the peer end to end, whatever the proxy does.

use libp2p::{core::upgrade::Version, dns, noise, tcp, websocket, yamux, Transport};
use std::time::Duration;

pub fn build_transport(
    keypair: &libp2p::identity::Keypair,
) -> std::io::Result<
    libp2p::core::transport::Boxed<(libp2p::PeerId, libp2p::core::muxing::StreamMuxerBox)>,
> {
    let tcp = || tcp::tokio::Transport::new(tcp::Config::default().nodelay(true));

    // DNS resolution for /dns4 and /dns6 addresses, on both transports.
    let plain = dns::tokio::Transport::system(tcp())?;
    let ws = websocket::WsConfig::new(dns::tokio::Transport::system(tcp())?);

    // TCP rejects addresses ending in /ws or /wss, so each address is
    // handled by the transport it names.
    Ok(ws
        .or_transport(plain)
        .upgrade(Version::V1)
        .authenticate(
            noise::Config::new(keypair)
                .map_err(|e| std::io::Error::other(format!("noise keypair: {}", e)))?,
        )
        .multiplex(yamux::Config::default())
        .timeout(Duration::from_secs(20))
        .boxed())
}

/// Whether `addr` is a WebSocket address (`/ws` or `/wss`).
pub fn is_websocket(addr: &libp2p::Multiaddr) -> bool {
    use libp2p::multiaddr::Protocol;
    addr.iter()
        .any(|p| matches!(p, Protocol::Ws(_) | Protocol::Wss(_)))
}
