//! # Modular Blockchain Node - Main Entry Point
//!
//! This file implements the main node process that ties together all components:
//! - Consensus (BFT engine)
//! - Network (P2P layer)
//! - Mempool (transaction pool)
//! - Storage (block and state persistence)
//! - Rewards & Slashing (validator economics)
//! - RPC (API for clients)
//! - Metrics (monitoring)

#![recursion_limit = "256"]
//! - Consensus (BFT engine)
//! - Network (P2P layer)
//! - Mempool (transaction pool)
//! - Storage (block and state persistence)
//! - Rewards & Slashing (validator economics)
//! - RPC (API for clients)
//! - Metrics (monitoring)

use clap::{Parser, Subcommand};
use libp2p::request_response::{RequestId, ResponseChannel};
use libp2p::PeerId;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;
use tokio::time::interval;
use tracing::{debug, info, warn};

// Import from our modules
mod config;
#[cfg(feature = "otlp")]
mod otlp;
mod sync;

use config::NodeConfig;

// External imports
use common::consensus_types::ConsensusMessage;
use common::crypto::SigningKey;
use common::traits::Consensus;
use common::types::Block;

use consensus::bft::{BftEngine, BftEvent};
use consensus::slashing::{SlashingConfig, SlashingTracker};
use consensus::{EnhancedConsensus, FinalityGadget, ValidatorInfo};

use execution::evm::EvmExecutor;
use node::evm_store::ChainStoreEvmStore;

use network::protocol::BlockResponse;
use network::{NetworkCommand, NetworkEvent, NetworkService};

use node::tx_pool::TxPool;

use storage::receipt_store::ReceiptStore;
use storage::trie::PatriciaTrie;
use storage::{ChainStore, KeyValueStore, PruneConfig, StagedStore};

use node::block_producer::{BlockExecutor, BlockProducer, BlockProducerConfig};
use node::circuit_breaker::{CircuitBreaker, CircuitBreakerConfig};
use node::metrics::Metrics;

/// Seconds without a finalized block before a node attempts to re-sync from peers.
const SYNC_GRACE_SECS: u64 = 20;
/// Number of blocks requested per sync batch.
const SYNC_BATCH_SIZE: u32 = 128;
/// A sync request left in-flight longer than this is presumed dead (the peer
/// stopped responding without emitting an OutboundFailure) and is retried.
const SYNC_STUCK_SECS: u64 = 10;

/// CLI arguments parser
#[derive(Parser)]
#[command(name = "modular-node")]
#[command(about = "A production-ready modular blockchain node")]
#[command(version = "2.0.0")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start the node (normal operation)
    Start {
        #[arg(long, help = "Path to TOML configuration file")]
        config: PathBuf,

        #[arg(
            long,
            help = "Path to genesis JSON file",
            default_value = "genesis.json"
        )]
        genesis: PathBuf,
    },

    /// Generate a new validator keypair
    KeyGen {
        #[arg(
            long,
            help = "Output path for the key file",
            default_value = "validator_key.json"
        )]
        output: PathBuf,
    },

    /// Print a key file's public key, address and seed commitment, as JSON
    /// fields for a genesis validator entry (`public_key`,
    /// `seed_commitment`, `seed_chain_length`)
    KeyInfo {
        #[arg(long, help = "Key file", default_value = "validator_key.json")]
        key: PathBuf,
        #[arg(
            long,
            help = "Seed reveals to commit to",
            default_value_t = common::seed_reveal::DEFAULT_CHAIN_LEN
        )]
        chain_length: u64,
        #[arg(
            long,
            help = "Seed chain generation (0 at registration, +1 per rotate_seed_commitment)",
            default_value_t = 0
        )]
        generation: u64,
    },

    /// Submit a transaction to the node
    SubmitTx {
        #[arg(long, help = "Transaction payload (hex or plaintext)")]
        payload: String,

        #[arg(
            long,
            help = "RPC endpoint URL",
            default_value = "http://localhost:9933"
        )]
        rpc_url: String,
    },

    /// Query account balance
    QueryBalance {
        #[arg(long, help = "Account address (hex with 0x prefix)")]
        address: String,

        #[arg(
            long,
            help = "RPC endpoint URL",
            default_value = "http://localhost:9933"
        )]
        rpc_url: String,
    },

    /// Get block by height
    GetBlock {
        #[arg(long, help = "Block height")]
        height: u64,

        #[arg(
            long,
            help = "RPC endpoint URL",
            default_value = "http://localhost:9933"
        )]
        rpc_url: String,
    },

    /// Connect to a specific peer
    ConnectPeer {
        #[arg(long, help = "Peer multiaddress (e.g., /ip4/192.168.1.1/tcp/9000)")]
        multiaddr: String,

        #[arg(
            long,
            help = "RPC endpoint URL",
            default_value = "http://localhost:9933"
        )]
        rpc_url: String,
    },

    /// Start the faucet service (testnet token dispenser)
    Faucet,

    /// Show node status and statistics
    Status {
        #[arg(
            long,
            help = "RPC endpoint URL",
            default_value = "http://localhost:9933"
        )]
        rpc_url: String,
    },
}

/// Blocks `start_height..` (at most `limit`, clamped to `1..=SYNC_BATCH_SIZE`)
/// for a sync response, kept under the sync codec's message limit.
/// Sync requests served at once. Each holds a blocking-pool thread while it
/// reads and decodes up to a batch of blocks; past this, requests get an
/// empty response and the peer retries (or asks someone else).
const MAX_CONCURRENT_SYNC_SERVES: usize = 4;
static SYNC_SERVES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// A slot among `MAX_CONCURRENT_SYNC_SERVES`, released on drop.
struct SyncServeSlot;

impl SyncServeSlot {
    fn acquire() -> Option<Self> {
        use std::sync::atomic::Ordering;
        SYNC_SERVES
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < MAX_CONCURRENT_SYNC_SERVES).then_some(n + 1)
            })
            .ok()
            .map(|_| SyncServeSlot)
    }
}

impl Drop for SyncServeSlot {
    fn drop(&mut self) {
        SYNC_SERVES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
    }
}

/// Stored blocks for a sync request, in wire encoding: storage and the wire
/// use the same encoding, so they are sent as read (no decode/re-encode).
/// The requester checks every block anyway.
fn read_blocks_for_sync(
    chain_store: &ChainStore,
    start_height: u64,
    limit: u32,
) -> Result<Vec<Vec<u8>>, String> {
    let mut blocks = Vec::new();
    let tip = chain_store
        .get_latest_height()
        .map_err(|e| e.to_string())?
        .unwrap_or(0);
    if start_height > tip {
        return Ok(blocks);
    }
    let limit = u64::from(limit.clamp(1, SYNC_BATCH_SIZE));
    let end = start_height.saturating_add(limit - 1).min(tip);
    let mut bytes = 0usize;
    for height in start_height..=end {
        let Some(data) = chain_store
            .get_block_by_height(height)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };
        bytes = bytes.saturating_add(data.len());
        if bytes > network::protocol::MAX_MESSAGE_BYTES / 2 && !blocks.is_empty() {
            break;
        }
        blocks.push(data);
    }
    Ok(blocks)
}

/// Node statistics
struct NodeStats {
    start_time: Instant,
    blocks_processed: u64,
    transactions_processed: u64,
    last_block_time: Instant,
}

impl NodeStats {
    fn new() -> Self {
        Self {
            start_time: Instant::now(),
            blocks_processed: 0,
            transactions_processed: 0,
            last_block_time: Instant::now(),
        }
    }

    fn record_block(&mut self, tx_count: usize) {
        self.blocks_processed += 1;
        self.transactions_processed += tx_count as u64;
        self.last_block_time = Instant::now();
    }

    fn get_throughput(&self) -> f64 {
        let elapsed = self.start_time.elapsed().as_secs_f64();
        if elapsed > 0.0 {
            self.blocks_processed as f64 / elapsed
        } else {
            0.0
        }
    }
}

/// Main node structure
struct Node {
    // Core components
    #[allow(dead_code)]
    config: NodeConfig,
    chain_store: Arc<ChainStore>,
    /// Write stage over the database: each block's whole state transition is
    /// committed as one atomic batch (or discarded).
    staged: Arc<StagedStore>,
    #[allow(dead_code)]
    receipt_store: Arc<ReceiptStore>,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_id: u64,
    /// SHA-256 of the genesis file (data-dir manifest), named in snapshots.
    genesis_hash: String,
    max_gas_per_block: u64,
    /// Set when our state diverged from a finalized block; the node stops.
    fatal_error: Option<String>,
    /// Trusted (height, hash) checkpoints; see `node::checkpoints`.
    checkpoints: node::checkpoints::Checkpoints,

    // Consensus
    bft_engine: Arc<Mutex<BftEngine>>,
    finality_gadget: Arc<Mutex<FinalityGadget>>,

    // Execution
    block_executor: Arc<Mutex<BlockExecutor>>,
    block_producer: Arc<Mutex<BlockProducer>>,

    // Economic components

    // Transaction pool (mempool + MEV + account abstraction)
    tx_pool: Arc<TxPool>,
    /// This validator's key, used to sign double-sign evidence transactions.
    evidence_key: common::crypto::SigningKey,
    /// The validator key when it is held locally (not a remote signer).
    local_validator_key: Option<common::crypto::SigningKey>,
    /// Highest seed chain generation we submitted a rotation to.
    seed_rotation_submitted: tokio::sync::Mutex<u64>,
    /// Validators whose double signing we already reported on chain.
    reported_equivocators: std::collections::HashSet<Vec<u8>>,
    /// (height, block hash) of proposals that passed validation. The
    /// proposer rebroadcasts every second, and re-checking a full block on
    /// each copy took ~100 ms of the main loop.
    validated_proposals: std::collections::HashSet<(u64, [u8; 32])>,

    // Slashing tracker
    slashing_tracker: Arc<Mutex<SlashingTracker>>,

    // Network
    network_cmd_sender: Arc<tokio::sync::mpsc::Sender<NetworkCommand>>,
    network_event_receiver: tokio::sync::mpsc::Receiver<NetworkEvent>,

    // Monitoring
    metrics: Arc<Metrics>,
    #[allow(dead_code)]
    circuit_breaker: Arc<CircuitBreaker>,
    stats: NodeStats,

    // Persistence
    bft_state_path: PathBuf,

    // Block sync / catch-up state
    syncing: bool,
    /// Rotates sync requests across connected peers, so one peer that
    /// stops answering cannot stall catch-up forever.
    sync_peer_cursor: usize,
    /// Peer the in-flight sync request went to.
    sync_peer: Option<PeerId>,
    last_sync_attempt_at: Instant,
    last_finalize_at: Instant,
    /// Target time between blocks (`consensus.block_time_ms`).
    block_time: Duration,
    /// Our round-0 proposal, held back until the block time has passed
    /// since the last commit: (height, round, due).
    pending_propose: Option<(u64, u64, Instant)>,
    /// Set when the consensus engine signals that we are behind peers
    /// (BehindSync/NeedBlock) so the next sync tick triggers a fetch promptly.
    sync_requested: bool,

    // State pruning
    prune_config: PruneConfig,
}

