//! TCP and WebSocket transports, both with DNS, a post-quantum security
//! upgrade (`pq_secure`: ML-KEM-768 key exchange, ChaCha20-Poly1305) and
//! Yamux.
//!
//! - `/ip4|dns4/…/tcp/N`: plain TCP, between nodes that can reach each
//!   other directly (e.g. inside Render's private network).
//! - `/…/tcp/N/ws` and `/…/tcp/443/wss`: libp2p over WebSocket. Hosts that
//!   only expose HTTP(S) publicly (Render web services) can still accept
//!   peers this way: the platform terminates TLS on 443 and forwards a plain
//!   WebSocket to the node's `/ws` listener. Dialing `wss` verifies the
//!   server certificate against the standard web roots. `pq_secure` still
//!   encrypts and authenticates the peer end to end, whatever the proxy does.

use libp2p::{core::upgrade::Version, dns, tcp, websocket, yamux, Transport};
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
        .authenticate(crate::pq_secure::Config::new(keypair))
        .multiplex(yamux_config())
        .timeout(Duration::from_secs(20))
        .boxed())
}

/// Yamux with a receive window that holds a whole block. With ML-DSA
/// signatures blocks run to megabytes. Under the default 256 KiB window
/// every block needs dozens of window-update round trips, and votes on
/// the same connection wait behind them.
fn yamux_config() -> yamux::Config {
    let window = u32::try_from(common::types::MAX_BLOCK_BYTES * 2).unwrap_or(u32::MAX);
    let mut config = yamux::Config::default();
    config
        .set_receive_window_size(window)
        .set_max_buffer_size(common::types::MAX_BLOCK_BYTES * 2);
    config
}

/// Whether `addr` is a WebSocket address (`/ws` or `/wss`).
pub fn is_websocket(addr: &libp2p::Multiaddr) -> bool {
    use libp2p::multiaddr::Protocol;
    addr.iter()
        .any(|p| matches!(p, Protocol::Ws(_) | Protocol::Wss(_)))
}
