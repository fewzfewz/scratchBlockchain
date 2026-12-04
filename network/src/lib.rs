//! # Network Module
//!
//! This module implements the peer-to-peer networking layer for the blockchain node.
//! It uses libp2p for all networking functionality including:
//!
//! - **Gossipsub**: Floodsub-style pub/sub for transactions, blocks, and consensus messages
//! - **Kademlia DHT**: Peer discovery and provider records
//! - **Request-Response**: Direct block requests for synchronization
//! - **Peer Reputation**: Track peer behavior and ban malicious peers
//! - **Rate Limiting**: Prevent DoS attacks by limiting message frequency
//! - **Peer Persistence**: Save and restore known peers across restarts
//!
//! ## Architecture
//! ```text
//! ┌─────────────────────────────────────────────────────────────┐
//! │                      NetworkService                          │
//! ├─────────────┬─────────────┬─────────────┬───────────────────┤
//! │ Gossipsub   │  Kademlia   │ Req-Resp    │ Connection Limits │
//! │ (Broadcast) │ (Discovery) │ (Sync)      │ (Security)        │
//! └─────────────┴─────────────┴─────────────┴───────────────────┘
//!        │              │              │              │
//!        └──────────────┴──────────────┴──────────────┘
//!                           │
//!                    ┌──────▼──────┐
//!                    │   Swarm     │
//!                    │  (libp2p)   │
//!                    └─────────────┘
//! ```

mod behaviour;
pub mod compact;
pub mod ip_limits;
pub mod node_key;
pub mod peer_store;
pub mod pq_secure;
pub mod protocol;
pub mod rate_limiter;

/// Default cap on established connections in each direction.
pub const DEFAULT_MAX_PEERS: usize = 50;
pub mod reputation;
mod scoring;
pub mod sync;
mod transport;
pub mod validate;

use behaviour::NodeBehaviour;
use common::consensus_types::ConsensusMessage;
use common::types::{Block, Transaction};
use compact::{
    CompactBlock, CompactBlockMessage, CompactProposal, ConsensusGossip, Partial, TxCache,
    TxFetchProtocol, TxFetchRequest, TxFetchResponse, TxLookup,
};
use futures::StreamExt;
use libp2p::{
    connection_limits,
    gossipsub::{self, IdentTopic, MessageAuthenticity, ValidationMode},
    identity,
    kad::{store::MemoryStore, Behaviour as Kademlia, Config as KademliaConfig},
    request_response::{self, ProtocolSupport, ResponseChannel},
    swarm::{Config, ConnectionId, SwarmEvent},
    Multiaddr, PeerId, StreamProtocol, Swarm,
};
use protocol::{BlockExchangeProtocol, BlockRequest, BlockResponse};
use rate_limiter::{MessageType, RateLimitConfig, RateLimiter, SignerLimiter};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::iter;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::sync::Mutex as TokioMutex;
use tracing::{debug, info, warn};

// ============================================================================
// Gossipsub Topics - Each message type gets its own topic for isolation
// ============================================================================

/// Topic for broadcasting new transactions
/// Format: /blockchain/tx/{version}
/// Transactions are gossiped in batches (`TransactionBatch`).
const TRANSACTION_TOPIC: &str = "/blockchain/tx/2.0.0";

/// A transaction batch is published once it holds this many transactions…
const TX_BATCH_MAX: usize = 64;
/// …or this many bytes…
const TX_BATCH_MAX_BYTES: usize = 512 * 1024;
/// …or this long after its first transaction.
const TX_BATCH_DELAY: Duration = Duration::from_millis(20);
/// Most transactions a received batch may carry.
const TX_BATCH_LIMIT: usize = 256;

/// Topic for broadcasting new blocks
/// Format: /blockchain/blocks/{version}
const BLOCK_TOPIC: &str = "/blockchain/blocks/2.0.0";

/// Topic for broadcasting consensus messages (votes, proposals)
/// Format: /blockchain/consensus/{version}
const CONSENSUS_TOPIC: &str = "/blockchain/consensus/2.0.0";

// ============================================================================
// Message Types (Serializable for wire transmission)
// ============================================================================

/// Wrapper for transaction messages sent over gossip network
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionMessage {
    /// The actual transaction
    pub transaction: Transaction,
}

/// Transactions gossiped together: one gossip message (one message ID,
/// one round of IHAVE/IWANT, one validation pass with the signatures
/// checked in parallel) per batch instead of per transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionBatch {
    pub transactions: Vec<Transaction>,
}

/// Wrapper for block messages sent over gossip network
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockMessage {
    /// The actual block
    pub block: Block,
}

// ============================================================================
// Network Events (sent from network layer to node)
// ============================================================================

/// Events that the network layer sends to the main node event loop
#[derive(Debug)]
pub enum NetworkEvent {
    /// A new transaction was received from a peer
    TransactionReceived(Transaction),

    /// A new block was received from a peer
    BlockReceived { block: Block, source: PeerId },

    /// A consensus message (vote/proposal) was received
    ConsensusMessageReceived(ConsensusMessage),

    /// Network is now listening on this address
    ListeningOn(Multiaddr),

    /// A block request was received from a peer
    BlockRequestReceived {
        peer: PeerId,
        request_id: request_response::RequestId,
        start_height: u64,
        limit: u32,
        channel: ResponseChannel<BlockResponse>,
    },

    /// A block response was received from a peer
    BlockResponseReceived {
        peer: PeerId,
        request_id: request_response::RequestId,
        blocks: Vec<Block>,
    },

    /// An outbound block sync request failed (dial failure, timeout, or the
    /// connection closed before the peer responded). The node must clear its
    /// in-flight sync state so a retry can be triggered.
    BlockRequestFailed { peer: PeerId },
}

// ============================================================================
// Network Commands (sent from node to network layer)
// ============================================================================

/// Commands that the node can send to control the network layer
#[derive(Debug)]
pub enum NetworkCommand {
    /// Start listening on a specific multiaddress
    StartListening(Multiaddr),

    /// Close every connection to a peer (e.g. one whose requests hang); it
    /// is redialed by the reconnect loop with fresh connection state.
    DisconnectPeer(PeerId),

    /// Dial (connect to) a specific peer address
    Dial(Multiaddr),

    /// Broadcast a transaction to all peers
    BroadcastTransaction(Transaction),

    /// Broadcast a block to all peers
    BroadcastBlock(Block),

    /// Broadcast a consensus message to all peers
    BroadcastConsensusMessage(ConsensusMessage),

    /// Request blocks from a specific peer (for synchronization)
    RequestBlock {
        peer: PeerId,
        start_height: u64,
        limit: u32,
    },

    /// Send a block response back to a requesting peer
    SendBlockResponse {
        channel: ResponseChannel<BlockResponse>,
        /// Blocks in wire encoding, as stored (sent without re-encoding).
        encoded: Vec<Vec<u8>>,
    },

    /// Return the list of currently connected peers (used to pick a sync source)
    ListConnectedPeers(tokio::sync::oneshot::Sender<Vec<PeerId>>),

    /// Save current peer list to disk
    SavePeers,

    /// Query current network statistics (peers, connections, bytes)
    GetStats(tokio::sync::oneshot::Sender<NetworkStats>),

    /// Replace the set of validator public keys whose votes and proposals
    /// may be relayed. Consensus gossip signed by any other key is rejected
    /// before it is forwarded, so throwaway keys cannot flood the mesh with
    /// validly signed but meaningless votes. Stakes let gossip check that a
    /// proposal comes from the round's scheduled proposer.
    SetValidatorSet(Vec<(Vec<u8>, u128)>),