impl Node {
    async fn new(
        config_path: PathBuf,
        genesis_path: PathBuf,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        info!("🚀 Initializing node components...");

        // ================================================================
        // 1. Load Configuration
        // ================================================================
        let config = NodeConfig::load(&config_path)?;
        info!("✅ Loaded configuration from {:?}", config_path);

        // ================================================================
        // 2. Initialize Storage
        // ================================================================
        let data_dir = &config.storage.data_dir;
        fs::create_dir_all(data_dir)?;

        // The database must hold this genesis and storage format; otherwise
        // refuse to start, or reset the chain data if the operator opted in
        // (see `node::data_dir`).
        let manifest = node::data_dir::Manifest::new(
            config.network.resolve_chain_id()?,
            &fs::read(&genesis_path)?,
        );
        let allow_reset = std::env::var("NODE_STORAGE_RESET_ON_INCOMPATIBLE")
            .map(|v| v == "true" || v == "1")
            .unwrap_or(false);
        if let node::data_dir::Status::Incompatible(reason) =
            node::data_dir::prepare(Path::new(data_dir), &manifest, allow_reset)?
        {
            tracing::warn!(
                "🧹 Reset chain data in {} ({}); keys kept, starting from genesis",
                data_dir,
                reason
            );
        }

        let base_store = ChainStore::open(node::data_dir::db_path(Path::new(data_dir)))?
            .inner()
            .clone();
        let staged = Arc::new(StagedStore::new(base_store));
        let kv_store: Arc<dyn storage::KeyValueStore> = staged.clone();
        let chain_store = Arc::new(ChainStore::new(kv_store.clone()));
        let receipt_store = Arc::new(ReceiptStore::new(kv_store.clone()));
        let state_trie = Arc::new(Mutex::new(PatriciaTrie::new(kv_store)?));

        // ================================================================
        // 3. Load Genesis if needed
        // ================================================================
        if chain_store.get_latest_height()?.is_none() && config.state_sync.enabled {
            // State sync: start from a checked snapshot instead of genesis.
            let below = config.network.checkpoints()?.highest().ok_or(
                "state sync needs a trusted checkpoint newer than the snapshot \
                 (network.trusted_checkpoints / NODE_NETWORK_TRUSTED_CHECKPOINTS), \
                 e.g. the latest block from an explorer you trust",
            )?;
            // Commit certificates are checked against chain-bound votes.
            common::consensus_types::set_consensus_chain_id(manifest.chain_id)?;
            let restore = node::state_sync::fetch(
                &config.state_sync.rpc_servers,
                manifest.chain_id,
                &manifest.genesis_hash,
                below,
            )
            .await?;
            chain_store.inner().write_batch(restore.batch)?;
            chain_store.flush()?;
            state_trie.lock().await.reload_root()?;
            info!(
                "📸 Restored state at height {} (block 0x{}, state root 0x{}); syncing to the checkpoint at {}",
                restore.height,
                hex::encode(restore.tip_hash),
                hex::encode(restore.state_root),
                below
            );
        }
        if chain_store.get_latest_height()?.is_none() {
            info!("📦 Initializing genesis state...");
            let genesis_content = fs::read_to_string(&genesis_path)?;
            let genesis_config: common::types::GenesisConfig =
                serde_json::from_str(&genesis_content)?;

            // The whole genesis state is written as one atomic batch, together
            // with its state root (which block 0's header must commit to).
            staged.begin()?;

            // Genesis balances live where transfers and /balance read them.
            for account in &genesis_config.accounts {
                node::accounts::store(&chain_store, &account.address, account.balance, 0)?;
            }

            for v in &genesis_config.validators {
                if v.commission_percent().is_none() {
                    return Err(format!(
                        "genesis validator 0x{}: commission_rate {} is not in [0, 1]",
                        hex::encode(v.address),
                        v.commission_rate
                    )
                    .into());
                }
                // Every validator needs an ML-DSA key and a seed chain to
                // propose with.
                let public_key = hex::decode(v.public_key.trim_start_matches("0x"))
                    .ok()
                    .filter(|k| k.len() == common::crypto::PUBLIC_KEY_LEN)
                    .ok_or_else(|| {
                        format!(
                            "genesis validator 0x{}: public_key is not an ML-DSA-65 key",
                            hex::encode(v.address)
                        )
                    })?;
                let anchor =
                    node::seed_state::parse_registration(&v.seed_commitment, v.seed_chain_length)
                        .map_err(|e| {
                        format!(
                            "genesis validator 0x{}: {} (run `node key-gen` for the values)",
                            hex::encode(v.address),
                            e
                        )
                    })?;
                node::seed_state::register(&state_trie, &public_key, anchor, v.seed_chain_length)
                    .await?;
            }
            // Initialize genesis validators in state trie (for /validators RPC)
            let validator_infos: Vec<serde_json::Value> = genesis_config
                .validators
                .iter()
                .map(|v| {
                    serde_json::json!({
                        "address": format!("0x{}", hex::encode(v.address)),
                        "public_key": v.public_key,
                        "stake": v.stake.to_string(),
                        "commission_rate": v.commission_percent().unwrap_or(0),
                        "is_active": true,
                        "blocks_produced": 0u64,
                        "blocks_missed": 0u64,
                        "delegator_count": 0u64,
                        "total_delegated": "0",
                    })
                })
                .collect();
            let validators_json = serde_json::to_vec(&validator_infos)?;
            state_trie
                .lock()
                .await
                .insert(b"validators", &validators_json)?;
            info!(
                "✅ Initialized {} validators in state trie",
                validator_infos.len()
            );

            // Bridge relayer set: mints need `threshold` of these relayers.
            if let Some(bridge) = &genesis_config.bridge {
                let config = node::bridge_mint::BridgeConfig {
                    relayers: bridge.relayers.clone(),
                    threshold: bridge.threshold,
                    eth_chain_id: bridge.eth_chain_id,
                    eth_bridge: bridge.eth_bridge.clone(),
                    mint_limit: bridge.mint_limit,
                    limit_window_blocks: bridge.limit_window_blocks,
                };
                if let Err(e) = config.validate() {
                    // Seeded anyway (governance can fix it); mints are
                    // refused until the contract binding is set.
                    warn!("🌉 Bridge config incomplete: {}", e);
                }
                state_trie.lock().await.insert(
                    node::bridge_mint::BRIDGE_CONFIG_KEY,
                    &serde_json::to_vec(&config)?,
                )?;
                info!(
                    "🌉 Bridge: {}-of-{} relayers",
                    bridge.threshold,
                    bridge.relayers.len()
                );
            }

            // Governance state is part of genesis (seeded once, here, so every
            // node starts from the same trie).
            node::governance_store::load_or_init(&state_trie).await?;
            node::runtime_upgrade_store::load_or_init(&state_trie).await?;

            // Supply at genesis, the base inflation is computed on.
            let mut genesis_supply = node::governance_store::SEED_TREASURY_BALANCE;
            for amount in genesis_config
                .accounts
                .iter()
                .map(|a| a.balance)
                .chain(genesis_config.validators.iter().map(|v| v.stake))
            {
                genesis_supply = genesis_supply
                    .checked_add(amount)
                    .ok_or("genesis supply overflows u128")?;
            }
            node::economics::init_genesis(&state_trie, genesis_supply).await?;
            info!("🪙 Genesis supply {}", genesis_supply);

            // Store genesis block
            let genesis_block = Block::genesis();
            let block_hash = genesis_block.hash();
            let block_data = storage::encode_block(&genesis_block)?;
            chain_store.put_block(&block_hash, &block_data)?;
            chain_store.put_block_height(0, &block_hash)?;
            chain_store.set_latest_height(0)?;

            let trie_root = state_trie.lock().await.root_hash();
            let flat = staged.staged_lthash()?.checksum();
            let root = node::state_root::compute(&flat, &trie_root);
            let mut meta = storage::WriteBatch::new();
            meta.put(storage::ColumnFamily::Meta, storage::STATE_ROOT_KEY, root);
            staged.commit(meta)?;
            info!("🌱 Genesis state root {}", hex::encode(root));
        }
        node::data_dir::write_manifest(Path::new(data_dir), &manifest)?;
        node::runtime_upgrade_store::check_supported(
            &state_trie,
            chain_store.get_latest_height()?.unwrap_or(0),
            true,
        )
        .await?;
        info!(
            "🧬 Runtime spec support: up to v{}",
            node::runtime_upgrade::SUPPORTED_SPEC_VERSION
        );
        if chain_store.get_state_root()?.is_none() {
            return Err(
                "Database has no state root (created before Phase 3). Wipe the data directory and restart."
                    .into(),
            );
        }

        // ================================================================
        // 4. Load Validator Keys
        // ================================================================
        let key_path = PathBuf::from(data_dir).join("validator_key.json");
        let signing_key: common::remote_signer::ValidatorSigner =
            match &config.validator.remote_signer {
                Some(address) => {
                    let auth_key = hex::decode(
                        config
                            .validator
                            .remote_signer_auth_key
                            .as_deref()
                            .ok_or("validator.remote_signer needs remote_signer_auth_key")?
                            .trim(),
                    )?;
                    if auth_key.len() != 32 {
                        return Err("remote_signer_auth_key must be 32 bytes of hex".into());
                    }
                    let address = address.clone();
                    let remote = tokio::task::spawn_blocking(move || {
                        common::remote_signer::RemoteSigner::connect(&address, auth_key)
                    })
                    .await??;
                    info!(
                        "🔐 Remote signer {} holds validator key {}",
                        config
                            .validator
                            .remote_signer
                            .as_deref()
                            .unwrap_or_default(),
                        hex::encode(remote.public_key())
                    );
                    common::remote_signer::ValidatorSigner::Remote(Arc::new(remote))
                }
                None => load_or_generate_key(&key_path)?.into(),
            };
        let public_key = signing_key.public_key();

        // ================================================================
        // 5. Setup Validator Set from Genesis
        // ================================================================
        let genesis_content = fs::read_to_string(&genesis_path)?;
        let genesis_config: common::types::GenesisConfig = serde_json::from_str(&genesis_content)?;

        let genesis_validators: Vec<ValidatorInfo> = genesis_config
            .validators
            .iter()
            .map(|v| ValidatorInfo {
                public_key: hex::decode(&v.public_key).unwrap_or_default(),
                stake: v.stake,
                slashed: false,
            })
            .collect();

        let chain_tip = chain_store.get_latest_height()?.unwrap_or(0);
        let validators: Vec<ValidatorInfo> = if chain_tip > 0 {
            match node::governance_store::load_consensus_validators(&state_trie).await {
                Ok(v) if !v.is_empty() => {
                    info!("✅ Loaded {} validators from state trie", v.len());
                    v
                }
                _ => {
                    info!(
                        "✅ Loaded {} validators from genesis (trie empty)",
                        genesis_validators.len()
                    );
                    genesis_validators.clone()
                }
            }
        } else {
            info!(
                "✅ Loaded {} validators from genesis",
                genesis_validators.len()
            );
            genesis_validators.clone()
        };

        // ================================================================
        // 6. Initialize Transaction Pool (MEV + account abstraction)
        // ================================================================
        // Numeric chain ID signed into every tx, vote and proposal. Startup
        // fails if it is not configured (no silent fallback to 1).
        let chain_id: u64 = config.network.resolve_chain_id()?;
        common::consensus_types::set_consensus_chain_id(chain_id)?;
        info!("⛓️  Chain ID {} ({})", chain_id, config.network.chain_id);
        let mempool_config = mempool::MempoolConfig {
            max_capacity: (config.security.max_tx_per_block * 2),
            max_per_sender: 100,
            min_fee_per_gas: 1_000_000_000,
            chain_id: Some(chain_id),
            max_gas_per_tx: config.security.max_gas_per_block,
            ..Default::default()
        };
        let validator_pubkeys: Vec<Vec<u8>> =
            validators.iter().map(|v| v.public_key.clone()).collect();
        let pool_accounts = chain_store.clone();
        let tx_pool = Arc::new(
            TxPool::new(mempool_config, validator_pubkeys)
                .with_account_reader(Arc::new({
                    let store = pool_accounts.clone();
                    move |addr: &[u8; 20]| node::accounts::load(&store, addr)
                }))
                .with_key_resolver(Arc::new(move |addr: &[u8; 20]| {
                    node::accounts::public_key(&pool_accounts, addr)
                })),
        );

        // ================================================================
        // 6b. Initialize Slashing Tracker
        // ================================================================
        let slashing_tracker =
            Arc::new(Mutex::new(SlashingTracker::new(SlashingConfig::default())));

        // ================================================================
        // 7. Initialize BFT Engine
        // ================================================================
        let bft_state_path = PathBuf::from(data_dir).join("bft_state.json");
        // Resume consensus from the persisted chain tip on restart. A fresh chain
        // (only the genesis block at slot 0) keeps the historical start (slot 0,
        // BFT height 1); an existing chain continues at slot tip+1 / height tip+2
        // so restarts don't re-produce blocks from slot 0 and break quorum.
        let (producer_start_slot, bft_start_height) = if chain_tip == 0 {
            (0u64, 1u64)
        } else {
            (chain_tip + 1, chain_tip + 2)
        };
        let mut engine = BftEngine::new(
            public_key.clone(),
            validators.clone(),
            bft_start_height,
            signing_key.clone(),
        );
        // Blocks are spaced by the target block time (it used to be
        // ignored: blocks came as fast as consensus finished, ~0.2 s).
        engine.set_commit_delay(Duration::from_millis(config.consensus.block_time_ms));
        // The proposer schedule is seeded by the tip this height builds on
        // (its VRF output).
        {
            let tip_seed = match chain_store.get_block_by_height(chain_tip)? {
                Some(data) => storage::decode_block(&data)?.header.schedule_seed(),
                None => Block::genesis().header.schedule_seed(),
            };
            engine.set_schedule_seed(tip_seed);
        }
        if let Some(saved) = node::bft_persist::BftStateStore::new(bft_state_path.clone()).load()? {
            info!(
                "🔐 Restored BFT safety state (last signed {:?}, locked: {})",
                saved.last_signed,
                saved.locked.is_some()
            );
            engine.restore_safety_state(saved);
        }
        let bft_engine = Arc::new(Mutex::new(engine));

        // ================================================================
        // 8. Initialize Finality Gadget
        // ================================================================
        let finality_gadget = Arc::new(Mutex::new(FinalityGadget::new(validators.clone())));

        // ================================================================
        // 9. Initialize Block Executor
        // ================================================================
        let evm_store = Arc::new(ChainStoreEvmStore::new(chain_store.clone()));
        let mut block_executor = BlockExecutor::new(
            EvmExecutor::with_store(evm_store.clone(), chain_id),
            chain_store.clone(),
        );
        block_executor.set_block_gas_limit(config.security.max_gas_per_block);
        let block_executor = Arc::new(Mutex::new(block_executor));

        // ================================================================
        // 11. Initialize Block Producer
        // ================================================================
        let block_producer_config = BlockProducerConfig {
            max_transactions_per_block: config.security.max_tx_per_block,
            max_gas_per_block: config.security.max_gas_per_block,
            target_gas_utilization: 0.5,
        };

        let mut producer_executor = BlockExecutor::new(
            EvmExecutor::with_store(evm_store, chain_id),
            chain_store.clone(),
        );
        producer_executor.set_block_gas_limit(config.security.max_gas_per_block);
        let block_producer = Arc::new(Mutex::new(BlockProducer::new(
            tx_pool.clone(),
            bft_engine.clone(),
            producer_executor,
            signing_key.clone(),
            block_producer_config,
        )));
        {
            let mut producer = block_producer.lock().await;
            producer.set_current_slot(producer_start_slot);
        }

        // ================================================================
        // 12. Initialize Economic Components
        // ================================================================

        // ================================================================
        // 13. Initialize Network
        // ================================================================
        let peer_store_path = format!("{}/peers.json", data_dir);
        let (network, network_cmd_sender, network_event_receiver) = NetworkService::with_max_peers(
            config.network.bootstrap_nodes.clone(),
            &peer_store_path,
            config.network.max_peers,
        )?;
        let network_cmd_sender = Arc::new(network_cmd_sender);

        // Start listening
        let p2p_addr: libp2p::Multiaddr = format!("/ip4/0.0.0.0/tcp/{}", config.network.p2p_port)
            .parse()
            .map_err(|e| format!("Invalid P2P address: {}", e))?;
        network_cmd_sender
            .send(NetworkCommand::StartListening(p2p_addr))
            .await?;
        if let Some(ws_port) = config.network.p2p_ws_port {
            let ws_addr: libp2p::Multiaddr = format!("/ip4/0.0.0.0/tcp/{}/ws", ws_port)
                .parse()
                .map_err(|e| format!("Invalid P2P WebSocket address: {}", e))?;
            info!("🌐 Accepting P2P over WebSocket on port {}", ws_port);
            network_cmd_sender
                .send(NetworkCommand::StartListening(ws_addr))
                .await?;
        }

        // Spawn network task
        tokio::spawn(network.run());
        // Gossiped transactions may omit a registered public key.
        {
            let store = chain_store.clone();
            network_cmd_sender
                .send(NetworkCommand::SetKeyLookup(network::KeyLookupHandle(
                    Arc::new(move |a: &[u8; 20]| node::accounts::public_key(&store, a)),
                )))
                .await?;
        }
        // Compact blocks from gossip are rebuilt from our mempool.
        {
            let pool = tx_pool.clone();
            network_cmd_sender
                .send(NetworkCommand::SetTxLookup(network::TxLookupHandle(
                    Arc::new(move |hash: &[u8; 32]| pool.get(hash)),
                )))
                .await?;
        }

        // ================================================================
        // 14. Initialize Circuit Breaker
        // ================================================================
        let circuit_breaker_config = CircuitBreakerConfig::default();
        let circuit_breaker = Arc::new(CircuitBreaker::new(circuit_breaker_config));

        // ================================================================
        // 15. Initialize Metrics
        // ================================================================
        let metrics = Arc::new(Metrics::new());

        // ================================================================
        // 16. Start RPC Server
        // ================================================================
        let rpc_server = node::rpc::RpcServer::new(
            tx_pool.clone(),
            chain_store.clone(),
            state_trie.clone(),
            metrics.clone(),
            (*network_cmd_sender).clone(),
            slashing_tracker.clone(),
            config.api.rate_limit,
            chain_id,
        )
        .with_snapshots(node::data_dir::snapshots_path(Path::new(data_dir)))
        .with_security(node::rpc::RpcSecurity {
            dev_mode: config.api.dev_mode,
            admin_token: config.api.admin_token.clone(),
            cors_origins: config.api.cors_origins.clone(),
            dev_funding_key: match (&config.api.dev_funding_key, config.api.dev_mode) {
                (Some(hex_seed), true) => Some(
                    hex::decode(hex_seed.trim())
                        .ok()
                        .and_then(|b| <[u8; 32]>::try_from(b.as_slice()).ok())
                        .ok_or("api.dev_funding_key must be a 32-byte hex seed")?,
                ),
                _ => None,
            },
        });
        if config.api.dev_mode {
            warn!(
                "⚠️ RPC dev mode: faucet, validator registration, delegation, bridge \
                 relayer and runtime-upgrade routes write state outside consensus. \
                 Never enable this on a shared network."
            );
            if config.api.admin_token.is_none() {
                warn!("⚠️ No api.admin_token set: admin routes are open to anyone who can reach the RPC port");
            }
        }

        let rpc_port = config.network.rpc_port;
        let rpc_server = Arc::new(rpc_server);
        tokio::spawn({
            let rpc_server = rpc_server.clone();
            async move {
                info!("🔌 RPC server listening on port {}", rpc_port);
                rpc_server.run(rpc_port).await;
            }
        });

        if config.api.enabled {
            let api_port = api_port_from_address(&config.api.address);
            if let Some(api_port) = api_port {
                tokio::spawn({
                    let rpc_server = rpc_server.clone();
                    async move {
                        info!("🔌 API server listening on port {}", api_port);
                        rpc_server.run(api_port).await;
                    }
                });
            } else {
                warn!(
                    "⚠️ Invalid API address {:?}, API server not started",
                    config.api.address
                );
            }
        }

        // Governance is seeded as part of genesis; nothing may write state
        // here, outside a block (it would change the committed state root).

        let prune_config = PruneConfig::from_mode(
            &config.storage.pruning_mode,
            Some(config.storage.blocks_to_keep),
            Some(config.storage.prune_every_n_blocks),
        );
        info!(
            "Storage pruning mode={} keep={} every={} blocks",
            prune_config.mode, prune_config.blocks_to_keep, prune_config.prune_every_n_blocks
        );

        let max_gas_per_block = config.security.max_gas_per_block;

        // Weak subjectivity: the chain we already hold must contain every
        // trusted checkpoint we have reached.
        let checkpoints = config.network.checkpoints()?;
        checkpoints.check_local(|height| {
            let Some(data) = chain_store
                .get_block_by_height(height)
                .map_err(|e| e.to_string())?
            else {
                return Ok(None);
            };
            storage::decode_block(&data)
                .map(|b| Some(b.hash()))
                .map_err(|e| format!("stored block {} is unreadable: {}", height, e))
        })?;
        if let Some(highest) = checkpoints.highest() {
            info!(
                "🧭 {} trusted checkpoint(s); sync must reach height {} before voting",
                checkpoints.len(),
                highest
            );
        }

        // Signs evidence transactions. With a remote signer the validator
        // key is not here, so evidence uses a separate local key (its
        // account needs a little balance for fees).
        let local_validator_key = signing_key.local_key().cloned();
        let evidence_key = {
            let key = match signing_key.local_key() {
                Some(key) => key.clone(),
                None => load_or_generate_key(&PathBuf::from(data_dir).join("evidence_key.json"))?,
            };
            let seed: [u8; 32] = key
                .to_bytes()
                .try_into()
                .map_err(|_| "evidence key is not a 32-byte Ed25519 seed")?;
            common::crypto::SigningKey::from_seed(seed)
        };
        let block_time = Duration::from_millis(config.consensus.block_time_ms);
        Ok(Self {
            config,
            chain_store,
            staged,
            receipt_store,
            state_trie,
            chain_id,
            genesis_hash: manifest.genesis_hash.clone(),
            max_gas_per_block,
            fatal_error: None,
            checkpoints,
            bft_engine,
            finality_gadget,
            block_executor,
            block_producer,
            tx_pool,
            evidence_key,
            local_validator_key,
            seed_rotation_submitted: tokio::sync::Mutex::new(0),
            reported_equivocators: std::collections::HashSet::new(),
            validated_proposals: std::collections::HashSet::new(),
            slashing_tracker,
            network_cmd_sender,
            network_event_receiver,
            metrics,
            circuit_breaker,
            stats: NodeStats::new(),
            bft_state_path,
            syncing: false,
            sync_peer_cursor: 0,
            sync_peer: None,
            last_sync_attempt_at: Instant::now(),
            last_finalize_at: Instant::now(),
            block_time,
            pending_propose: None,
            sync_requested: false,
            prune_config,
        })
    }

    /// Run main event loop
    async fn run(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        info!("🎉 Node fully initialized, starting consensus...");

        // Let the network layer filter consensus gossip by the validator set
        // from the start (and the engine pick up any set stored in the trie).
        if let Err(e) = self.sync_validator_set().await {
            warn!("Initial validator set sync failed: {}", e);
        }

        // Start first round
        let current_round;
        let mut pending_events = {
            let mut engine = self.bft_engine.lock().await;
            current_round = engine.round;
            engine.start_round(current_round)
        };

        // Timeouts are seconds long; 10 ms granularity is plenty (1 ms
        // locked the engine a thousand times a second for nothing).
        let mut consensus_interval = interval(Duration::from_millis(10));
        consensus_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut metrics_interval = interval(Duration::from_secs(5));
        let mut sync_interval = interval(Duration::from_secs(5));
        let mut repropose_interval = interval(Duration::from_secs(1));

        loop {
            // Process BFT events
            let mut new_events = Vec::new();
            for event in pending_events.drain(..) {
                if let Err(e) = self.handle_bft_event(event, &mut new_events).await {
                    warn!("Error handling BFT event: {}", e);
                }
            }
            pending_events.extend(new_events);

            if let Some(reason) = self.fatal_error.take() {
                tracing::error!("🛑 Stopping the node: {}", reason);
                self.shutdown().await?;
                return Err(reason.into());
            }

            tokio::select! {
                _ = consensus_interval.tick() => {
                    let mut engine = self.bft_engine.lock().await;
                    if let Some(timeout) = engine.check_timeout() {
                        pending_events.push(timeout);
                    }
                    if let Some((height, round, due)) = self.pending_propose {
                        if Instant::now() >= due {
                            self.pending_propose = None;
                            pending_events.push(BftEvent::NewRound(height, round));
                        }
                    }
                }

                _ = metrics_interval.tick() => {
                    if let Err(e) = self.update_live_metrics().await {
                        warn!("Error updating metrics: {}", e);
                    }
                }

                _ = sync_interval.tick() => {
                    if let Err(e) = self.maybe_trigger_sync().await {
                        warn!("Error in sync tick: {}", e);
                    }
                }

                _ = repropose_interval.tick() => {
                    // Re-broadcast our proposal so peers that entered this
                    // height/round late still receive it and can vote.
                    let events = {
                        let mut engine = self.bft_engine.lock().await;
                        engine.re_propose()
                    };
                    pending_events.extend(events);
                }

                Some(event) = self.network_event_receiver.recv() => {
                    if let Err(e) = self.handle_network_event(event, &mut pending_events).await {
                        warn!("Error handling network event: {}", e);
                    }
                }

                _ = tokio::signal::ctrl_c() => {
                    info!("🛑 Shutdown signal received");
                    self.shutdown().await?;
                    break;
                }
            }
        }

        Ok(())
    }