    /// The node's chain tip and its proposer-schedule seed
    /// (`Header::schedule_seed`), for checking the proposer of proposals
    /// built on that tip.
    SetChainTip { hash: [u8; 32], seed: [u8; 32] },

    /// Where compact blocks find transactions (the node's mempool).
    SetTxLookup(TxLookupHandle),

    /// Registered account public keys (committed state), for transactions
    /// that omit theirs.
    SetKeyLookup(KeyLookupHandle),
}

/// Registered public key of an account.
pub type KeyLookup = Arc<common::validation::KeyResolver>;

/// `KeyLookup` for `NetworkCommand` (which derives `Debug`).
#[derive(Clone)]
pub struct KeyLookupHandle(pub KeyLookup);

impl std::fmt::Debug for KeyLookupHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("KeyLookupHandle")
    }
}

/// `TxLookup` for `NetworkCommand` (which derives `Debug`).
#[derive(Clone)]
pub struct TxLookupHandle(pub TxLookup);

impl std::fmt::Debug for TxLookupHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TxLookupHandle")
    }
}

// ============================================================================
// Network Stats (queried by the node for metrics)
// ============================================================================

/// Snapshot of current network statistics
#[derive(Debug, Clone, Default)]
pub struct NetworkStats {
    /// Number of connected peers
    pub peer_count: usize,
    /// Total established connections (incoming + outgoing)
    pub connection_count: usize,
    /// Connections currently being established
    pub pending_connections: usize,
    /// Application-layer bytes received via gossip
    pub bytes_rx: u64,
    /// Application-layer bytes sent via gossip
    pub bytes_tx: u64,
}

// ============================================================================
// NetworkService - Main Network Component
// ============================================================================

/// Main network service that manages all P2P communication
pub struct NetworkService {
    /// libp2p swarm that manages all protocols
    swarm: Swarm<NodeBehaviour>,

    /// Local peer ID (stored separately because Swarm::local_peer_id is private)
    local_peer_id: PeerId,

    /// Channel for receiving commands from the node
    command_receiver: mpsc::Receiver<NetworkCommand>,

    /// Channel for sending events to the node
    event_sender: mpsc::Sender<NetworkEvent>,

    /// Track pending request IDs for timeout handling
    pending_requests: HashSet<request_response::RequestId>,

    /// Rate limiter to prevent DoS attacks
    rate_limiter: Arc<TokioMutex<RateLimiter>>,
    /// Consensus budget per validator key (see `SignerLimiter`).
    signer_limiter: SignerLimiter,

    /// Peer reputation system (track good/bad behavior)
    reputation: reputation::PeerReputation,

    /// Bootstrap nodes to connect to on startup
    bootstrap_addresses: Vec<Multiaddr>,

    /// Persistent peer store (saves known peers to disk)
    peer_store: peer_store::PeerStore,

    /// Path for reputation file (for persistence)
    reputation_file: String,

    /// Reconnection interval for maintaining peer connections
    reconnect_interval: tokio::time::Interval,
    /// Transactions waiting to be gossiped as one `TransactionBatch`.
    tx_batch: Vec<Transaction>,
    tx_batch_bytes: usize,
    tx_flush: tokio::time::Interval,
    /// Peer behind each address we dialed, so the reconnect loop does not
    /// open yet another connection to a peer that is already connected.
    dialed_peers: HashMap<String, PeerId>,

    /// Flag indicating if shutdown has been initiated
    shutting_down: bool,

    /// Cumulative gossip bytes received (application layer)
    bytes_rx: u64,

    /// Cumulative gossip bytes sent (application layer)
    bytes_tx: u64,

    /// Validator public keys allowed to sign relayed consensus messages.
    /// Empty until the node sends `SetValidatorSet` (then nothing is
    /// filtered, so a node still starting up does not drop consensus).
    /// Value: the validator's stake, for the proposer schedule.
    validator_keys: HashMap<Vec<u8>, u128>,
    /// `(tip hash, tip schedule seed)` from `SetChainTip`.
    chain_tip: Option<([u8; 32], [u8; 32])>,

    /// Inbound connection caps per IP / subnet, and the IP each counted
    /// inbound connection was charged to.
    ip_limits: ip_limits::IpLimits,
    inbound_ips: HashMap<ConnectionId, IpAddr>,

    /// Recently seen transactions, for rebuilding and serving compact blocks.
    tx_cache: TxCache,
    /// The node's mempool, from `SetTxLookup`.
    tx_lookup: Option<TxLookup>,
    /// Registered account keys, from `SetKeyLookup`.
    key_lookup: Option<KeyLookup>,
    /// Validator keys by address (certificates name validators by address).
    validator_by_address: HashMap<[u8; 20], Vec<u8>>,
    /// Compact blocks waiting for fetched transactions, by fetch request.
    /// Their gossip validation is reported when they complete.
    rebuilding: HashMap<request_response::RequestId, Rebuild>,
}

/// A compact block (or proposal) whose missing transactions are being
/// fetched.
struct Rebuild {
    message_id: gossipsub::MessageId,
    /// The peer that relayed it (its validation is reported against it).
    source: PeerId,
    kind: RebuildKind,
    partial: Partial,
    /// Peers asked so far.
    asked: Vec<PeerId>,
}

enum RebuildKind {
    Proposal(CompactProposal),
    Block(CompactBlock),
}

/// Compact blocks being rebuilt at once; past this, new ones are ignored.
const MAX_REBUILDS: usize = 16;
/// Peers asked for a compact block's missing transactions before giving up.
const MAX_FETCH_PEERS: usize = 3;
/// Recently seen transactions kept for compact blocks (encoded bytes).
const TX_CACHE_BYTES: usize = 48 * 1024 * 1024;

/// Kademlia protocol of this network (not the public IPFS DHT's).
const KAD_PROTOCOL: &str = "/nebula/kad/1.0.0";

/// Return type for network service initialization
pub type NetworkServiceInit = (
    NetworkService,
    mpsc::Sender<NetworkCommand>,
    mpsc::Receiver<NetworkEvent>,
);

/// Events buffered between the network task and the node.
const EVENT_CHANNEL_CAPACITY: usize = 4096;
/// Channel slots only consensus messages, blocks and sync traffic may use.
const EVENT_SLOTS_RESERVED: usize = 1024;

/// Gossip messages are identified by their content, so republishing one
/// that peers already have (a vote repeated after a timeout) reports
/// `Duplicate`; that is expected, not a failure.
fn log_publish_error(what: &str, e: gossipsub::PublishError) {
    if matches!(e, gossipsub::PublishError::Duplicate) {
        debug!("Not republishing {}: peers already have it", what);
    } else {
        warn!("Failed to broadcast {}: {}", what, e);
    }
}

impl NetworkService {
    /// Create a new network service
    ///
    /// # Arguments
    /// * `bootstrap_nodes` - List of bootstrap node addresses (multiaddr strings)
    /// * `peer_store_path` - Path to save/load peer list (JSON file)
    ///
    /// # Returns
    /// * `Ok((service, command_sender, event_receiver))` - Network service and channels
    /// * `Err` - If initialization fails
    ///
    /// Same as [`Self::with_max_peers`] with the default cap of 50
    /// established connections in each direction.
    pub fn new(
        bootstrap_nodes: Vec<String>,
        peer_store_path: &str,
    ) -> Result<NetworkServiceInit, Box<dyn Error>> {
        Self::with_max_peers(bootstrap_nodes, peer_store_path, DEFAULT_MAX_PEERS)
    }