    /// Handle BFT events
    async fn handle_bft_event(
        &mut self,
        event: BftEvent,
        new_events: &mut Vec<BftEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match event {
            BftEvent::BroadcastVote(vote) => {
                // Persist the lock + signing watermark before the vote leaves
                // the node; if this fails, do not broadcast.
                self.persist_bft_state().await?;
                debug!("Broadcasting vote for round {}", vote.round);
                self.network_cmd_sender
                    .send(NetworkCommand::BroadcastConsensusMessage(
                        ConsensusMessage::Vote(vote),
                    ))
                    .await?;
            }

            BftEvent::RelayVote(vote) => {
                self.network_cmd_sender
                    .send(NetworkCommand::BroadcastConsensusMessage(
                        ConsensusMessage::Vote(vote),
                    ))
                    .await?;
            }

            BftEvent::BroadcastProposal(proposal) => {
                self.persist_bft_state().await?;
                info!("Broadcasting proposal for round {}", proposal.round);
                self.network_cmd_sender
                    .send(NetworkCommand::BroadcastConsensusMessage(
                        ConsensusMessage::Proposal(proposal),
                    ))
                    .await?;
            }

            BftEvent::FinalizeBlock(block, _) => {
                info!("🔒 Finalizing block at height {}", block.header.slot);
                self.last_finalize_at = Instant::now();

                if let Err(e) = self.apply_state_transition(&block).await {
                    // +2/3 of the stake finalized this block, so failing to apply
                    // it means our state is not theirs. Stop rather than vote on.
                    self.fatal_error = Some(format!(
                        "cannot apply finalized block {}: {}",
                        block.header.slot, e
                    ));
                    return Err(e);
                }

                // Remove transactions from pool
                self.tx_pool.remove_transactions(&block.extrinsics);

                // Slashing: advance block height tracker
                {
                    let mut tracker = self.slashing_tracker.lock().await;
                    tracker.update_height(block.header.slot);
                }

                self.prune_after(block.header.slot).await;

                // Hot-reload BFT validator set from trie (post-governance extrinsics)
                if let Err(e) = self.sync_validator_set().await {
                    warn!("Validator set sync failed: {}", e);
                }

                // Gossip the committed block for full nodes. Only its
                // proposer publishes it: every validator already holds it
                // (from the proposal), and gossipsub forwards the one copy
                // through the mesh. Four validators each publishing a
                // multi-megabyte post-quantum block would quadruple the
                // traffic that votes queue behind.
                let ours = {
                    let producer = self.block_producer.lock().await;
                    block.header.proposer == producer.public_key()
                };
                if ours {
                    self.network_cmd_sender
                        .send(NetworkCommand::BroadcastBlock(block))
                        .await?;
                }
            }

            BftEvent::NewRound(height, round) => {
                info!("🔄 New round: height={}, round={}", height, round);

                // Check if we're proposer
                let is_proposer = {
                    let engine = self.bft_engine.lock().await;
                    engine.is_proposer(height, round)
                };

                // Hold a round-0 proposal until the block time has passed
                // since the last commit (later rounds propose at once).
                let wait = self
                    .block_time
                    .saturating_sub(self.last_finalize_at.elapsed());
                if is_proposer && round == 0 && !wait.is_zero() {
                    self.pending_propose = Some((height, round, Instant::now() + wait));
                    return Ok(());
                }
                let still_here = {
                    let engine = self.bft_engine.lock().await;
                    (engine.height, engine.round, engine.step)
                        == (height, round, common::consensus_types::Step::Propose)
                };
                if is_proposer && still_here {
                    info!("🎁 I am the proposer for round {}/{}", height, round);
                    let mut producer = self.block_producer.lock().await;
                    match node::staking::next_validators_hash(
                        &self.state_trie,
                        height.saturating_sub(1),
                    )
                    .await
                    {
                        Ok(hash) => producer.next_validators_hash = hash,
                        Err(e) => {
                            warn!("Cannot compute the next validator set: {}", e);
                            return Ok(());
                        }
                    }
                    match node::seed_state::get(&self.state_trie, &producer.public_key()).await {
                        Ok(Some(state)) if state.remaining > 0 => {
                            producer.seed_remaining = state.remaining;
                            producer.seed_generation = state.generation;
                            if state.remaining <= node::seed_state::ROTATE_WINDOW {
                                self.rotate_seed_chain(&state).await;
                            }
                        }
                        Ok(_) => {
                            warn!("No seed reveals left for this validator; cannot propose");
                            return Ok(());
                        }
                        Err(e) => {
                            warn!("Cannot read our seed commitment: {}", e);
                            return Ok(());
                        }
                    }
                    let produce_started = Instant::now();
                    match producer.produce_block().await {
                        Ok(block) => {
                            self.metrics
                                .block_produce_seconds
                                .observe(produce_started.elapsed().as_secs_f64());
                            if !block.extrinsics.is_empty() {
                                info!(
                                    "⏱️ Built block with {} txs in {} ms",
                                    block.extrinsics.len(),
                                    produce_started.elapsed().as_millis()
                                );
                            }
                            info!(
                                "✅ Produced block with {} transactions",
                                block.extrinsics.len()
                            );
                            let mut engine = self.bft_engine.lock().await;
                            let events = engine.create_proposal(block);
                            new_events.extend(events);
                        }
                        Err(e) => warn!("Failed to produce block: {}", e),
                    }
                }
            }

            BftEvent::Timeout {
                step,
                height,
                round,
            } => {
                let mut engine = self.bft_engine.lock().await;
                if (engine.height, engine.round, engine.step) == (height, round, step) {
                    warn!("⏰ Timeout at step {:?}", step);
                }
                let events = engine.handle_timeout(step, height, round);
                new_events.extend(events);
            }

            BftEvent::BehindSync(_target_height) => {
                // Peers are ahead of us — request a contiguous sync on the
                // next sync tick so we catch up to the canonical chain.
                info!(
                    "🚩 Behind peers (height {}) — flagging sync",
                    _target_height
                );
                self.sync_requested = true;
            }

            BftEvent::Equivocation(evidence) => {
                if evidence.is_valid() {
                    let first = evidence.first.block_hash.unwrap_or([0u8; 32]);
                    let second = evidence.second.block_hash.unwrap_or([0u8; 32]);
                    self.slashing_tracker.lock().await.record_double_sign(
                        evidence.first.voter.clone(),
                        evidence.first.height,
                        first,
                        second,
                    );
                    if self
                        .reported_equivocators
                        .insert(evidence.first.voter.clone())
                    {
                        let action = serde_json::json!({
                            "action": "evidence",
                            "evidence": evidence,
                        });
                        if let Err(e) = self
                            .submit_evidence(action, &evidence.first.voter, evidence.first.height)
                            .await
                        {
                            warn!("Could not submit double-sign evidence: {}", e);
                            self.reported_equivocators.remove(&evidence.first.voter);
                        }
                    }
                }
            }

            BftEvent::ProposalEquivocation(evidence) => {
                // Two signed proposals for one round: slashable like a
                // double vote. Report each proposer once.
                if evidence.is_valid()
                    && self
                        .reported_equivocators
                        .insert(evidence.first.proposer.clone())
                {
                    let action = serde_json::json!({
                        "action": "proposal_evidence",
                        "evidence": evidence,
                    });
                    if let Err(e) = self
                        .submit_evidence(action, &evidence.first.proposer, evidence.first.height)
                        .await
                    {
                        warn!("Could not submit proposal evidence: {}", e);
                        self.reported_equivocators.remove(&evidence.first.proposer);
                    }
                }
            }

            BftEvent::NeedBlock(_hash, _height) => {
                // The network finalized a block we don't hold — fetch the
                // contiguous chain from a peer.
                info!(
                    "📥 Need block at height {} from peers — flagging sync",
                    _height
                );
                self.sync_requested = true;
            }
        }

        Ok(())
    }

    /// Handle network events
    async fn handle_network_event(
        &mut self,
        event: NetworkEvent,
        pending_events: &mut Vec<BftEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match event {
            NetworkEvent::TransactionReceived(tx) => {
                if let Err(e) = self.tx_pool.add_transaction(tx) {
                    debug!("Transaction rejected: {}", e);
                }
            }

            NetworkEvent::ConsensusMessageReceived(msg) => {
                let events = match msg {
                    ConsensusMessage::Vote(vote) => {
                        let mut engine = self.bft_engine.lock().await;
                        engine.handle_vote(vote)
                    }
                    ConsensusMessage::Proposal(proposal) => {
                        let (engine_height, validator_keys) = {
                            let engine = self.bft_engine.lock().await;
                            let keys: Vec<Vec<u8>> = engine
                                .validator_set()
                                .into_iter()
                                .map(|(pk, _)| pk)
                                .collect();
                            (engine.height, keys)
                        };
                        let proposal_key = (proposal.height, proposal.block.hash());
                        self.validated_proposals
                            .retain(|(h, _)| *h >= engine_height);
                        if proposal.height == engine_height
                            && !self.validated_proposals.contains(&proposal_key)
                        {
                            let next_set = node::staking::next_validators_hash(
                                &self.state_trie,
                                engine_height.saturating_sub(1),
                            )
                            .await;
                            let validate_started = Instant::now();
                            let checked = match next_set {
                                Ok(hash) if hash != proposal.block.header.next_validators_hash => {
                                    Err("next_validators_hash does not match our next validator set"
                                        .to_string())
                                }
                                Ok(_) => match node::seed_state::commitment_for(
                                    &self.state_trie,
                                    &proposal.block.header.proposer,
                                )
                                .await
                                {
                                    Ok(commitment) => self.validate_proposed_block(
                                        &proposal.block,
                                        &validator_keys,
                                        engine_height,
                                        &commitment,
                                    ),
                                    Err(e) => Err(e),
                                },
                                Err(e) => Err(e),
                            };
                            self.metrics
                                .proposal_validate_seconds
                                .observe(validate_started.elapsed().as_secs_f64());
                            if !proposal.block.extrinsics.is_empty() {
                                info!(
                                    "⏱️ Validated proposal ({} txs) in {} ms",
                                    proposal.block.extrinsics.len(),
                                    validate_started.elapsed().as_millis()
                                );
                            }
                            if checked.is_ok() {
                                self.validated_proposals.insert(proposal_key);
                            }
                            if let Err(e) = checked {
                                // Not voting for it: we prevote nil on timeout.
                                self.metrics
                                    .proposals_rejected
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                warn!(
                                    "Rejecting proposal at height {} round {}: {}",
                                    proposal.height, proposal.round, e
                                );
                                return Ok(());
                            }
                        }
                        let mut engine = self.bft_engine.lock().await;
                        engine.handle_proposal(proposal)
                    }
                };
                pending_events.extend(events);
            }

            NetworkEvent::BlockReceived { block, source } => {
                self.handle_incoming_block(block, source).await?;
            }

            NetworkEvent::BlockRequestReceived {
                peer,
                request_id,
                start_height,
                limit,
                channel,
            } => {
                self.handle_block_request(peer, request_id, start_height, limit, channel)
                    .await?;
            }

            NetworkEvent::BlockResponseReceived { peer, blocks, .. } => {
                self.handle_block_response(peer, blocks, pending_events)
                    .await?;
            }

            NetworkEvent::BlockRequestFailed { .. } => {
                // A sync request failed (peer unreachable or timed out) and no
                // response will ever arrive. Clear the in-flight sync flag so
                // the next sync tick retries — otherwise `syncing` stays true
                // forever and the node never catches up.
                if self.syncing {
                    warn!("Block sync request failed — clearing sync so it can retry");
                    self.syncing = false;
                    self.sync_requested = true;
                }
            }

            NetworkEvent::ListeningOn(addr) => {
                info!("🔊 Network listening on {}", addr);
            }
        }

        Ok(())
    }

    /// Handle an incoming block from gossip.
    ///
    /// Blocks are NEVER applied here: a block may only enter the chain store
    /// through a BFT `FinalizeBlock` (the node participated in the quorum) or
    /// through a contiguous sync fetch from a peer. Applying gossip blocks
    /// directly previously let each validator's store diverge (forks) and let
    /// the engine drift from the store, which then required an unsafe engine
    /// reset that could reuse block slots.
    ///
    /// Instead a gossip block only informs sync: if it is further ahead than
    /// our tip by more than one, we are missing intermediate blocks and request
    /// a contiguous sync from the sender.
    async fn handle_incoming_block(
        &mut self,
        block: Block,
        source: PeerId,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if block.header.slot == 0 {
            return Ok(());
        }

        let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
        let block_slot = block.header.slot;

        // Current or near-future block: we either already have it or will
        // finalize slot tip+1 through BFT ourselves.
        if block_slot <= tip + 1 {
            return Ok(());
        }

        // We are missing intermediate blocks. Request a contiguous sync from
        // the sender, which presumably holds the canonical chain.
        if !self.syncing {
            info!(
                "Block at slot {} ahead of tip {} — requesting sync",
                block_slot, tip
            );
            self.syncing = true;
            self.last_sync_attempt_at = Instant::now();
            self.sync_peer = Some(source);
            self.network_cmd_sender
                .send(NetworkCommand::RequestBlock {
                    peer: source,
                    start_height: if tip == 0 { 0 } else { tip + 1 },
                    limit: SYNC_BATCH_SIZE,
                })
                .await?;
        }
        Ok(())
    }