    /// Like `new`, capping established connections at `max_peers` incoming
    /// and `max_peers` outgoing (`network.max_peers` in the node config).
    pub fn with_max_peers(
        bootstrap_nodes: Vec<String>,
        peer_store_path: &str,
        max_peers: usize,
    ) -> Result<NetworkServiceInit, Box<dyn Error>> {
        // Load (or create once) the node's identity, next to the peer store,
        // so the peer id survives restarts.
        let data_dir = std::path::Path::new(peer_store_path)
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        let local_key: identity::Keypair = node_key::load_or_create(&data_dir.join("node_key"))?;
        let local_peer_id = PeerId::from(local_key.public());
        info!("🆔 Local peer id: {}", local_peer_id);

        // Transport: TCP and WebSocket, Noise encryption, Yamux multiplexing
        let transport = transport::build_transport(&local_key)?;

        // ====================================================================
        // Gossipsub Configuration - For broadcasting messages
        // ====================================================================
        let gossipsub_config = gossipsub::ConfigBuilder::default()
            .heartbeat_interval(Duration::from_secs(1)) // Check peers every second
            // Hold every message until the application has checked it: only
            // accepted messages are forwarded, so a forged vote or tx is not
            // relayed across the network before anyone looks at it.
            .validate_messages()
            // A proposal carries a whole block (up to MAX_BLOCK_BYTES) plus
            // its signature; leave room for the envelope.
            .max_transmit_size(2 * common::types::MAX_BLOCK_BYTES)
            // Messages are not signed by the libp2p (Ed25519) identity:
            // everything gossiped carries its own ML-DSA signature (votes,
            // proposals, blocks, transactions), checked by the validator
            // above. Messages are identified by their content, so the same
            // vote or block republished is recognised as a duplicate.
            .validation_mode(ValidationMode::Anonymous)
            .message_id_fn(|m: &gossipsub::Message| {
                use sha2::Digest;
                let mut h = sha2::Sha256::new();
                h.update(m.topic.as_str().as_bytes());
                h.update(&m.data);
                gossipsub::MessageId::from(h.finalize().to_vec())
            })
            .build()
            .map_err(|e| format!("Failed to build gossipsub config: {}", e))?;

        let mut gossipsub =
            gossipsub::Behaviour::new(MessageAuthenticity::Anonymous, gossipsub_config)?;

        // Subscribe to all required topics
        let tx_topic = IdentTopic::new(TRANSACTION_TOPIC);
        let block_topic = IdentTopic::new(BLOCK_TOPIC);
        let consensus_topic = IdentTopic::new(CONSENSUS_TOPIC);

        gossipsub.subscribe(&tx_topic)?;
        gossipsub.subscribe(&block_topic)?;
        gossipsub.subscribe(&consensus_topic)?;

        // Peers that send invalid messages lose score and are pushed out of
        // the mesh (see `scoring`).
        let (score_params, score_thresholds) =
            scoring::params(&[TRANSACTION_TOPIC, BLOCK_TOPIC, CONSENSUS_TOPIC]);
        gossipsub
            .with_peer_score(score_params, score_thresholds)
            .map_err(|e| format!("Invalid peer score parameters: {}", e))?;

        info!("📡 Subscribed to topics: tx, block, consensus");

        // ====================================================================
        // Kademlia Configuration - For peer discovery
        // ====================================================================
        let mut kademlia_config = KademliaConfig::default();
        kademlia_config.set_protocol_names(vec![StreamProtocol::new(KAD_PROTOCOL)]);
        let kademlia_store = MemoryStore::new(local_peer_id);
        let kademlia = Kademlia::with_config(local_peer_id, kademlia_store, kademlia_config);

        // ====================================================================
        // Request-Response Configuration - For block synchronization
        // ====================================================================
        let mut request_response_config = request_response::Config::default();
        request_response_config.set_request_timeout(Duration::from_secs(30)); // 30 second timeout for block requests

        let request_response = request_response::Behaviour::new(
            iter::once((BlockExchangeProtocol(), ProtocolSupport::Full)),
            request_response_config,
        );

        let mut tx_fetch_config = request_response::Config::default();
        tx_fetch_config.set_request_timeout(Duration::from_secs(5));
        let tx_fetch = request_response::Behaviour::new(
            iter::once((TxFetchProtocol(), ProtocolSupport::Full)),
            tx_fetch_config,
        );

        // ====================================================================
        // Connection Limits - For DoS protection
        // ====================================================================
        let connection_limits_config = connection_limits::ConnectionLimits::default()
            .with_max_pending_incoming(Some(10)) // Max 10 pending incoming connections
            .with_max_pending_outgoing(Some(10)) // Max 10 pending outgoing connections
            .with_max_established_incoming(Some(max_peers as u32))
            .with_max_established_outgoing(Some(max_peers as u32))
            .with_max_established_per_peer(Some(5)); // Max 5 connections per peer

        // ====================================================================
        // Build the complete behaviour
        // ====================================================================
        let behaviour = NodeBehaviour {
            gossipsub,
            kademlia,
            request_response,
            tx_fetch,
            connection_limits: connection_limits::Behaviour::new(connection_limits_config),
            ping: libp2p::ping::Behaviour::default(),
        };

        // Create the swarm. The default idle-connection timeout (10s) closes
        // connections whose behaviours all return `KeepAlive::No`; on this
        // network that closed live validator links every few seconds, which
        // made request-response sync calls fail. Keep connections alive.
        let swarm = Swarm::new(
            transport,
            behaviour,
            local_peer_id,
            Config::with_tokio_executor()
                .with_idle_connection_timeout(Duration::from_secs(u64::MAX)),
        );

        // Create communication channels
        let (command_sender, command_receiver) = mpsc::channel(64);
        let (event_sender, event_receiver) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

        // Initialize rate limiter
        let rate_limiter = Arc::new(TokioMutex::new(
            RateLimiter::new(RateLimitConfig::default()),
        ));

        // Load peer store
        let peer_store = peer_store::PeerStore::new(peer_store_path)?;

        // Setup reputation persistence path
        let reputation_file = format!(
            "{}/reputation.json",
            peer_store_path.trim_end_matches("/peers.json")
        );

        // Parse bootstrap addresses
        let bootstrap_addresses: Vec<Multiaddr> = bootstrap_nodes
            .into_iter()
            .filter_map(|addr| Self::parse_bootstrap_addr(&addr))
            .collect();

        // Create the service
        let mut service = Self {
            swarm,
            local_peer_id,
            command_receiver,
            event_sender,
            pending_requests: HashSet::new(),
            rate_limiter,
            signer_limiter: SignerLimiter::new(rate_limiter::CONSENSUS_MSGS_PER_VALIDATOR),
            reputation: reputation::PeerReputation::new(),
            bootstrap_addresses,
            peer_store,
            reputation_file,
            reconnect_interval: tokio::time::interval(Duration::from_secs(15)),
            tx_batch: Vec::new(),
            tx_batch_bytes: 0,
            tx_flush: {
                let mut i = tokio::time::interval(TX_BATCH_DELAY);
                i.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                i
            },
            dialed_peers: HashMap::new(),
            shutting_down: false,
            bytes_rx: 0,
            bytes_tx: 0,
            validator_keys: HashMap::new(),
            chain_tip: None,
            ip_limits: ip_limits::IpLimits::default(),
            inbound_ips: HashMap::new(),
            tx_cache: TxCache::new(TX_CACHE_BYTES),
            tx_lookup: None,
            key_lookup: None,
            validator_by_address: HashMap::new(),
            rebuilding: HashMap::new(),
        };

        // Attempt to connect to known peers immediately
        service.reconnect_known_peers();

        Ok((service, command_sender, event_receiver))
    }