    /// Application-level validity of a proposed block for BFT height
    /// `height` (which finalizes slot `height - 1`) on top of our tip.
    #[tracing::instrument(
        name = "validate_proposal",
        skip_all,
        fields(height = block.header.slot, txs = block.extrinsics.len())
    )]
    fn validate_proposed_block(
        &self,
        block: &Block,
        validator_keys: &[Vec<u8>],
        height: u64,
        seed_commitment: &[u8; 32],
    ) -> Result<(), String> {
        // Rewards and block stats credit `header.proposer`, the validator
        // that built and signed the block (checked in validate_block). It
        // need not be this round's proposer: under the Tendermint rules a
        // proposer re-proposes a block that was already prevoted in an
        // earlier round, built by someone else. (Requiring a match rejected
        // those and cost rounds.) The round's proposer is authenticated by
        // the engine through the proposal signature.
        if !validator_keys
            .iter()
            .any(|k| k.as_slice() == block.header.proposer.as_slice())
        {
            return Err("block was not built by a validator".into());
        }
        let parent = latest_block(&self.chain_store).map_err(|e| e.to_string())?;
        let state_root = self
            .chain_store
            .get_state_root()
            .map_err(|e| e.to_string())?
            .ok_or("no committed state root")?;
        let parent_validators = self.parent_cert_set().map_err(|e| e.to_string())?;
        node::block_producer::validate_block(
            block,
            &parent,
            &parent_validators,
            height.saturating_sub(1),
            &state_root,
            seed_commitment,
            self.chain_id,
            self.max_gas_per_block,
            &|a: &[u8; 20]| node::accounts::public_key(&self.chain_store, a),
        )
    }

    /// Verify and apply a block fetched by sync, which we know is a
    /// contiguous extension of our chain.
    #[tracing::instrument(
        name = "apply_block",
        skip_all,
        fields(height = block.header.slot, txs = block.extrinsics.len())
    )]
    async fn apply_block(&mut self, block: &Block) -> Result<(), Box<dyn std::error::Error>> {
        let validators = self.get_validator_list().await?;
        // Finality: a synced block must carry +2/3 precommits from the
        // validator set. A proposer signature alone proves nothing — one
        // validator key could otherwise feed us an arbitrary chain.
        // (BFT height h finalizes block slot h - 1.)
        match &block.commit {
            Some(cert) => {
                cert.verify(&block.hash(), block.header.slot + 1, &validators)
                    .map_err(|e| format!("Invalid commit certificate: {}", e))?;
            }
            None => return Err("Block has no commit certificate".into()),
        }
        if let Some(want) = self.checkpoints.at(block.header.slot) {
            if *want != block.hash() {
                return Err(format!(
                    "block at checkpoint height {} is not the trusted checkpoint",
                    block.header.slot
                )
                .into());
            }
        }
        let consensus = EnhancedConsensus::new(validators);
        if let Err(e) = consensus.verify_block(block) {
            warn!("Invalid block: {}", e);
            return Err(format!("Invalid block: {}", e).into());
        }
        // The proposer named in the header (and signing it) must be one of
        // the validators.
        if consensus.verify_block_author(block).as_deref() != Some(&block.header.proposer[..]) {
            return Err("Block header is not signed by its proposer".into());
        }

        if let Err(e) = self.apply_state_transition(block).await {
            // The block is certified, so a failure here means we diverged.
            self.fatal_error = Some(format!(
                "cannot apply certified block {}: {}",
                block.header.slot, e
            ));
            return Err(e);
        }

        self.tx_pool.remove_transactions(&block.extrinsics);
        info!("✅ Processed block at height {}", block.header.slot);
        Ok(())
    }

    /// The state transition for one finalized block, applied atomically.
    ///
    /// 1. The header must commit to our state after its parent.
    /// 2. Execute transactions, then rewards, block stats, governance,
    ///    runtime upgrades and the treasury fee — all staged in memory.
    /// 3. Compute the new state root and write everything (block, receipts,
    ///    state, trie, commitment, root) as one batch. On any error the stage
    ///    is discarded and the database is unchanged.
    #[tracing::instrument(name = "execute_block", skip_all, fields(height = block.header.slot))]
    async fn apply_state_transition(
        &mut self,
        block: &Block,
    ) -> Result<Vec<execution::evm::TransactionReceipt>, Box<dyn std::error::Error>> {
        // Never execute a block under rules this binary does not implement
        // (e.g. a node syncing past an upgrade on the old release).
        if let Err(e) =
            node::runtime_upgrade_store::check_supported(&self.state_trie, block.header.slot, false)
                .await
        {
            self.fatal_error = Some(e.clone());
            return Err(e.into());
        }
        let expected = self
            .chain_store
            .get_state_root()?
            .ok_or("No committed state root")?;
        if block.header.state_root != expected {
            if node::state_sync::restored_at(&self.chain_store)
                == Some(block.header.slot.saturating_sub(1))
            {
                // The first block on top of a restored snapshot commits to a
                // different state: the snapshot was bad. Retrying cannot help.
                let reason = format!(
                    "the state-sync snapshot at height {} is not the chain's state \
                     (block {} commits to {}, the snapshot to {}). Wipe the data \
                     directory and restart, with other state_sync.rpc_servers.",
                    block.header.slot - 1,
                    block.header.slot,
                    hex::encode(block.header.state_root),
                    hex::encode(expected)
                );
                self.fatal_error = Some(reason.clone());
                return Err(reason.into());
            }
            return Err(format!(
                "state root mismatch at slot {}: block commits to {}, ours is {}",
                block.header.slot,
                hex::encode(block.header.state_root),
                hex::encode(expected)
            )
            .into());
        }

        // Rewards and block stats credit the proposer named in the header,
        // never one derived from local bookkeeping (identical blocks from two
        // proposers once made nodes disagree on who proposed).
        if !block.header.verify_proposer_signature() {
            return Err(
                format!("block {} is not signed by its proposer", block.header.slot).into(),
            );
        }
        // The proposer's hash-chain reveal seeds the next height's schedule.
        let parent_seed = latest_block(&self.chain_store)?.header.schedule_seed();
        let commitment =
            node::seed_state::commitment_for(&self.state_trie, &block.header.proposer).await?;
        block.header.verify_seed(&parent_seed, &commitment)?;
        let proposer = block.header.proposer.to_vec();

        let started = Instant::now();
        self.staged.begin()?;
        let result = self.stage_block_effects(block, proposer).await;
        let effects_ms = started.elapsed().as_millis();
        let receipts = match result {
            Ok(receipts) => receipts,
            Err(e) => {
                self.staged.discard();
                self.state_trie.lock().await.reload_root()?;
                return Err(e);
            }
        };

        let trie_root = self.state_trie.lock().await.root_hash();
        let flat = self.staged.staged_lthash()?.checksum();
        let root = node::state_root::compute(&flat, &trie_root);
        let mut meta = storage::WriteBatch::new();
        meta.put(storage::ColumnFamily::Meta, storage::STATE_ROOT_KEY, root);
        if let Err(e) = self.staged.commit(meta) {
            self.staged.discard();
            self.state_trie.lock().await.reload_root()?;
            return Err(e);
        }
        self.maybe_snapshot(block.header.slot).await;
        // This block may have activated an upgrade: an old binary stops here,
        // at the same height on every node, before executing the next block.
        if let Err(e) =
            node::runtime_upgrade_store::check_supported(&self.state_trie, block.header.slot, true)
                .await
        {
            tracing::error!("🛑 {}", e);
            self.fatal_error = Some(e);
        }
        debug!(
            "State root after slot {}: {}",
            block.header.slot,
            hex::encode(root)
        );
        if !block.extrinsics.is_empty() {
            info!(
                "⏱️ Applied block {} ({} txs): {} ms total, {} ms of it executing and staging",
                block.header.slot,
                block.extrinsics.len(),
                started.elapsed().as_millis(),
                effects_ms
            );
        }

        self.metrics.record_block();
        self.metrics.update_finalized_height(block.header.slot);
        self.metrics
            .block_apply_seconds
            .observe(started.elapsed().as_secs_f64());
        if let Some(cert) = &block.commit {
            self.metrics.block_commit_round.observe(cert.round as f64);
        }
        self.metrics.record_block_interval();
        self.stats.record_block(block.extrinsics.len());
        Ok(receipts)
    }

    /// Everything a block changes, written into the open stage.
    async fn stage_block_effects(
        &mut self,
        block: &Block,
        proposer: Vec<u8>,
    ) -> Result<Vec<execution::evm::TransactionReceipt>, Box<dyn std::error::Error>> {
        // Issuance goes to the validators whose precommits finalized the
        // parent, as listed in the block's last commit. The proposer picked
        // that certificate and the header commits to it, so every node pays
        // the same validators (a node's own collected precommits differ, which
        // once forked the state root).
        let parent = latest_block(&self.chain_store)?;
        let voters =
            node::block_producer::verify_last_commit(block, &parent, &self.parent_cert_set()?)?;
        // Record the set certifying *this* block (the set before it applies),
        // for checking the next block's last commit.
        let cert_set = serde_json::to_vec(&self.get_validator_list().await?)?;
        self.staged
            .put(storage::ColumnFamily::State, CERT_SET_KEY, &cert_set)?;

        // The proposer's seed reveal opens its commitment (checked before
        // staging); the commitment moves to the reveal.
        node::seed_state::apply(&self.state_trie, &block.header).await?;

        // Epoch rotation and matured unbonding, before the block's own
        // transactions (so the next set is fixed by the state before it).
        let certifying =
            node::staking::begin_block(&self.state_trie, &self.chain_store, block.header.slot)
                .await?;

        let exec_started = Instant::now();
        let (receipts, fees) = {
            let mut executor = self.block_executor.lock().await;
            let receipts = executor.execute_and_commit(block)?;
            (receipts, executor.last_block_fees())
        };
        if !block.extrinsics.is_empty() {
            info!(
                "⏱️ Executed {} txs of block {} in {} ms",
                block.extrinsics.len(),
                block.header.slot,
                exec_started.elapsed().as_millis()
            );
        }

        // Everything below is part of the state transition. A failure here
        // is a storage error or corrupt state (rule violations by a single
        // transaction are recorded as failed receipts instead), so it fails
        // the block: the staged writes are discarded and, for a certified
        // block, the node halts rather than commit a state root that differs
        // from the network's. These used to be logged and skipped.
        if !proposer.is_empty() {
            node::governance_store::record_block_stats(
                &self.state_trie,
                &certifying,
                block.header.slot,
                &parent.header.schedule_seed(),
                &proposer,
            )
            .await
            .map_err(|e| format!("recording block stats: {}", e))?;
        }

        // Issuance: inflation follows the bonded ratio, and the provision
        // goes to the set that certified this block, by stake.
        // Only validators that signed the last commit earn; an offline one
        // earns nothing. (Block 1 has no last commit: everyone earns.)
        let signers: Vec<_> = certifying
            .iter()
            .filter(|v| voters.contains(&v.public_key))
            .cloned()
            .collect();
        let earners = if signers.is_empty() {
            &certifying
        } else {
            &signers
        };
        let issuance = node::economics::distribute(&self.state_trie, &self.chain_store, earners)
            .await
            .map_err(|e| format!("issuance: {}", e))?;
        debug!(
            "🪙 Block {}: issued {} (inflation {} bps, bonded {} of {})",
            block.header.slot,
            issuance.paid,
            issuance.inflation / (node::economics::DEC / 10_000),
            issuance.bonded,
            issuance.supply
        );

        // Governance actions, from authenticated txs only
        let authenticated = node::block_producer::BlockExecutor::successful_txs(block, &receipts);
        let mut receipts = receipts;
        match node::governance_store::apply_extrinsics(
            &self.state_trie,
            &self.chain_store,
            &authenticated,
            block.header.slot,
        )
        .await
        {
            // Record refused actions as failed (the tx still paid gas and
            // used its nonce, like a reverted call).
            Ok(refused) => {
                for (hash, reason) in refused {
                    let Some(i) = block.extrinsics.iter().position(|t| t.hash() == hash) else {
                        continue;
                    };
                    let receipt = node::block_producer::BlockExecutor::failed_receipt(reason);
                    self.chain_store
                        .put_receipt(&hash, &serde_json::to_vec(&receipt)?)?;
                    receipts[i] = receipt;
                }
            }
            Err(e) => return Err(format!("applying governance actions: {}", e).into()),
        }

        node::runtime_upgrade_store::apply_at_height(&self.state_trie, block.header.slot)
            .await
            .map_err(|e| format!("applying runtime upgrades: {}", e))?;

        // Base fees were taken from senders and are gone from accounts: 10%
        // funds the treasury, the rest is burned. (This used to credit the
        // treasury from nothing and only log a "burn".) Tips were already
        // credited to the proposer during execution.
        if fees.burned > 0 {
            let to_treasury = fees.burned / 10;
            debug!(
                "🔥 Block {}: {} burned, {} to treasury, {} in tips",
                block.header.slot,
                fees.burned - to_treasury,
                to_treasury,
                fees.tips
            );
            node::governance_store::collect_treasury_fee(&self.state_trie, to_treasury)
                .await
                .map_err(|e| format!("treasury fee collection: {}", e))?;
            node::economics::record_burn(&self.state_trie, fees.burned - to_treasury)
                .await
                .map_err(|e| format!("recording burned fees: {}", e))?;
        }

        Ok(receipts)
    }

    /// Prune old blocks/receipts below the retention window (not state).
    async fn prune_after(&self, slot: u64) {
        match self.chain_store.maybe_prune(&self.prune_config, slot) {
            Ok(stats) if stats.blocks_pruned > 0 => {
                info!(
                    "🧹 Pruned {} blocks, {} receipts (cutoff height {})",
                    stats.blocks_pruned, stats.receipts_pruned, stats.to_height
                );
                if let Ok(removed) = self.state_trie.lock().await.gc_orphan_nodes() {
                    if removed > 0 {
                        info!("🧹 Trie GC removed {} orphan nodes", removed);
                    }
                }
            }
            Ok(_) => {}
            Err(e) => warn!("State pruning failed: {}", e),
        }
    }

    /// Every `state_sync.snapshot_interval` blocks, write a snapshot of the
    /// state just committed. Runs between blocks, so the state is consistent;
    /// the file is written off the consensus loop. Failures are logged only:
    /// snapshots are a service to other nodes, not part of consensus.
    #[tracing::instrument(name = "snapshot", skip(self))]
    async fn maybe_snapshot(&self, height: u64) {
        let interval = self.config.state_sync.snapshot_interval;
        if interval == 0 || height == 0 || !height.is_multiple_of(interval) {
            return;
        }
        let started = Instant::now();
        let snapshot = {
            let trie = self.state_trie.lock().await;
            node::state_sync::create(
                &self.chain_store,
                &trie,
                height,
                self.chain_id,
                &self.genesis_hash,
            )
        };
        let bytes = match snapshot {
            Ok(s) => s.encode(),
            Err(e) => {
                warn!("📸 Snapshot at {} failed: {}", height, e);
                return;
            }
        };
        let dir = node::data_dir::snapshots_path(Path::new(&self.config.storage.data_dir));
        let read_ms = started.elapsed().as_millis();
        tokio::task::spawn_blocking(move || match node::state_sync::save(&dir, height, &bytes) {
            Ok(()) => info!(
                "📸 Snapshot at height {} ({} KB, read in {} ms)",
                height,
                bytes.len() / 1000,
                read_ms
            ),
            Err(e) => warn!("📸 Saving snapshot at {} failed: {}", height, e),
        });
    }

    /// Hash of the block currently at our chain tip.
    fn current_tip_hash(&self) -> Result<[u8; 32], Box<dyn std::error::Error>> {
        match self.chain_store.get_latest_height()? {
            Some(height) => match self.chain_store.get_block_by_height(height)? {
                Some(data) => Ok(storage::decode_block(&data)?.hash()),
                None => Ok(Block::genesis().hash()),
            },
            None => Ok(Block::genesis().hash()),
        }
    }

    /// Periodically check whether we are behind peers or consensus has stalled
    /// and, if so, request a contiguous block sync from a connected peer so the
    /// node can catch up to the canonical chain.
    ///
    /// Triggered when:
    /// - the engine signals we are behind (BehindSync / NeedBlock),
    /// - the BFT engine height no longer matches the chain tip + 2 (desync), or
    /// - no block has been finalized for a while (stall).
    ///
    /// The engine is only ever advanced AFTER a sync has brought the chain
    /// store up to the peer's canonical chain (finish_sync). We never reset the
    /// engine forward to a stale local tip, which previously let a node re-propose
    /// an already-committed slot (an equivocation vector that forked the chain).
    async fn maybe_trigger_sync(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.syncing {
            // Watchdog: a request that never completes (peer stopped responding
            // and no OutboundFailure fires) must not wedge the node forever.
            // Clear the flag so the next tick retries against another peer.
            if self.last_sync_attempt_at.elapsed() >= Duration::from_secs(SYNC_STUCK_SECS) {
                warn!(
                    "Sync request in-flight for {}s without completing — clearing sync flag to retry",
                    SYNC_STUCK_SECS
                );
                self.syncing = false;
                // A request that neither completes nor fails means the
                // connection's request handling is wedged: drop the peer's
                // connections so the next attempt starts from fresh ones.
                if let Some(peer) = self.sync_peer.take() {
                    let _ = self
                        .network_cmd_sender
                        .send(NetworkCommand::DisconnectPeer(peer))
                        .await;
                }
            } else {
                return Ok(());
            }
        }

        let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
        let engine_height = {
            let engine = self.bft_engine.lock().await;
            engine.height
        };
        let desync = tip > 0 && engine_height != tip + 2;
        let sync_requested = std::mem::take(&mut self.sync_requested);
        let urgent = sync_requested || desync;

        let stalled = self.last_finalize_at.elapsed() >= Duration::from_secs(SYNC_GRACE_SECS);

        // Non-urgent (stall) triggers are throttled; urgent ones retry quickly.
        if !urgent && !stalled {
            return Ok(());
        }
        if !urgent && self.last_sync_attempt_at.elapsed() < Duration::from_secs(SYNC_GRACE_SECS) {
            return Ok(());
        }
        if urgent && self.last_sync_attempt_at.elapsed() < Duration::from_secs(2) {
            return Ok(());
        }

        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.network_cmd_sender
            .send(NetworkCommand::ListConnectedPeers(reply_tx))
            .await?;
        // Bound the wait so a stalled reply can never wedge the main loop
        // (which would stop draining network events and deadlock the network).
        let peers = tokio::time::timeout(Duration::from_secs(5), reply_rx)
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_default();
        // A different peer on each attempt: a peer whose request stream hangs
        // (no response and no failure event) once wedged a validator that
        // kept asking it forever.
        let peer = if peers.is_empty() {
            None
        } else {
            self.sync_peer_cursor = self.sync_peer_cursor.wrapping_add(1);
            peers.get(self.sync_peer_cursor % peers.len()).copied()
        };

        match peer {
            Some(peer) => {
                info!(
                    "⚠️ Behind peers at height {} (engine {}) — requesting sync from {}",
                    tip, engine_height, peer
                );
                self.syncing = true;
                self.last_sync_attempt_at = Instant::now();
                self.sync_peer = Some(peer);
                self.network_cmd_sender
                    .send(NetworkCommand::RequestBlock {
                        peer,
                        start_height: if tip == 0 { 0 } else { tip + 1 },
                        limit: SYNC_BATCH_SIZE,
                    })
                    .await?;
            }
            None => {
                if desync {
                    warn!(
                        "Consensus behind (engine {}, tip {}) but no peers connected — will retry",
                        engine_height, tip
                    );
                } else {
                    debug!("Consensus stalled but no peers connected — will retry");
                }
            }
        }
        Ok(())
    }

    /// Serve a block-sync request from a peer with the blocks we have stored.
    ///
    /// Runs on a blocking worker, not the consensus event loop: reading and
    /// decoding up to a full batch of blocks used to stall the loop that
    /// drives BFT timeouts, so a peer spamming requests could make this
    /// validator miss rounds. `limit` is clamped to `1..=SYNC_BATCH_SIZE`
    /// (0 used to underflow `start + limit - 1`).
    async fn handle_block_request(
        &self,
        peer: PeerId,
        _request_id: RequestId,
        start_height: u64,
        limit: u32,
        channel: ResponseChannel<BlockResponse>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let chain_store = self.chain_store.clone();
        let network_cmd_sender = self.network_cmd_sender.clone();
        let Some(slot) = SyncServeSlot::acquire() else {
            debug!("Sync: busy, sending {} an empty response", peer);
            let _ = network_cmd_sender.try_send(NetworkCommand::SendBlockResponse {
                channel,
                encoded: Vec::new(),
            });
            return Ok(());
        };
        tokio::spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                let _slot = slot;
                read_blocks_for_sync(&chain_store, start_height, limit)
            })
            .await;
            let blocks = match read {
                Ok(Ok(blocks)) => blocks,
                Ok(Err(e)) => {
                    warn!("Sync: cannot read blocks for {}: {}", peer, e);
                    Vec::new()
                }
                Err(e) => {
                    warn!("Sync: block read task failed for {}: {}", peer, e);
                    Vec::new()
                }
            };
            debug!(
                "Serving {} blocks to {} starting at height {}",
                blocks.len(),
                peer,
                start_height
            );
            if let Err(e) = network_cmd_sender
                .send(NetworkCommand::SendBlockResponse {
                    channel,
                    encoded: blocks,
                })
                .await
            {
                warn!("Sync: cannot send block response to {}: {}", peer, e);
            }
        });
        Ok(())
    }

    /// Apply a batch of blocks received in response to a sync request.
    ///
    /// Blocks must arrive in contiguous order. The first block may be a
    /// replacement of our current tip (e.g. the produced slot-0 block replacing
    /// the genesis entry at height 0) — that is adopted if it differs. When the
    /// peer's chain has been fully fetched the BFT engine is reset to the new
    /// chain tip so consensus resumes on the canonical chain.
    async fn handle_block_response(
        &mut self,
        peer: PeerId,
        blocks: Vec<Block>,
        pending_events: &mut Vec<BftEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // A response can arrive after the watchdog stopped waiting for it.
        // Its blocks are verified like any other, so use them if they extend
        // our chain instead of dropping them.
        if !self.syncing {
            let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
            if !blocks.iter().any(|b| b.header.slot > tip) {
                return Ok(());
            }
            self.syncing = true;
        }

        let total_received = blocks.len();
        let mut applied = 0usize;
        let mut advanced = 0usize;

        for block in blocks {
            let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
            let slot = block.header.slot;

            // Replacement of our current tip — only for slot 0 (the local
            // genesis placeholder vs. the network's block 0). A finalized block
            // is never replaced.
            if slot == tip && tip == 0 {
                let tip_hash = self.current_tip_hash()?;
                if block.hash() != tip_hash {
                    if let Err(e) = self.apply_block(&block).await {
                        warn!(
                            "Sync: failed to replace tip at slot {}: {} — stopping",
                            slot, e
                        );
                        break;
                    }
                    applied += 1;
                }
                continue;
            }
            if slot <= tip {
                continue; // already have it
            }

            if slot != tip + 1 {
                warn!(
                    "Sync: block at slot {} not contiguous with tip {} — stopping",
                    slot, tip
                );
                break;
            }
            let tip_hash = self.current_tip_hash()?;
            match self.checkpoints.check_synced(
                slot,
                &block.hash(),
                &block.header.parent_hash,
                &tip_hash,
            ) {
                node::checkpoints::Verdict::Ok => {}
                node::checkpoints::Verdict::WrongBlock { height } => {
                    warn!(
                        "Sync: {} served a block at checkpoint height {} that is not the trusted one — dropping it",
                        peer, height
                    );
                    let _ = self
                        .network_cmd_sender
                        .send(NetworkCommand::DisconnectPeer(peer))
                        .await;
                    self.syncing = false;
                    self.sync_requested = true;
                    return Ok(());
                }
                node::checkpoints::Verdict::LocalFork { height } => {
                    self.fatal_error = Some(format!(
                        "the trusted checkpoint block at height {} does not extend our chain: \
                         the stored chain below it is a fork. Wipe the data directory and resync.",
                        height
                    ));
                    // The main loop stops the node on `fatal_error`.
                    self.syncing = false;
                    return Ok(());
                }
            }
            if block.header.parent_hash != tip_hash {
                warn!(
                    "Sync: block at slot {} has mismatched parent — stopping",
                    slot
                );
                break;
            }

            if let Err(e) = self.apply_block(&block).await {
                warn!(
                    "Sync: failed to apply block at slot {}: {} — stopping",
                    slot, e
                );
                break;
            }
            applied += 1;
            advanced += 1;
        }

        if applied == 0 {
            warn!("Sync: no blocks applied from {}", peer);
            self.syncing = false;
            // Leave last_sync_attempt_at untouched so the next sync tick retries
            // promptly (possibly against a different peer).
            return Ok(());
        }

        let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
        debug!(
            "Sync: applied {} blocks (advanced {}) — tip now {}",
            applied, advanced, tip
        );

        // If the peer sent fewer blocks than the batch size, we've reached the
        // end of its chain. Reset consensus to the synced tip and resume.
        if total_received < SYNC_BATCH_SIZE as usize && advanced > 0 {
            // A chain that ends before the highest trusted checkpoint is not
            // the canonical one (or the peer is behind): keep syncing from
            // someone else instead of voting on it.
            if let Some(cp) = self.checkpoints.highest().filter(|cp| tip < *cp) {
                warn!(
                    "Sync: {}'s chain ends at {}, below the trusted checkpoint {} — trying another peer",
                    peer, tip, cp
                );
                let _ = self
                    .network_cmd_sender
                    .send(NetworkCommand::DisconnectPeer(peer))
                    .await;
                self.syncing = false;
                self.sync_requested = true;
                return Ok(());
            }
            self.finish_sync(pending_events).await?;
            return Ok(());
        }

        // Fetch the next contiguous batch from the same peer.
        let start = if tip == 0 { 0 } else { tip + 1 };
        self.last_sync_attempt_at = Instant::now();
        self.sync_peer = Some(peer);
        self.network_cmd_sender
            .send(NetworkCommand::RequestBlock {
                peer,
                start_height: start,
                limit: SYNC_BATCH_SIZE,
            })
            .await?;
        Ok(())
    }

    /// Stop syncing and re-align the BFT engine with the (now caught-up) chain
    /// tip so the node resumes producing/voting on the canonical chain.
    async fn finish_sync(
        &mut self,
        pending_events: &mut Vec<BftEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.syncing = false;
        self.last_sync_attempt_at = Instant::now();

        // Blocks applied by sync may have changed the validator set; refresh
        // the engine and the gossip filter before resuming consensus.
        if let Err(e) = self.sync_validator_set().await {
            warn!("Validator set sync after block sync failed: {}", e);
        }

        let tip = self.chain_store.get_latest_height()?.unwrap_or(0);
        if tip == 0 {
            return Ok(());
        }

        // BFT height h finalizes block slot h-1, so a chain tip of `tip`
        // corresponds to resuming consensus at height tip+2.
        let bft_height = tip + 2;
        let tip_seed = latest_block(&self.chain_store)?.header.schedule_seed();
        let events = {
            let mut engine = self.bft_engine.lock().await;
            engine.set_schedule_seed(tip_seed);
            engine.reset_to_height(bft_height)
        };
        {
            let mut producer = self.block_producer.lock().await;
            producer.set_current_slot(tip + 1);
        }
        info!(
            "🔄 Chain re-synced to height {} — BFT resumed at height {}",
            tip, bft_height
        );
        pending_events.extend(events);
        Ok(())
    }

    /// Get current validator list
    /// The validator set that certified our tip block (recorded when it was
    /// applied), against which the next block's last commit is checked.
    fn parent_cert_set(&self) -> Result<Vec<ValidatorInfo>, Box<dyn std::error::Error>> {
        match self
            .staged
            .get(storage::ColumnFamily::State, CERT_SET_KEY)?
        {
            Some(bytes) => Ok(serde_json::from_slice(&bytes)?),
            None => Ok(Vec::new()), // tip is genesis: no last commit to check
        }
    }

    async fn get_validator_list(&self) -> Result<Vec<ValidatorInfo>, Box<dyn std::error::Error>> {
        node::governance_store::load_consensus_validators(&self.state_trie)
            .await
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })
    }

    /// Reload BFT + finality validator sets from the state trie when changed.
    async fn sync_validator_set(&self) -> Result<(), Box<dyn std::error::Error>> {
        let validators =
            node::governance_store::load_consensus_validators(&self.state_trie).await?;
        if validators.is_empty() {
            return Ok(());
        }
        // Gossip relays consensus messages only from these keys, and
        // proposals only from the scheduled proposer (same set and stakes as
        // the engine, so both compute the same schedule).
        let keyed: Vec<(Vec<u8>, u128)> = validators
            .iter()
            .filter(|v| !v.slashed)
            .map(|v| (v.public_key.clone(), v.stake))
            .collect();
        self.network_cmd_sender
            .send(NetworkCommand::SetValidatorSet(keyed))
            .await?;
        let tip = latest_block(&self.chain_store)?;
        self.network_cmd_sender
            .send(NetworkCommand::SetChainTip {
                hash: tip.hash(),
                seed: tip.header.schedule_seed(),
            })
            .await?;
        let mut engine = self.bft_engine.lock().await;
        let mut incoming: Vec<(Vec<u8>, u128)> = validators
            .iter()
            .filter(|v| !v.slashed)
            .map(|v| (v.public_key.clone(), v.stake))
            .collect();
        incoming.sort();
        // Compare keys and stakes, not just the count: a swapped validator or a
        // stake change alters what counts as a quorum.
        if engine.validator_set() != incoming {
            let count = incoming.len();
            engine.update_validator_set(validators.clone());
            drop(engine);
            self.finality_gadget
                .lock()
                .await
                .update_validator_set(validators);
            info!("🔄 BFT validator set hot-reloaded ({} validators)", count);
        }
        Ok(())
    }

    /// Periodically refresh live metrics (peers, mempool, consensus round, network bytes)
    async fn update_live_metrics(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        // Mempool size
        self.metrics.update_mempool_size(self.tx_pool.size());

        // Consensus round
        let round = self.bft_engine.lock().await.round;
        self.metrics.update_consensus_round(round);

        // Validator set (count + total stake)
        let validators = self.get_validator_list().await?;
        let stake_total = validators
            .iter()
            .map(|v| v.stake)
            .fold(0u128, |acc, s| acc.saturating_add(s));
        self.metrics
            .update_validator_set(validators.len(), stake_total);

        // Network stats (peer count, connection count, gossip bytes)
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        self.network_cmd_sender
            .send(NetworkCommand::GetStats(reply_tx))
            .await?;
        if let Ok(stats) = reply_rx.await {
            self.metrics.update_peer_count(stats.peer_count);
            self.metrics.update_network_bytes_rx(stats.bytes_rx);
            self.metrics.update_network_bytes_tx(stats.bytes_tx);
        }
        Ok(())
    }

    /// Put double-sign evidence on chain as a staking transaction signed by
    /// this validator, so every node slashes the equivocator (a local record
    /// alone changes nothing).
    async fn submit_evidence(
        &self,
        action: serde_json::Value,
        offender: &[u8],
        height: u64,
    ) -> Result<(), Box<dyn std::error::Error>> {
        self.submit_own_tx(&self.evidence_key, action).await?;
        warn!(
            "⚔️ Submitted equivocation evidence against {} at height {}",
            hex::encode(&offender[..offender.len().min(8)]),
            height
        );
        Ok(())
    }

    /// Sign `action` as a transaction from `key` (next free nonce) and
    /// submit it to our pool and the network.
    async fn submit_own_tx(
        &self,
        key: &common::crypto::SigningKey,
        action: serde_json::Value,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let address = common::crypto::derive_address_from_public_key(&key.public_key());
        let (_, onchain) = node::accounts::load(&self.chain_store, &address);
        let pending = self
            .tx_pool
            .mempool_snapshot(100_000)
            .iter()
            .filter(|t| t.sender == address && t.nonce >= onchain)
            .count() as u64;
        let payload = serde_json::to_vec(&action)?;
        let mut tx = common::types::Transaction {
            sender: address,
            nonce: onchain + pending,
            public_key: Vec::new(),
            payload: payload.clone(),
            signature: vec![],
            // Every tx pays intrinsic gas for its payload.
            gas_limit: common::types::intrinsic_gas(&payload),
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            chain_id: Some(self.chain_id),
            to: None,
            value: 0,
        };
        // Once the key is registered on-chain, leave it out (smaller tx).
        if node::accounts::public_key(&self.chain_store, &address).is_some() {
            tx.sign_without_key(key);
        } else {
            tx.sign_with(key);
        }
        self.tx_pool.add_transaction(tx.clone())?;
        self.network_cmd_sender
            .send(NetworkCommand::BroadcastTransaction(tx))
            .await?;
        Ok(())
    }

    /// Replace our nearly used-up seed chain with the next generation
    /// (`seed_state::rotate`). With a local key the node submits the
    /// `rotate_seed_commitment` transaction itself, once per generation;
    /// with a remote signer it tells the operator how to.
    async fn rotate_seed_chain(&self, state: &node::seed_state::RevealState) {
        let generation = state.generation + 1;
        let Some(key) = self.local_validator_key.clone() else {
            if state.remaining.is_multiple_of(1_000) || state.remaining < 1_000 {
                warn!(
                    "🎲 {} seed reveals left. Run `node key-info --key <validator key> --generation {}` \
                     and submit {{\"action\":\"rotate_seed_commitment\",\"seed_commitment\":…,\"seed_chain_length\":…}} from the validator key",
                    state.remaining, generation
                );
            }
            return;
        };
        {
            let mut submitted = self.seed_rotation_submitted.lock().await;
            if *submitted >= generation {
                return;
            }
            *submitted = generation;
        }
        let seed = *key.seed();
        let length = common::seed_reveal::DEFAULT_CHAIN_LEN;
        let anchor = match tokio::task::spawn_blocking(move || {
            common::seed_reveal::RevealChain::for_generation(&seed, generation, length).anchor()
        })
        .await
        {
            Ok(anchor) => anchor,
            Err(e) => {
                warn!("Cannot build the next seed chain: {}", e);
                *self.seed_rotation_submitted.lock().await = generation - 1;
                return;
            }
        };
        let action = serde_json::json!({
            "action": "rotate_seed_commitment",
            "seed_commitment": hex::encode(anchor),
            "seed_chain_length": length,
        });
        match self.submit_own_tx(&key, action).await {
            Ok(()) => info!(
                "🎲 {} seed reveals left: submitted rotation to generation {}",
                state.remaining, generation
            ),
            Err(e) => {
                warn!("Cannot submit the seed chain rotation: {}", e);
                *self.seed_rotation_submitted.lock().await = generation - 1;
            }
        }
    }

    /// Persist BFT safety state (`node::bft_persist`) before a vote or
    /// proposal leaves the node.
    async fn persist_bft_state(&self) -> Result<(), Box<dyn std::error::Error>> {
        let safety = self.bft_engine.lock().await.safety_state();
        let store = node::bft_persist::BftStateStore::new(self.bft_state_path.clone());
        tokio::task::spawn_blocking(move || store.save(&safety)).await??;
        Ok(())
    }

    /// Graceful shutdown
    async fn shutdown(&self) -> Result<(), Box<dyn std::error::Error>> {
        info!("Saving node state...");
        self.persist_bft_state().await?;
        self.network_cmd_sender
            .send(NetworkCommand::SavePeers)
            .await?;
        info!(
            "Node shutdown complete. Processed {} blocks at {:.2} blocks/sec",
            self.stats.blocks_processed,
            self.stats.get_throughput()
        );
        Ok(())
    }
}

// ============================================================================
// Helper Functions
// ============================================================================

use warp::Filter;

/// The latest committed block (the local genesis placeholder on a new chain).
/// Node-local (outside the state root) record of the validator set that
/// certified the tip block.
use node::state_sync::CERT_SET_KEY;

fn latest_block(chain_store: &ChainStore) -> Result<Block, Box<dyn std::error::Error>> {
    match chain_store.get_latest_height()? {
        Some(height) => {
            let data = chain_store
                .get_block_by_height(height)?
                .ok_or_else(|| format!("Block not found at height {}", height))?;
            Ok(storage::decode_block(&data)?)
        }
        None => Ok(Block::genesis()),
    }
}

/// Load or generate validator key
fn load_or_generate_key(key_path: &PathBuf) -> Result<SigningKey, Box<dyn std::error::Error>> {
    if key_path.exists() {
        let content = fs::read_to_string(key_path)?;
        let key_json: serde_json::Value = serde_json::from_str(&content)?;
        let secret_hex = key_json["secret_key"]
            .as_str()
            .ok_or("Missing secret_key")?;
        let secret_bytes = hex::decode(secret_hex.trim())?;
        let secret_array: [u8; 32] = secret_bytes.as_slice().try_into()?;
        Ok(SigningKey::from_bytes(&secret_array)?)
    } else {
        let signing_key = SigningKey::generate();

        if let Some(parent) = key_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let key_data = serde_json::json!({
            "secret_key": hex::encode(signing_key.to_bytes()),
            "public_key": hex::encode(signing_key.public_key()),
            "key_type": common::crypto::SCHEME,
        });
        fs::write(key_path, serde_json::to_string_pretty(&key_data)?)?;
        Ok(signing_key)
    }
}