    /// Forward an event to the node without blocking the network loop.
    ///
    /// Awaiting a full channel would stall the whole network task (commands
    /// included) while the node waits on a command reply — a deadlock. Events
    /// are therefore dropped (with a warning) when the node cannot keep up.
    /// Consensus messages are retried each round and blocks are re-gossiped,
    /// so losing a burst is preferable to wedging the node forever.
    ///
    /// Transactions are only forwarded while more than
    /// `EVENT_SLOTS_RESERVED` slots are free. A flood of transactions then
    /// cannot crowd out votes, proposals and blocks; the transactions
    /// dropped here are still in peers' mempools and are gossiped again or
    /// resubmitted.
    fn emit(&self, event: NetworkEvent) {
        if matches!(event, NetworkEvent::TransactionReceived(_))
            && self.event_sender.capacity() <= EVENT_SLOTS_RESERVED
        {
            debug!("Dropping a gossiped transaction: node is busy");
            return;
        }
        if let Err(e) = self.event_sender.try_send(event) {
            warn!(
                "Dropping network event ({}): node is not draining fast enough",
                e
            );
        }
    }

    /// Lower a peer's reputation, mirror it into its gossipsub score, and
    /// disconnect it once it is banned.
    fn penalize(&mut self, peer: PeerId, severity: i32) {
        self.reputation.report_bad_behavior(peer, severity);
        self.sync_app_score(peer);
        if self.reputation.is_banned(&peer) {
            info!("🚫 Disconnecting banned peer {}", peer);
            let _ = self.swarm.disconnect_peer_id(peer);
        }
    }

    fn reward(&mut self, peer: PeerId) {
        self.reputation.report_good_behavior(peer);
        self.sync_app_score(peer);
    }

    fn sync_app_score(&mut self, peer: PeerId) {
        let score = f64::from(self.reputation.get_score(&peer));
        self.swarm
            .behaviour_mut()
            .gossipsub
            .set_application_score(&peer, score);
    }

    /// Run the network service main loop
    ///
    /// This method runs indefinitely, processing swarm events and commands.
    /// It should be spawned in a separate tokio task.
    pub async fn run(mut self) {
        info!("🌐 Network service started");

        loop {
            // Check if we should shut down
            if self.shutting_down {
                info!("Network service shutting down");
                break;
            }

            tokio::select! {
                // Process swarm events (incoming messages, connections, etc.)
                event = self.swarm.select_next_some() => {
                    self.handle_swarm_event(event).await;
                },

                // Process commands from the node
                command = self.command_receiver.recv() => {
                    match command {
                        Some(cmd) => self.handle_network_command(cmd).await,
                        None => {
                            info!("Command channel closed, shutting down");
                            break;
                        }
                    }
                },

                // Publish a partial transaction batch.
                _ = self.tx_flush.tick(), if !self.tx_batch.is_empty() => {
                    self.flush_tx_batch();
                },

                // Periodic reconnection to known peers
                _ = self.reconnect_interval.tick() => {
                    if !self.shutting_down {
                        self.reconnect_known_peers();
                        // Idle buckets used to accumulate forever.
                        self.rate_limiter.lock().await.cleanup();
                        self.signer_limiter.cleanup();
                    }
                },
            }
        }

        // Save peers and reputation on shutdown
        self.save_peers();
        let _ = self.save_reputation();
        info!("👋 Network service stopped");
    }

    /// Gracefully shut down the network service
    pub async fn shutdown(&mut self) -> Result<(), Box<dyn Error>> {
        info!("Shutting down network service...");
        self.shutting_down = true;
        self.save_peers();
        self.save_reputation()?;
        Ok(())
    }

    // ========================================================================
    // Event Handlers
    // ========================================================================