/// Run faucet service
async fn run_faucet() -> Result<(), Box<dyn std::error::Error>> {
    info!("💧 Starting Faucet Service...");

    let drip_amount = env::var("DRIP_AMOUNT")
        .unwrap_or_else(|_| "1000000000000000000000".to_string())
        .parse::<u128>()?;
    let cooldown = env::var("COOLDOWN_SECONDS")
        .unwrap_or_else(|_| "86400".to_string())
        .parse::<u64>()?;

    let config = node::faucet::FaucetConfig {
        drip_amount,
        cooldown_seconds: cooldown,
        max_requests_per_address: 10,
    };
    let faucet = Arc::new(Mutex::new(node::faucet::Faucet::new(config)));

    let route = {
        let faucet = faucet.clone();
        warp::path("faucet")
            .and(warp::post())
            .and(warp::body::json())
            .and_then(move |req: serde_json::Value| {
                let faucet = faucet.clone();
                async move {
                    let address = match req.get("address").and_then(|v| v.as_str()) {
                        Some(addr) => addr,
                        None => {
                            return Ok::<warp::reply::Json, warp::Rejection>(warp::reply::json(
                                &serde_json::json!({ "error": "Missing address" }),
                            ))
                        }
                    };

                    let addr_bytes =
                        match hex::decode(address.strip_prefix("0x").unwrap_or(address)) {
                            Ok(bytes) => bytes,
                            Err(_) => {
                                return Ok::<warp::reply::Json, warp::Rejection>(warp::reply::json(
                                    &serde_json::json!({ "error": "Invalid hex" }),
                                ))
                            }
                        };

                    let addr_array: [u8; 20] = match addr_bytes.try_into() {
                        Ok(arr) => arr,
                        Err(_) => {
                            return Ok::<warp::reply::Json, warp::Rejection>(warp::reply::json(
                                &serde_json::json!({ "error": "Invalid address length" }),
                            ))
                        }
                    };

                    let mut faucet_guard = faucet.lock().await;
                    match faucet_guard.request_tokens(addr_array) {
                        Ok(amount) => {
                            info!("💸 Dripped {} tokens to {}", amount, address);
                            Ok::<warp::reply::Json, warp::Rejection>(warp::reply::json(
                                &serde_json::json!({
                                    "status": "success",
                                    "amount": amount.to_string()
                                }),
                            ))
                        }
                        Err(e) => Ok::<warp::reply::Json, warp::Rejection>(warp::reply::json(
                            &serde_json::json!({ "error": e }),
                        )),
                    }
                }
            })
    };

    let faucet_port = env::var("FAUCET_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(3006);
    info!(
        "🌊 Faucet listening on http://0.0.0.0:{}/faucet",
        faucet_port
    );
    warp::serve(route).run(([0, 0, 0, 0], faucet_port)).await;

    Ok(())
}

// ============================================================================
// Main Entry Point
// ============================================================================

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Initialize logging
    // RUST_LOG selects levels per target (e.g. `info,network=debug`).
    // NODE_LOG_FORMAT=json emits one JSON object per line with the current
    // span and its fields (height, txs, round...), for log pipelines.
    let filter = || {
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"))
    };
    use tracing_subscriber::prelude::*;
    let fmt_layer =
        if std::env::var("NODE_LOG_FORMAT").is_ok_and(|f| f.eq_ignore_ascii_case("json")) {
            tracing_subscriber::fmt::layer()
                .json()
                .with_current_span(true)
                .with_span_list(true)
                .with_target(true)
                .boxed()
        } else {
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_thread_ids(true)
                .boxed()
        };
    let registry = tracing_subscriber::registry()
        .with(filter())
        .with(fmt_layer);
    // OTEL_EXPORTER_OTLP_ENDPOINT exports spans (build with `--features otlp`).
    #[cfg(feature = "otlp")]
    registry.with(otlp::layer()?).init();
    #[cfg(not(feature = "otlp"))]
    registry.init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Start { config, genesis } => {
            let mut node = Node::new(config, genesis).await?;
            node.run().await?;
        }

        Commands::KeyGen { output } => {
            info!("🔑 Generating new validator keypair...");
            let signing_key = SigningKey::generate();
            let public_key = signing_key.public_key();

            let key_data = serde_json::json!({
                "secret_key": hex::encode(signing_key.to_bytes()),
                "public_key": hex::encode(&public_key),
                "key_type": common::crypto::SCHEME,
            });

            fs::write(&output, serde_json::to_string_pretty(&key_data)?)?;
            info!("✅ Keypair saved to {:?}", output);
            println!("Public Key: {}", hex::encode(&public_key));
            println!(
                "Run `node key-info --key {}` for its genesis entry (seed commitment).",
                output.display()
            );
        }

        Commands::KeyInfo {
            key,
            chain_length,
            generation,
        } => {
            let text = fs::read_to_string(&key)?;
            let json: serde_json::Value = serde_json::from_str(&text)?;
            let secret = json["secret_key"]
                .as_str()
                .ok_or("key file has no secret_key")?;
            let signing_key = SigningKey::from_bytes(&hex::decode(secret.trim())?)
                .map_err(|e| format!("bad key: {}", e))?;
            let public_key = signing_key.public_key();
            let chain = common::seed_reveal::RevealChain::for_generation(
                signing_key.seed(),
                generation,
                chain_length,
            );
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "address": format!(
                        "0x{}",
                        hex::encode(common::crypto::derive_address_from_public_key(&public_key))
                    ),
                    "public_key": hex::encode(&public_key),
                    "seed_commitment": hex::encode(chain.anchor()),
                    "seed_chain_length": chain_length,
                    "generation": generation,
                }))?
            );
        }

        Commands::SubmitTx { payload, rpc_url } => {
            let client = reqwest::Client::new();
            let url = format!("{}/submit_tx", rpc_url);

            let response = client
                .post(&url)
                .json(&serde_json::json!({ "payload": payload }))
                .send()
                .await?;

            if response.status().is_success() {
                let result: serde_json::Value = response.json().await?;
                println!(
                    "✅ Transaction submitted: {}",
                    serde_json::to_string_pretty(&result)?
                );
            } else {
                println!("❌ Submission failed: {}", response.status());
            }
        }

        Commands::QueryBalance { address, rpc_url } => {
            let url = format!("{}/balance/{}", rpc_url, address);
            let response = reqwest::get(&url).await?;

            if response.status().is_success() {
                let balance: serde_json::Value = response.json().await?;
                println!("Balance: {}", serde_json::to_string_pretty(&balance)?);
            } else {
                println!("❌ Query failed: {}", response.status());
            }
        }

        Commands::GetBlock { height, rpc_url } => {
            let url = format!("{}/block/{}", rpc_url, height);
            let response = reqwest::get(&url).await?;

            if response.status().is_success() {
                let block: serde_json::Value = response.json().await?;
                println!("Block: {}", serde_json::to_string_pretty(&block)?);
            } else {
                println!("❌ Query failed: {}", response.status());
            }
        }

        Commands::ConnectPeer { multiaddr, rpc_url } => {
            let client = reqwest::Client::new();
            let url = format!("{}/connect_peer", rpc_url);

            let response = client
                .post(&url)
                .json(&serde_json::json!({ "multiaddr": multiaddr }))
                .send()
                .await?;

            if response.status().is_success() {
                let result: serde_json::Value = response.json().await?;
                println!("✅ Connected: {}", serde_json::to_string_pretty(&result)?);
            } else {
                println!("❌ Connection failed: {}", response.status());
            }
        }

        Commands::Faucet => {
            run_faucet().await?;
        }

        Commands::Status { rpc_url } => {
            let response = reqwest::get(&format!("{}/status", rpc_url)).await?;
            let status: serde_json::Value = response.json().await?;
            println!("Node Status: {}", serde_json::to_string_pretty(&status)?);
        }
    }

    Ok(())
}

/// Extract the port from an API address like "0.0.0.0:8545".
/// Returns None if the address has no usable port.
fn api_port_from_address(address: &str) -> Option<u16> {
    let addr = address.trim();
    let port_str = if addr.starts_with('[') {
        // IPv6 like [::1]:8545
        let end = addr.rfind(':')?;
        &addr[end + 1..]
    } else {
        match addr.rfind(':') {
            Some(idx) => &addr[idx + 1..],
            None => addr,
        }
    };
    port_str.trim().parse::<u16>().ok()
}