    /// Handle incoming swarm events from libp2p
    async fn handle_swarm_event<E: std::fmt::Debug>(
        &mut self,
        event: SwarmEvent<behaviour::NodeBehaviourEvent, E>,
    ) {
        match event {
            // New listening address - we can now accept connections
            SwarmEvent::NewListenAddr { address, .. } => {
                info!("🔊 Listening on {}", address);
                self.emit(NetworkEvent::ListeningOn(address));
            }

            // ================================================================
            // Gossipsub Messages (broadcast messages)
            // ================================================================
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::Gossipsub(
                gossipsub::Event::Message {
                    propagation_source: source,
                    message_id,
                    message,
                },
            )) => {
                debug!("📨 Received message from {}: {}", source, message_id);
                if let Some(acceptance) = self
                    .handle_gossipsub_message(message, source, message_id.clone())
                    .await
                {
                    self.report(&message_id, &source, acceptance);
                }
            }

            // ================================================================
            // Transaction fetches for compact blocks
            // ================================================================
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::TxFetch(
                request_response::Event::Message { peer, message },
            )) => match message {
                request_response::Message::Request {
                    request, channel, ..
                } => {
                    if self.reputation.is_banned(&peer) {
                        drop(channel);
                        return;
                    }
                    let txs: Vec<Transaction> = request
                        .hashes
                        .iter()
                        .filter_map(|h| self.find_tx(h))
                        .collect();
                    debug!(
                        "📤 Serving {} of {} transactions to {}",
                        txs.len(),
                        request.hashes.len(),
                        peer
                    );
                    let _ = self
                        .swarm
                        .behaviour_mut()
                        .tx_fetch
                        .send_response(channel, TxFetchResponse { txs });
                }
                request_response::Message::Response {
                    request_id,
                    response,
                } => self.on_fetched(request_id, response.txs),
            },
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::TxFetch(
                request_response::Event::OutboundFailure {
                    request_id,
                    peer,
                    error,
                    ..
                },
            )) => {
                debug!("Transaction fetch from {} failed: {:?}", peer, error);
                self.on_fetched(request_id, Vec::new());
            }

            // ================================================================
            // Kademlia Events (peer discovery)
            // ================================================================
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::Kademlia(event)) => {
                debug!("🔍 Kademlia event: {:?}", event);
            }

            // ================================================================
            // Ping Events (connection keep-alive)
            // ================================================================
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::Ping(_)) => {}

            // ================================================================
            // Request-Response Events (block synchronization)
            // ================================================================
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::RequestResponse(
                request_response::Event::Message { peer, message },
            )) => match message {
                // Received a block request from a peer
                request_response::Message::Request {
                    request_id,
                    request,
                    channel,
                    ..
                } => {
                    debug!(
                        "📥 Block request from {}: height {} limit {}",
                        peer, request.start_height, request.limit
                    );
                    // Serving a request reads and encodes up to a batch of
                    // blocks: cap the rate per peer. Dropping the channel
                    // fails the request on the peer's side.
                    let limited = {
                        let mut limiter = self.rate_limiter.lock().await;
                        limiter
                            .check_and_consume(&peer, MessageType::BlockRequest)
                            .is_err()
                    };
                    if limited || self.reputation.is_banned(&peer) {
                        debug!("⏱️ Dropping block request from {}", peer);
                        drop(channel);
                        self.penalize(peer, 2);
                        return;
                    }

                    self.emit(NetworkEvent::BlockRequestReceived {
                        peer,
                        request_id,
                        start_height: request.start_height,
                        limit: request.limit,
                        channel,
                    });
                }
                // Received a block response from a peer
                request_response::Message::Response {
                    request_id,
                    response,
                } => {
                    debug!(
                        "📦 Block response from {}: {} blocks",
                        peer,
                        response.blocks.len()
                    );
                    self.pending_requests.remove(&request_id);

                    self.emit(NetworkEvent::BlockResponseReceived {
                        peer,
                        request_id,
                        blocks: response.blocks,
                    });
                }
            },

            // Request-response failures
            SwarmEvent::Behaviour(behaviour::NodeBehaviourEvent::RequestResponse(
                request_response::Event::OutboundFailure {
                    request_id,
                    peer,
                    error,
                    ..
                },
            )) => {
                warn!("❌ Request {} to {} failed: {:?}", request_id, peer, error);
                self.pending_requests.remove(&request_id);
                self.emit(NetworkEvent::BlockRequestFailed { peer });
            }

            // ================================================================
            // Connection Events (tracking peer connections)
            // ================================================================
            SwarmEvent::ConnectionEstablished {
                peer_id,
                connection_id,
                endpoint,
                ..
            } => {
                if self.reputation.is_banned(&peer_id) {
                    debug!("🚫 Closing connection from banned peer {}", peer_id);
                    self.swarm.close_connection(connection_id);
                    return;
                }
                // Inbound WebSocket peers arrive through the hosting platform's
                // proxy, so their remote IP is the proxy's: per-IP limits would
                // cap the whole public entry point at a handful of peers. They
                // still count toward the established-connection cap
                // (`max_peers`).
                let via_proxy = matches!(
                    &endpoint,
                    libp2p::core::ConnectedPoint::Listener { local_addr, .. }
                        if transport::is_websocket(local_addr)
                );
                if !endpoint.is_dialer() && !via_proxy {
                    if let Some(ip) = ip_limits::ip_of(endpoint.get_remote_address()) {
                        if !self.ip_limits.try_add(ip) {
                            debug!("Too many inbound connections from {}; closing", ip);
                            self.swarm.close_connection(connection_id);
                            return;
                        }
                        self.inbound_ips.insert(connection_id, ip);
                    }
                }
                info!("🔗 Connection established with peer: {}", peer_id);

                // Only an address we dialed is the peer's listen address. On
                // an inbound connection the remote address is an ephemeral
                // port: storing it filled the peer store with addresses that
                // were redialed (and refused) forever.
                if endpoint.is_dialer() {
                    let remote_addr = endpoint.get_remote_address();
                    self.dialed_peers.insert(remote_addr.to_string(), peer_id);
                    self.peer_store.add_peer(remote_addr);
                    if let Err(e) = self.peer_store.save() {
                        warn!("Failed to save peer store: {}", e);
                    }
                    self.swarm
                        .behaviour_mut()
                        .kademlia
                        .add_address(&peer_id, remote_addr.clone());
                }
            }

            SwarmEvent::ConnectionClosed {
                peer_id,
                connection_id,
                cause,
                ..
            } => {
                if let Some(ip) = self.inbound_ips.remove(&connection_id) {
                    self.ip_limits.remove(ip);
                }
                info!("🔌 Connection closed with peer {}: {:?}", peer_id, cause);
            }

            // Connection errors
            SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                warn!("❌ Outgoing connection error to {:?}: {}", peer_id, error);
            }

            SwarmEvent::IncomingConnectionError {
                local_addr,
                send_back_addr,
                error,
                ..
            } => {
                debug!(
                    "⚠️ Incoming connection error from {} to {}: {}",
                    send_back_addr, local_addr, error
                );
            }

            _ => {}
        }
    }

    /// Validate and dispatch an incoming gossip message.
    ///
    /// Returns whether gossipsub should forward it: `Reject` for messages that
    /// are malformed or carry an invalid signature (the sender is penalized),
    /// `Ignore` for messages we drop without blaming the sender (rate limits),
    /// `Accept` otherwise. Checks here are stateless; the node applies the
    /// stateful ones (nonces, validator set, rounds) itself.
    ///
    /// `None`: the message is a compact block whose transactions are being
    /// fetched; its result is reported when the fetch completes.
    async fn handle_gossipsub_message(
        &mut self,
        message: gossipsub::Message,
        source: PeerId,
        message_id: gossipsub::MessageId,
    ) -> Option<gossipsub::MessageAcceptance> {
        use gossipsub::MessageAcceptance::{Ignore, Reject};
        let topic = message.topic.as_str();

        // Consensus messages are signed by validators and verified on their
        // own merits, and `source` is often only relaying someone else's vote:
        // a ban on the relay must not cut a validator off from consensus.
        if topic != CONSENSUS_TOPIC && self.reputation.is_banned(&source) {
            debug!("🚫 Ignoring message from banned peer: {}", source);
            return Some(Ignore);
        }

        self.bytes_rx += message.data.len() as u64;

        match topic {
            TRANSACTION_TOPIC => {
                let batch = match common::wire::decode::<TransactionBatch>(&message.data) {
                    Ok(b)
                        if !b.transactions.is_empty() && b.transactions.len() <= TX_BATCH_LIMIT =>
                    {
                        b.transactions
                    }
                    Ok(_) => {
                        warn!(
                            "Rejecting an empty or oversized transaction batch from {}",
                            source
                        );
                        self.penalize(source, 10);
                        return Some(Reject);
                    }
                    Err(e) => {
                        warn!("Failed to deserialize transaction batch: {}", e);
                        self.penalize(source, 10);
                        return Some(Reject);
                    }
                };
                {
                    let mut limiter = self.rate_limiter.lock().await;
                    if let Err(e) = limiter.check_and_consume_n(
                        &source,
                        MessageType::Transaction,
                        batch.len() as u32,
                    ) {
                        // Shed load, but don't blame the peer: an honest node
                        // relays every burst its users submit.
                        debug!(
                            "⏱️ Rate limit exceeded for transaction from {}: {}",
                            source, e
                        );
                        return Some(Ignore);
                    }
                }

                // Check every signature, in parallel. A transaction without
                // its key, from an account whose key we do not have yet (we
                // may be behind), is not ours to judge: we keep the rest but
                // do not forward the batch.
                use rayon::prelude::*;
                let lookup = self.key_lookup.clone();
                let resolve = move |a: &[u8; 20]| lookup.as_ref().and_then(|k| k(a));
                let verdicts: Vec<Option<Result<(), String>>> = batch
                    .par_iter()
                    .map(|tx| {
                        if tx.public_key.is_empty() && resolve(&tx.sender).is_none() {
                            None
                        } else {
                            Some(validate::transaction_with(tx, &resolve))
                        }
                    })
                    .collect();
                if let Some(Some(Err(e))) = verdicts.iter().find(|v| matches!(v, Some(Err(_)))) {
                    warn!(
                        "Rejecting gossiped transaction batch from {}: {}",
                        source, e
                    );
                    self.penalize(source, 20);
                    return Some(Reject);
                }
                let unknown = verdicts.iter().any(Option::is_none);
                debug!("💰 Received {} transactions from {}", batch.len(), source);
                self.reward(source);
                for (tx, verdict) in batch.into_iter().zip(verdicts) {
                    if verdict.is_some() {
                        self.tx_cache.insert(tx.clone());
                        self.emit(NetworkEvent::TransactionReceived(tx));
                    }
                }
                if unknown {
                    return Some(Ignore);
                }
                Some(gossipsub::MessageAcceptance::Accept)
            }

            BLOCK_TOPIC => match common::wire::decode::<CompactBlockMessage>(&message.data) {
                Ok(msg) => {
                    if !msg.block.hashes_match_header() {
                        warn!(
                            "Rejecting compact block from {}: hashes do not match its header",
                            source
                        );
                        self.penalize(source, 20);
                        return Some(Reject);
                    }
                    // The commit certificate needs no transactions.
                    let shell = msg.block.shell();
                    if let Err(e) =
                        validate::block(&shell, &|a| self.validator_by_address.get(a).cloned())
                    {
                        warn!("Rejecting gossiped block from {}: {}", source, e);
                        self.penalize(source, 20);
                        return Some(Reject);
                    }
                    self.start_rebuild(message_id, source, RebuildKind::Block(msg.block))
                }
                Err(e) => {
                    warn!("Failed to deserialize block: {}", e);
                    self.penalize(source, 10);
                    Some(Reject)
                }
            },

            CONSENSUS_TOPIC => {
                {
                    let mut limiter = self.rate_limiter.lock().await;
                    if let Err(e) =
                        limiter.check_and_consume(&source, MessageType::ConsensusMessage)
                    {
                        warn!(
                            "⏱️ Rate limit exceeded for consensus message from {}: {}",
                            source, e
                        );
                        return Some(Ignore);
                    }
                }

                match common::wire::decode::<ConsensusGossip>(&message.data) {
                    Ok(ConsensusGossip::Vote(vote)) => {
                        let msg = ConsensusMessage::Vote(vote);
                        if let Err(verdict) = self.check_consensus(&msg, source) {
                            return Some(verdict);
                        }
                        debug!("🗳️ Received vote from {}", source);
                        self.emit(NetworkEvent::ConsensusMessageReceived(msg));
                        Some(gossipsub::MessageAcceptance::Accept)
                    }
                    Ok(ConsensusGossip::Proposal(compact)) => {
                        if !compact.block.hashes_match_header() {
                            warn!("Rejecting compact proposal from {}: hashes do not match its header", source);
                            self.penalize(source, 20);
                            return Some(Reject);
                        }
                        // Signature, proposer and schedule checks need only
                        // the header (the signature covers its hash).
                        let shell =
                            ConsensusMessage::Proposal(compact.with_block(compact.block.shell()));
                        if let Err(verdict) = self.check_consensus(&shell, source) {
                            return Some(verdict);
                        }
                        self.start_rebuild(message_id, source, RebuildKind::Proposal(*compact))
                    }
                    Err(e) => {
                        warn!("Failed to deserialize consensus message: {}", e);
                        self.penalize(source, 10);
                        Some(Reject)
                    }
                }
            }

            _ => {
                debug!("Unknown topic: {}", topic);
                Some(Reject)
            }
        }
    }

    fn report(
        &mut self,
        message_id: &gossipsub::MessageId,
        source: &PeerId,
        acceptance: gossipsub::MessageAcceptance,
    ) {
        if let Err(e) = self
            .swarm
            .behaviour_mut()
            .gossipsub
            .report_message_validation_result(message_id, source, acceptance)
        {
            debug!("Could not report validation result: {:?}", e);
        }
    }

    /// Stateless checks of a consensus message (for a proposal, its header
    /// is enough). `Err` holds the verdict for gossipsub.
    fn check_consensus(
        &mut self,
        msg: &ConsensusMessage,
        source: PeerId,
    ) -> Result<(), gossipsub::MessageAcceptance> {
        use gossipsub::MessageAcceptance::{Ignore, Reject};
        // Cheap check first: a key outside the validator set is worthless
        // to consensus and must not be amplified, and dropping it here
        // spares the signature check. The relay may be honest (set changes
        // race), so it is not penalized.
        if !self.signed_by_validator(msg) {
            debug!("Dropping consensus message from a non-validator key");
            return Err(Reject);
        }
        if let ConsensusMessage::Proposal(proposal) = msg {
            if !self.is_scheduled_proposer(proposal) {
                // Could be an honest race with a validator-set change: not
                // forwarded, but the relay is not blamed.
                debug!(
                    "Dropping proposal for {}/{} from a validator that is not its proposer",
                    proposal.height, proposal.round
                );
                return Err(Ignore);
            }
        }
        if let Err(e) = validate::consensus_message(msg) {
            warn!("Rejecting consensus message from {}: {}", source, e);
            self.penalize(source, 20);
            return Err(Reject);
        }
        // Budget per signing validator, charged only now that the signature
        // is verified (a forged message cannot spend a real validator's
        // budget). Over budget: the validator is spamming; ignore without
        // blaming the relay.
        let signer = match msg {
            ConsensusMessage::Vote(vote) => &vote.voter,
            ConsensusMessage::Proposal(proposal) => &proposal.proposer,
        };
        if !self.signer_limiter.check(signer) {
            debug!(
                "⏱️ Validator {} over its consensus message budget",
                signer
                    .iter()
                    .take(8)
                    .map(|b| format!("{:02x}", b))
                    .collect::<String>()
            );
            return Err(Ignore);
        }
        Ok(())
    }

    /// A transaction we can give out: recently seen, or in the mempool.
    fn find_tx(&self, hash: &[u8; 32]) -> Option<Transaction> {
        self.tx_cache
            .get(hash)
            .or_else(|| self.tx_lookup.as_ref().and_then(|lookup| lookup(hash)))
    }

    /// Fill in a compact block's transactions; fetch what is missing from
    /// `source`. `None` while the fetch is in flight.
    fn start_rebuild(
        &mut self,
        message_id: gossipsub::MessageId,
        source: PeerId,
        kind: RebuildKind,
    ) -> Option<gossipsub::MessageAcceptance> {
        let hashes = match &kind {
            RebuildKind::Proposal(p) => &p.block.tx_hashes,
            RebuildKind::Block(b) => &b.tx_hashes,
        };
        let partial = Partial::new(hashes, |h| self.find_tx(h));
        let missing = partial.missing();
        if missing.is_empty() {
            return Some(self.finish_rebuild(kind, partial, source));
        }
        if self.rebuilding.len() >= MAX_REBUILDS {
            debug!("Too many compact blocks being rebuilt; ignoring one");
            return Some(gossipsub::MessageAcceptance::Ignore);
        }
        debug!(
            "🧩 Compact block: fetching {} of {} transactions from {}",
            missing.len(),
            partial.hashes.len(),
            source
        );
        let request_id = self
            .swarm
            .behaviour_mut()
            .tx_fetch
            .send_request(&source, TxFetchRequest { hashes: missing });
        self.rebuilding.insert(
            request_id,
            Rebuild {
                message_id,
                source,
                kind,
                partial,
                asked: vec![source],
            },
        );
        None
    }

    /// Transactions fetched for a compact block (empty on failure). Finish
    /// it, ask another peer, or give up.
    fn on_fetched(&mut self, request_id: request_response::RequestId, txs: Vec<Transaction>) {
        let Some(mut rebuild) = self.rebuilding.remove(&request_id) else {
            return;
        };
        rebuild.partial.fill(txs);
        let missing = rebuild.partial.missing();
        if missing.is_empty() {
            let acceptance = self.finish_rebuild(rebuild.kind, rebuild.partial, rebuild.source);
            self.report(&rebuild.message_id, &rebuild.source, acceptance);
            return;
        }
        // Any peer that forwarded the block has its transactions; try
        // another connected one.
        let next = self
            .swarm
            .connected_peers()
            .find(|p| !rebuild.asked.contains(p))
            .copied();
        match next {
            Some(peer) if rebuild.asked.len() < MAX_FETCH_PEERS => {
                let request_id = self
                    .swarm
                    .behaviour_mut()
                    .tx_fetch
                    .send_request(&peer, TxFetchRequest { hashes: missing });
                rebuild.asked.push(peer);
                self.rebuilding.insert(request_id, rebuild);
            }
            _ => {
                warn!(
                    "Could not rebuild a compact block: {} transactions missing",
                    missing.len()
                );
                self.report(
                    &rebuild.message_id,
                    &rebuild.source,
                    gossipsub::MessageAcceptance::Ignore,
                );
            }
        }
    }

    /// A compact block with every transaction: check them and hand the full
    /// block (or proposal) to the node.
    fn finish_rebuild(
        &mut self,
        kind: RebuildKind,
        partial: Partial,
        source: PeerId,
    ) -> gossipsub::MessageAcceptance {
        use gossipsub::MessageAcceptance::{Accept, Ignore, Reject};
        let Some(txs) = partial.complete() else {
            return Ignore;
        };
        let resolve = self.key_lookup.clone();
        let resolve = move |a: &[u8; 20]| resolve.as_ref().and_then(|k| k(a));
        if let Err(e) = txs
            .iter()
            .try_for_each(|tx| validate::transaction_with(tx, &resolve))
        {
            warn!("Rejecting compact block from {}: {}", source, e);
            self.penalize(source, 20);
            return Reject;
        }
        for tx in &txs {
            self.tx_cache.insert(tx.clone());
        }
        match kind {
            RebuildKind::Proposal(compact) => {
                let block = compact.block.clone().into_block(txs);
                debug!("🗳️ Received proposal from {}", source);
                self.emit(NetworkEvent::ConsensusMessageReceived(
                    ConsensusMessage::Proposal(compact.with_block(block)),
                ));
            }
            RebuildKind::Block(compact) => {
                let block = compact.into_block(txs);
                info!(
                    "📦 Received block from {} at height {}",
                    source, block.header.slot
                );
                self.emit(NetworkEvent::BlockReceived { block, source });
            }
        }
        Accept
    }

    /// Whether a consensus message is signed by a known validator. Before the
    /// node has provided a set, everything passes.
    fn signed_by_validator(&self, msg: &ConsensusMessage) -> bool {
        if self.validator_keys.is_empty() {
            return true;
        }
        let signer = match msg {
            ConsensusMessage::Vote(vote) => &vote.voter,
            ConsensusMessage::Proposal(proposal) => &proposal.proposer,
        };
        self.validator_keys.contains_key(signer)
    }

    /// Whether a proposal built on our tip is signed by the scheduled
    /// proposer of its (height, round). Everything else is useless to
    /// consensus (the engine ignores it), so it is not relayed. The schedule
    /// is seeded by the tip's VRF output, which only the node knows; a
    /// proposal on another parent (a node behind or ahead of us) cannot be
    /// checked here and is passed on to the engine's own checks.
    fn is_scheduled_proposer(&self, proposal: &common::consensus_types::Proposal) -> bool {
        let Some((tip_hash, seed)) = self.chain_tip else {
            return true;
        };
        if self.validator_keys.is_empty() || proposal.block.header.parent_hash != tip_hash {
            return true;
        }
        let set = self
            .validator_keys
            .iter()
            .map(|(key, stake)| (key.as_slice(), *stake));
        common::consensus_types::select_proposer(set, &seed, proposal.height, proposal.round)
            .is_some_and(|expected| expected == proposal.proposer)
    }

    /// Handle network commands from the node
    async fn handle_network_command(&mut self, command: NetworkCommand) {
        match command {
            NetworkCommand::StartListening(addr) => {
                if let Err(e) = self.swarm.listen_on(addr) {
                    warn!("Failed to listen on address: {}", e);
                }
            }

            NetworkCommand::Dial(addr) => {
                if let Err(e) = self.swarm.dial(addr) {
                    warn!("Failed to dial address: {}", e);
                }
            }

            NetworkCommand::BroadcastTransaction(tx) => {
                self.broadcast_transaction(tx);
            }

            NetworkCommand::BroadcastBlock(block) => {
                self.broadcast_block(block);
            }

            NetworkCommand::BroadcastConsensusMessage(msg) => {
                self.broadcast_consensus_message(msg);
            }

            NetworkCommand::DisconnectPeer(peer) => {
                info!("Disconnecting {} to reset its connections", peer);
                let _ = self.swarm.disconnect_peer_id(peer);
            }

            NetworkCommand::RequestBlock {
                peer,
                start_height,
                limit,
            } => {
                let request_id = self.swarm.behaviour_mut().request_response.send_request(
                    &peer,
                    BlockRequest {
                        start_height,
                        limit,
                    },
                );
                self.pending_requests.insert(request_id);
                debug!(
                    "📤 Sent block request to {} (height {}+{})",
                    peer, start_height, limit
                );
            }

            NetworkCommand::SendBlockResponse { channel, encoded } => {
                if let Err(e) = self
                    .swarm
                    .behaviour_mut()
                    .request_response
                    .send_response(channel, BlockResponse::from_encoded(encoded))
                {
                    warn!("Failed to send block response: {:?}", e);
                }
            }

            NetworkCommand::ListConnectedPeers(reply) => {
                let peers: Vec<PeerId> = self.swarm.connected_peers().cloned().collect();
                let _ = reply.send(peers);
            }

            NetworkCommand::SetChainTip { hash, seed } => {
                self.chain_tip = Some((hash, seed));
            }

            NetworkCommand::SetTxLookup(TxLookupHandle(lookup)) => {
                self.tx_lookup = Some(lookup);
            }

            NetworkCommand::SetKeyLookup(KeyLookupHandle(lookup)) => {
                self.key_lookup = Some(lookup);
            }

            NetworkCommand::SetValidatorSet(validators) => {
                self.validator_by_address = validators
                    .iter()
                    .map(|(key, _)| {
                        (
                            common::crypto::derive_address_from_public_key(key),
                            key.clone(),
                        )
                    })
                    .collect();
                self.validator_keys = validators.into_iter().collect();
            }

            NetworkCommand::SavePeers => {
                self.save_peers();
                let _ = self.save_reputation();
            }

            NetworkCommand::GetStats(reply) => {
                let stats = self.stats();
                let _ = reply.send(stats);
            }
        }
    }

    // ========================================================================
    // Broadcasting Methods
    // ========================================================================

    /// Queue a transaction for gossip; it is published in the next
    /// `TransactionBatch` (`TX_BATCH_*`).
    fn broadcast_transaction(&mut self, tx: Transaction) {
        self.tx_cache.insert(tx.clone());
        if self.tx_batch.is_empty() {
            // The flush timer counts from the first transaction.
            self.tx_flush.reset();
        }
        self.tx_batch_bytes += common::wire::encoded_len(&tx);
        self.tx_batch.push(tx);
        if self.tx_batch.len() >= TX_BATCH_MAX || self.tx_batch_bytes >= TX_BATCH_MAX_BYTES {
            self.flush_tx_batch();
        }
    }

    /// Publish the queued transactions as one gossip message.
    fn flush_tx_batch(&mut self) {
        self.tx_batch_bytes = 0;
        let transactions = std::mem::take(&mut self.tx_batch);
        if transactions.is_empty() {
            return;
        }
        let count = transactions.len();
        match common::wire::encode(&TransactionBatch { transactions }) {
            Ok(data) => {
                self.bytes_tx += data.len() as u64;
                let topic = IdentTopic::new(TRANSACTION_TOPIC);
                if let Err(e) = self.swarm.behaviour_mut().gossipsub.publish(topic, data) {
                    log_publish_error("transaction batch", e);
                } else {
                    debug!("📡 Broadcast {} transactions", count);
                }
            }
            Err(e) => warn!("Failed to serialize transaction batch: {}", e),
        }
    }

    /// Broadcast a block to all peers via gossipsub
    fn broadcast_block(&mut self, block: Block) {
        // Peers fetch any transaction they lack from us.
        for tx in &block.extrinsics {
            self.tx_cache.insert(tx.clone());
        }
        let msg = CompactBlockMessage {
            block: CompactBlock::from_block(&block),
        };
        let topic = IdentTopic::new(BLOCK_TOPIC);

        match common::wire::encode(&msg) {
            Ok(data) => {
                self.bytes_tx += data.len() as u64;
                if let Err(e) = self.swarm.behaviour_mut().gossipsub.publish(topic, data) {
                    log_publish_error("block", e);
                } else {
                    info!("📡 Broadcasted block to network");
                }
            }
            Err(e) => {
                warn!("Failed to serialize block: {}", e);
            }
        }
    }

    /// Broadcast a consensus message to all peers via gossipsub
    fn broadcast_consensus_message(&mut self, msg: ConsensusMessage) {
        let topic = IdentTopic::new(CONSENSUS_TOPIC);
        let msg = match msg {
            ConsensusMessage::Vote(vote) => ConsensusGossip::Vote(vote),
            ConsensusMessage::Proposal(proposal) => {
                for tx in &proposal.block.extrinsics {
                    self.tx_cache.insert(tx.clone());
                }
                ConsensusGossip::Proposal(Box::new(CompactProposal::from_proposal(&proposal)))
            }
        };

        match common::wire::encode(&msg) {
            Ok(data) => {
                self.bytes_tx += data.len() as u64;
                if let Err(e) = self.swarm.behaviour_mut().gossipsub.publish(topic, data) {
                    log_publish_error("consensus message", e);
                } else {
                    debug!("📡 Broadcasted consensus message to network");
                }
            }
            Err(e) => {
                warn!("Failed to serialize consensus message: {}", e);
            }
        }
    }

    // ========================================================================
    // Peer Management
    // ========================================================================

    /// Save current peers to disk
    pub fn save_peers(&mut self) {
        if let Err(e) = self.peer_store.save() {
            warn!("Failed to save peers: {}", e);
        } else {
            debug!("💾 Saved {} peers to disk", self.peer_store.len());
        }
    }

    /// Save reputation data to disk
    fn save_reputation(&self) -> Result<(), Box<dyn Error>> {
        let reputation_data = self.reputation.export()?;
        std::fs::write(
            &self.reputation_file,
            serde_json::to_string_pretty(&reputation_data)?,
        )?;
        debug!("💾 Saved reputation data to {}", self.reputation_file);
        Ok(())
    }

    /// Load reputation data from disk
    #[allow(dead_code)]
    fn load_reputation(&mut self) -> Result<(), Box<dyn Error>> {
        if let Ok(data) = std::fs::read_to_string(&self.reputation_file) {
            let reputation_data: serde_json::Value = serde_json::from_str(&data)?;
            self.reputation.import(reputation_data)?;
            debug!("📂 Loaded reputation data from {}", self.reputation_file);
        }
        Ok(())
    }

    /// Attempt to reconnect to known peers (bootstrap + saved)
    fn reconnect_known_peers(&mut self) {
        let mut seen = HashSet::new();

        // Clone to avoid borrow conflict with try_dial_known_addr
        let bootstrap_addresses = self.bootstrap_addresses.clone();
        for addr in &bootstrap_addresses {
            if seen.insert(addr.to_string()) {
                self.try_dial_known_addr(addr.clone());
            }
        }

        // Connect to saved peers
        let peer_addresses = self.peer_store.get_peers();
        for addr in &peer_addresses {
            let addr_str = addr.to_string();
            if seen.insert(addr_str) {
                self.try_dial_known_addr(addr.clone());
            }
        }
    }

    /// Attempt to dial a known address (non-blocking)
    fn try_dial_known_addr(&mut self, addr: Multiaddr) {
        // Already connected to whoever listens there: dialing again only
        // piled up duplicate connections (bootstrap addresses carry no peer
        // id, so libp2p cannot dedupe them itself).
        if let Some(peer) = self.dialed_peers.get(&addr.to_string()) {
            if self.swarm.is_connected(peer) {
                return;
            }
        }
        debug!("🔄 Attempting to connect to known peer: {}", addr);
        if let Err(e) = self.swarm.dial(addr.clone()) {
            debug!("Failed to dial {}: {}", addr, e);
        }
    }

    // ========================================================================
    // Utility Methods
    // ========================================================================

    /// Parse a bootstrap address string into a Multiaddr
    /// Supports formats: "/ip4/1.2.3.4/tcp/9000" or "1.2.3.4:9000"
    fn parse_bootstrap_addr(addr: &str) -> Option<Multiaddr> {
        // Try parsing as Multiaddr directly
        if let Ok(parsed) = addr.parse::<Multiaddr>() {
            return Some(parsed);
        }

        // Try parsing as host:port format
        let (host, port) = addr.rsplit_once(':')?;

        let multiaddr = if host.parse::<Ipv4Addr>().is_ok() {
            format!("/ip4/{}/tcp/{}", host, port)
        } else if host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("/ip6/{}/tcp/{}", host, port)
        } else {
            format!("/dns4/{}/tcp/{}", host, port)
        };

        match multiaddr.parse::<Multiaddr>() {
            Ok(parsed) => Some(parsed),
            Err(error) => {
                warn!("Invalid bootstrap node address '{}': {}", addr, error);
                None
            }
        }
    }

    /// Get the local peer ID
    pub fn local_peer_id(&self) -> PeerId {
        self.local_peer_id
    }

    /// Get number of connected peers
    pub fn connected_peers(&self) -> usize {
        self.swarm.connected_peers().count()
    }

    /// Get a snapshot of current network statistics
    pub fn stats(&self) -> NetworkStats {
        let info = self.swarm.network_info();
        let counters = info.connection_counters();
        NetworkStats {
            peer_count: info.num_peers(),
            connection_count: counters.num_established() as usize,
            pending_connections: counters.num_pending() as usize,
            bytes_rx: self.bytes_rx,
            bytes_tx: self.bytes_tx,
        }
    }
}

// ============================================================================
// Module Initialization
// ============================================================================

pub fn init() {
    println!("🌐 Network module initialized");
    println!("   - Gossipsub (pub/sub)");
    println!("   - Kademlia (DHT discovery)");
    println!("   - Request-Response (block sync)");
    println!("   - Rate limiting & reputation");
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_bootstrap_addr() {
        // IPv4 with port
        let addr = NetworkService::parse_bootstrap_addr("192.168.1.1:9000");
        assert!(addr.is_some());
        assert_eq!(addr.unwrap().to_string(), "/ip4/192.168.1.1/tcp/9000");

        // Full multiaddr format
        let addr = NetworkService::parse_bootstrap_addr("/ip4/10.0.0.1/tcp/9000");
        assert!(addr.is_some());

        // DNS format
        let addr = NetworkService::parse_bootstrap_addr("bootstrap.example.com:9000");
        assert!(addr.is_some());
        assert!(addr.unwrap().to_string().contains("dns4"));

        // Invalid address
        let addr = NetworkService::parse_bootstrap_addr("not-an-address");
        assert!(addr.is_none());
    }
}
