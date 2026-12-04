//! # Node Configuration Module
//!
//! This module defines all configuration structures for the blockchain node.
//! Configuration is loaded from TOML files and supports environment variable
//! overrides for sensitive values (like private keys).
//!
//! ## Configuration Priority (highest to lowest)
//! 1. Environment variables (e.g., `NODE_RPC_PORT=8545`)
//! 2. Configuration file values
//! 3. Default values

use serde::{Deserialize, Serialize};
use std::env;
use std::path::Path;

/// Main node configuration structure
///
/// Contains all configuration sections for running a blockchain node.
/// Supports loading from TOML files with environment variable overrides.
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct NodeConfig {
    /// Network configuration (P2P, RPC, bootstrap)
    pub network: NetworkConfig,

    /// Consensus parameters (block time, validator limits)
    #[serde(default)]
    pub consensus: ConsensusConfig,

    /// Validator-specific configuration
    #[serde(default)]
    pub validator: ValidatorConfig,

    /// Storage paths and settings
    pub storage: StorageConfig,

    /// API server configuration
    #[serde(default)]
    pub api: ApiConfig,

    /// Metrics and monitoring configuration
    #[serde(default)]
    pub metrics: MetricsConfig,

    /// Logging configuration
    #[serde(default)]
    pub logging: LoggingConfig,

    /// Security configuration (rate limits, max sizes)
    #[serde(default)]
    pub security: SecurityConfig,

    /// Snapshots: serving them, and starting a new node from one.
    #[serde(default)]
    pub state_sync: StateSyncConfig,
}

/// State sync (see `node::state_sync`).
#[derive(Debug, Deserialize, Serialize, Clone, Default)]
pub struct StateSyncConfig {
    /// Start an empty node from a snapshot instead of replaying from
    /// genesis. Needs `rpc_servers` and a trusted checkpoint newer than the
    /// snapshot. Env: `NODE_STATE_SYNC_ENABLED`.
    #[serde(default)]
    pub enabled: bool,

    /// RPC base URLs to download snapshots from (untrusted; every snapshot
    /// is checked). Env: `NODE_STATE_SYNC_RPC_SERVERS` (comma-separated).
    #[serde(default)]
    pub rpc_servers: Vec<String>,

    /// Write a snapshot every this many blocks and serve it on the RPC
    /// (0 = off). Snapshots are taken on the consensus loop: on a large
    /// state, enable it on RPC / seed nodes rather than validators.
    /// Env: `NODE_STATE_SYNC_SNAPSHOT_INTERVAL`.
    #[serde(default)]
    pub snapshot_interval: u64,
}

impl NetworkConfig {
    /// The numeric chain ID: `numeric_chain_id`, else `chain_id` parsed as a
    /// number. There is no default; a node must not guess its chain.
    pub fn resolve_chain_id(&self) -> Result<u64, String> {
        if let Some(id) = self.numeric_chain_id {
            return Ok(id);
        }
        self.chain_id.trim().parse::<u64>().map_err(|_| {
            format!(
                "network.chain_id \"{}\" is not numeric and network.numeric_chain_id is not \
                 set. Set numeric_chain_id to this network's unique chain ID.",
                self.chain_id
            )
        })
    }
}

/// Network-layer configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct NetworkConfig {
    /// Chain identifier (prevents cross-chain replay attacks)
    pub chain_id: String,

    /// Numeric chain ID signed into every transaction, consensus vote and
    /// proposal, and returned by the EVM `CHAINID` opcode. Required unless
    /// `chain_id` itself is a number: a non-numeric `chain_id` used to fall
    /// back to 1 silently, so every network shared one ID and signatures
    /// replayed between them. Each network must use its own value.
    #[serde(default)]
    pub numeric_chain_id: Option<u64>,

    /// P2P listening port (default: 9000)
    #[serde(default = "default_p2p_port")]
    pub p2p_port: u16,

    /// RPC listening port (default: 9933)
    #[serde(default = "default_rpc_port")]
    pub rpc_port: u16,

    /// WebSocket listening port (default: 9944)
    #[serde(default = "default_ws_port")]
    pub ws_port: u16,

    /// Also accept P2P connections over WebSocket (`/tcp/N/ws`) on this
    /// port. For hosts that only expose HTTP(S) publicly, such as a Render
    /// web service: peers then dial `/dns4/<host>/tcp/443/wss`.
    /// Env: `NODE_NETWORK_P2P_WS_PORT`.
    #[serde(default)]
    pub p2p_ws_port: Option<u16>,

    /// Bootstrap nodes (multiaddresses for initial peer discovery)
    #[serde(default)]
    pub bootstrap_nodes: Vec<String>,

    /// Maximum number of peers to maintain (default: 50)
    #[serde(default = "default_max_peers")]
    pub max_peers: usize,

    /// Peer connection timeout in seconds (default: 10)
    #[serde(default = "default_peer_timeout_secs")]
    pub peer_timeout_secs: u64,

    /// Trusted `(height, block hash)` checkpoints (weak subjectivity, see
    /// `node::checkpoints`). Take them from a source you trust, newer than
    /// the unbonding period. Env: `NODE_NETWORK_TRUSTED_CHECKPOINTS =
    /// "height:0xhash,height:0xhash"` (replaces the file's list).
    #[serde(default)]
    pub trusted_checkpoints: Vec<TrustedCheckpoint>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub struct TrustedCheckpoint {
    pub height: u64,
    /// 0x-hex block hash.
    pub hash: String,
}

impl NetworkConfig {
    /// The parsed checkpoints.
    pub fn checkpoints(&self) -> Result<node::checkpoints::Checkpoints, String> {
        node::checkpoints::Checkpoints::parse(
            self.trusted_checkpoints
                .iter()
                .map(|c| (c.height, c.hash.as_str())),
        )
    }
}

/// Consensus configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ConsensusConfig {
    /// Target block time in milliseconds (default: 3000)
    #[serde(default = "default_block_time_ms")]
    pub block_time_ms: u64,

    /// Maximum number of validators in the active set
    #[serde(default = "default_max_validators")]
    pub max_validators: usize,

    /// Minimum stake required to become a validator (default: 1000)
    #[serde(default = "default_min_validator_stake")]
    pub min_validator_stake: u64,

    /// Number of blocks between epoch changes (validator set updates)
    #[serde(default = "default_epoch_length")]
    pub epoch_length: u64,

    /// Maximum number of rounds before an unresponsive validator is slashed
    #[serde(default = "default_max_rounds_per_height")]
    pub max_rounds_per_height: u64,
}

/// Validator-specific configuration
#[derive(Debug, Default, Deserialize, Serialize, Clone)]
pub struct ValidatorConfig {
    /// Whether this node participates as a validator
    #[serde(default)]
    pub enabled: bool,

    /// Validator commission rate (e.g., "0.05" for 5%)
    #[serde(default)]
    pub commission_rate: Option<String>,

    /// Path to validator key file (overrides data_dir)
    #[serde(default)]
    pub key_file: Option<String>,

    /// Remote signer (`nebula-signer`) holding the validator key, as
    /// `host:port`. When set, the node has no validator key of its own.
    /// Env: `NODE_VALIDATOR_REMOTE_SIGNER`.
    #[serde(default)]
    pub remote_signer: Option<String>,

    /// 32-byte hex key authenticating requests to the remote signer (the
    /// signer's `--auth-key`). Env: `NODE_VALIDATOR_REMOTE_SIGNER_AUTH_KEY`.
    #[serde(default)]
    pub remote_signer_auth_key: Option<String>,
}

/// Storage configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct StorageConfig {
    /// Base directory for all blockchain data
    pub data_dir: String,

    /// Maximum database cache size in MB (default: 512)
    #[serde(default = "default_db_cache_mb")]
    pub db_cache_mb: usize,

    /// Enable database compression (default: true)
    #[serde(default = "default_true")]
    pub db_compression: bool,

    /// Pruning mode: "archive" (keep all), "full" (keep recent), "minimal" (keep state only)
    #[serde(default = "default_pruning_mode")]
    pub pruning_mode: String,

    /// Blocks to retain below finalized height in `full` / `minimal` modes.
    #[serde(default = "default_blocks_to_keep")]
    pub blocks_to_keep: u64,

    /// Run a prune pass every N finalized blocks.
    #[serde(default = "default_prune_every_n_blocks")]
    pub prune_every_n_blocks: u64,
}

/// API server configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct ApiConfig {
    /// Enable API server (default: true)
    #[serde(default = "default_true")]
    pub enabled: bool,

    /// API listen address (default: "127.0.0.1")
    #[serde(default = "default_api_address")]
    pub address: String,

    /// CORS allowed origins for web clients
    #[serde(default)]
    pub cors_origins: Vec<String>,

    /// API rate limit (requests per minute, default: 1000)
    #[serde(default = "default_rate_limit")]
    pub rate_limit: u32,

    /// Expose dev-only RPC routes that write state outside consensus (faucet,
    /// validator registration, delegation, bridge relayer, runtime upgrades).
    /// Local devnets only — never enable on a shared network. Default: false.
    #[serde(default)]
    pub dev_mode: bool,

    /// Bearer token for admin routes in dev mode. Unset means admin routes are
    /// open to anyone who can reach the RPC port (a warning is logged).
    #[serde(default)]
    pub admin_token: Option<String>,

    /// Hex Ed25519 seed of a genesis-funded account. In dev mode the faucet,
    /// bridge mint and WASM deploy routes submit transactions signed by it.
    #[serde(default)]
    pub dev_funding_key: Option<String>,
}

/// Metrics configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct MetricsConfig {
    /// Enable Prometheus metrics endpoint (default: false)
    #[serde(default)]
    pub enabled: bool,

    /// Metrics listen address (default: "127.0.0.1:9090")
    #[serde(default = "default_metrics_address")]
    pub address: String,
}

/// Logging configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct LoggingConfig {
    /// Log level: "trace", "debug", "info", "warn", "error"
    #[serde(default = "default_log_level")]
    pub level: String,

    /// Log format: "json" or "pretty" (default: "pretty")
    #[serde(default = "default_log_format")]
    pub format: String,

    /// Log file path (if empty, logs to stdout)
    #[serde(default)]
    pub file_path: String,
}

impl Default for ConsensusConfig {
    fn default() -> Self {
        Self {
            block_time_ms: default_block_time_ms(),
            max_validators: default_max_validators(),
            min_validator_stake: default_min_validator_stake(),
            epoch_length: default_epoch_length(),
            max_rounds_per_height: default_max_rounds_per_height(),
        }
    }
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            enabled: default_true(),
            address: default_api_address(),
            cors_origins: Vec::new(),
            rate_limit: default_rate_limit(),
            dev_mode: false,
            admin_token: None,
            dev_funding_key: None,
        }
    }
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            address: default_metrics_address(),
        }
    }
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            format: default_log_format(),
            file_path: String::new(),
        }
    }
}

/// Security configuration
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct SecurityConfig {
    /// Maximum transaction size in bytes (default: 1MB)
    #[serde(default = "default_max_tx_size_bytes")]
    pub max_tx_size_bytes: usize,

    /// Maximum block size in bytes (default: 10MB)
    #[serde(default = "default_max_block_size_bytes")]
    pub max_block_size_bytes: usize,

    /// Maximum transactions per block (default: 5000)
    #[serde(default = "default_max_tx_per_block")]
    pub max_tx_per_block: usize,

    /// Enable DOS protection (rate limiting per peer)
    #[serde(default = "default_true")]
    pub dos_protection_enabled: bool,

    /// Maximum gas per block (default: 30 million)
    #[serde(default = "default_max_gas_per_block")]
    pub max_gas_per_block: u64,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            max_tx_size_bytes: default_max_tx_size_bytes(),
            max_block_size_bytes: default_max_block_size_bytes(),
            max_tx_per_block: default_max_tx_per_block(),
            dos_protection_enabled: default_true(),
            max_gas_per_block: default_max_gas_per_block(),
        }
    }
}

// ============================================================================
// Default Value Functions
// ============================================================================

fn default_p2p_port() -> u16 {
    9000
}
fn default_rpc_port() -> u16 {
    9933
}
fn default_ws_port() -> u16 {
    9944
}
fn default_max_peers() -> usize {
    50
}
fn default_peer_timeout_secs() -> u64 {
    10
}
fn default_block_time_ms() -> u64 {
    3000
}
fn default_max_validators() -> usize {
    100
}
fn default_min_validator_stake() -> u64 {
    1000
}
fn default_epoch_length() -> u64 {
    100
}
fn default_max_rounds_per_height() -> u64 {
    1000
}
fn default_db_cache_mb() -> usize {
    512
}
fn default_true() -> bool {
    true
}
fn default_pruning_mode() -> String {
    "full".to_string()
}
fn default_blocks_to_keep() -> u64 {
    10_000
}
fn default_prune_every_n_blocks() -> u64 {
    100
}
fn default_api_address() -> String {
    "127.0.0.1".to_string()
}
fn default_rate_limit() -> u32 {
    1000
}
fn default_metrics_address() -> String {
    "127.0.0.1:9090".to_string()
}
fn default_log_level() -> String {
    "info".to_string()
}
fn default_log_format() -> String {
    "pretty".to_string()
}
fn default_max_tx_size_bytes() -> usize {
    1024 * 1024
} // 1 MB
fn default_max_block_size_bytes() -> usize {
    10 * 1024 * 1024
} // 10 MB
fn default_max_tx_per_block() -> usize {
    5000
}
fn default_max_gas_per_block() -> u64 {
    30_000_000
}

impl NodeConfig {
    /// Load configuration from a TOML file with environment variable overrides
    ///
    /// Environment variables take precedence over file values.
    /// Format: NODE_{SECTION}_{FIELD} (e.g., NODE_NETWORK_P2P_PORT=1234)
    ///
    /// # Example
    /// ```ignore
    /// let config = NodeConfig::load("config.toml")?;
    /// ```
    pub fn load(path: &Path) -> Result<Self, anyhow::Error> {
        let content = std::fs::read_to_string(path)?;
        let mut config: NodeConfig = toml::from_str(&content)?;

        // Apply environment variable overrides
        config.apply_env_overrides();

        // Validate configuration
        config.validate()?;

        Ok(config)
    }

    /// Apply environment variable overrides to configuration
    ///
    /// Environment variables use the pattern: NODE_{SECTION}_{FIELD}
    /// Example: NODE_NETWORK_P2P_PORT=1234 overrides network.p2p_port
    fn apply_env_overrides(&mut self) {
        if let Ok(val) = env::var("NODE_STATE_SYNC_ENABLED") {
            self.state_sync.enabled = matches!(val.trim(), "1" | "true" | "yes");
        }
        if let Ok(val) = env::var("NODE_STATE_SYNC_RPC_SERVERS") {
            self.state_sync.rpc_servers = val
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
        }
        if let Ok(val) = env::var("NODE_STATE_SYNC_SNAPSHOT_INTERVAL") {
            // A typo must not silently turn snapshots off.
            self.state_sync.snapshot_interval = val.trim().parse().unwrap_or(u64::MAX);
        }

        // Network overrides
        if let Ok(val) = env::var("NODE_NETWORK_P2P_PORT") {
            if let Ok(port) = val.parse() {
                self.network.p2p_port = port;
            }
        }

        if let Ok(val) = env::var("NODE_NETWORK_P2P_WS_PORT") {
            // A typo must not silently disable the public listener.
            self.network.p2p_ws_port = Some(val.parse().unwrap_or(0));
        }
        if let Ok(val) = env::var("NODE_NETWORK_RPC_PORT") {
            if let Ok(port) = val.parse() {
                self.network.rpc_port = port;
            }
        }

        if let Ok(val) = env::var("NODE_NETWORK_MAX_PEERS") {
            if let Ok(max) = val.parse() {
                self.network.max_peers = max;
            }
        }

        // Storage overrides
        if let Ok(val) = env::var("NODE_STORAGE_DATA_DIR") {
            self.storage.data_dir = val;
        }

        if let Ok(val) = env::var("NODE_STORAGE_DB_CACHE_MB") {
            if let Ok(cache) = val.parse() {
                self.storage.db_cache_mb = cache;
            }
        }

        // Logging overrides
        if let Ok(val) = env::var("NODE_LOGGING_LEVEL") {
            self.logging.level = val;
        }

        // API overrides
        if let Ok(val) = env::var("NODE_API_DEV_MODE") {
            self.api.dev_mode = val.parse().unwrap_or(false);
        }
        if let Ok(val) = env::var("NODE_API_ADMIN_TOKEN") {
            self.api.admin_token = Some(val).filter(|t| !t.is_empty());
        }
        if let Ok(val) = env::var("NODE_API_DEV_FUNDING_KEY") {
            self.api.dev_funding_key = Some(val).filter(|t| !t.is_empty());
        }

        // Validator overrides
        if let Ok(val) = env::var("NODE_VALIDATOR_ENABLED") {
            self.validator.enabled = val.parse().unwrap_or(false);
        }
        if let Ok(val) = env::var("NODE_VALIDATOR_REMOTE_SIGNER") {
            self.validator.remote_signer = Some(val).filter(|v| !v.is_empty());
        }
        if let Ok(val) = env::var("NODE_VALIDATOR_REMOTE_SIGNER_AUTH_KEY") {
            self.validator.remote_signer_auth_key = Some(val).filter(|v| !v.is_empty());
        }
        if let Ok(val) = env::var("NODE_NETWORK_TRUSTED_CHECKPOINTS") {
            match node::checkpoints::Checkpoints::parse_list(&val) {
                Ok(list) => {
                    self.network.trusted_checkpoints = list
                        .into_iter()
                        .map(|(height, hash)| TrustedCheckpoint { height, hash })
                        .collect();
                }
                // Keep it so `validate` refuses to start: silently ignoring
                // a mistyped checkpoint would disable the protection.
                Err(e) => {
                    self.network.trusted_checkpoints = vec![TrustedCheckpoint {
                        height: 0,
                        hash: format!("invalid NODE_NETWORK_TRUSTED_CHECKPOINTS: {}", e),
                    }]
                }
            }
        }
    }

    /// Validate configuration for consistency and safety
    fn validate(&self) -> Result<(), anyhow::Error> {
        if let Some(bad) = self
            .network
            .trusted_checkpoints
            .iter()
            .find(|c| c.hash.starts_with("invalid "))
        {
            anyhow::bail!("{}", bad.hash);
        }
        if let Err(e) = self.network.checkpoints() {
            anyhow::bail!("Invalid trusted checkpoint: {}", e);
        }
        // Validate ports are within valid range
        if self.network.p2p_port == 0 {
            anyhow::bail!("Invalid P2P port: {}", self.network.p2p_port);
        }

        if self.state_sync.enabled && self.state_sync.rpc_servers.is_empty() {
            anyhow::bail!("state_sync.enabled needs state_sync.rpc_servers");
        }
        if self.state_sync.snapshot_interval == u64::MAX {
            anyhow::bail!("Invalid NODE_STATE_SYNC_SNAPSHOT_INTERVAL");
        }
        if self.network.max_peers == 0 || self.network.max_peers > 10_000 {
            anyhow::bail!("network.max_peers must be between 1 and 10000");
        }
        if self.network.p2p_ws_port == Some(0) {
            anyhow::bail!("Invalid P2P WebSocket port (NODE_NETWORK_P2P_WS_PORT)");
        }
        if self.network.p2p_ws_port == Some(self.network.p2p_port) {
            anyhow::bail!("P2P TCP and WebSocket ports cannot be the same");
        }

        if self.network.rpc_port == 0 {
            anyhow::bail!("Invalid RPC port: {}", self.network.rpc_port);
        }

        // Ensure ports don't conflict
        if self.network.p2p_port == self.network.rpc_port {
            anyhow::bail!("P2P and RPC ports cannot be the same");
        }

        // Validate block time is reasonable
        if self.consensus.block_time_ms < 500 {
            anyhow::bail!("Block time cannot be less than 500ms");
        }

        // Validate storage directory exists or can be created
        let data_dir = Path::new(&self.storage.data_dir);
        if !data_dir.exists() {
            std::fs::create_dir_all(data_dir)?;
        }

        // Validate logging level
        match self.logging.level.as_str() {
            "trace" | "debug" | "info" | "warn" | "error" => {}
            _ => anyhow::bail!("Invalid log level: {}", self.logging.level),
        }

        Ok(())
    }

    /// Generate a default configuration for development/testing
    #[allow(dead_code)]
    pub fn default_for_development() -> Self {
        Self {
            network: NetworkConfig {
                chain_id: "dev-1".to_string(),
                numeric_chain_id: Some(1),
                p2p_port: 9000,
                rpc_port: 9933,
                ws_port: 9944,
                p2p_ws_port: None,
                bootstrap_nodes: vec![],
                max_peers: 50,
                peer_timeout_secs: 10,
                trusted_checkpoints: vec![],
            },
            consensus: ConsensusConfig {
                block_time_ms: 3000,
                max_validators: 100,
                min_validator_stake: 1000,
                epoch_length: 100,
                max_rounds_per_height: 1000,
            },
            validator: ValidatorConfig {
                enabled: true,
                commission_rate: Some("0.05".to_string()),
                key_file: None,
                remote_signer: None,
                remote_signer_auth_key: None,
            },
            storage: StorageConfig {
                data_dir: "./data".to_string(),
                db_cache_mb: 512,
                db_compression: true,
                pruning_mode: "full".to_string(),
                blocks_to_keep: 10_000,
                prune_every_n_blocks: 100,
            },
            api: ApiConfig {
                enabled: true,
                address: "127.0.0.1".to_string(),
                cors_origins: vec!["http://localhost:3000".to_string()],
                rate_limit: 1000,
                dev_mode: true,
                admin_token: None,
                dev_funding_key: None,
            },
            metrics: MetricsConfig {
                enabled: false,
                address: "127.0.0.1:9090".to_string(),
            },
            logging: LoggingConfig {
                level: "debug".to_string(),
                format: "pretty".to_string(),
                file_path: "".to_string(),
            },
            security: SecurityConfig {
                max_tx_size_bytes: 1024 * 1024,
                max_block_size_bytes: 10 * 1024 * 1024,
                max_tx_per_block: 5000,
                dos_protection_enabled: true,
                max_gas_per_block: 30_000_000,
            },
            state_sync: StateSyncConfig::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Serializes tests that read or write `NODE_*` env vars, which are process-wide.
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn test_config_load_and_validate() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let toml_content = r#"
            [network]
            chain_id = "test-1"
            p2p_port = 9001
            
            [storage]
            data_dir = "./test_data"
            
            [validator]
            enabled = true
        "#;

        std::fs::write(&config_path, toml_content).unwrap();

        let config = NodeConfig::load(&config_path).unwrap();
        assert_eq!(config.network.chain_id, "test-1");
        assert_eq!(config.network.p2p_port, 9001);
        assert!(config.validator.enabled);
    }

    #[test]
    fn test_env_override() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        env::set_var("NODE_NETWORK_P2P_PORT", "9999");

        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let toml_content = r#"
            [network]
            chain_id = "test-1"
            p2p_port = 9001
            
            [storage]
            data_dir = "./test_data"
        "#;

        std::fs::write(&config_path, toml_content).unwrap();

        let config = NodeConfig::load(&config_path).unwrap();

        // Environment variable should override file value
        assert_eq!(config.network.p2p_port, 9999);

        env::remove_var("NODE_NETWORK_P2P_PORT");
    }

    #[test]
    fn test_invalid_port_rejected() {
        let _env = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempdir().unwrap();
        let config_path = dir.path().join("config.toml");

        let toml_content = r#"
            [network]
            chain_id = "test-1"
            p2p_port = 0  # Invalid port
            
            [storage]
            data_dir = "./test_data"
        "#;

        std::fs::write(&config_path, toml_content).unwrap();

        let result = NodeConfig::load(&config_path);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("P2P port"));
    }

    #[test]
    fn chain_id_must_be_explicit() {
        let mut net = NodeConfig::default_for_development().network;
        net.numeric_chain_id = None;
        net.chain_id = "modular-testnet-1".into();
        assert!(net.resolve_chain_id().is_err(), "no silent fallback to 1");
        net.chain_id = "4242".into();
        assert_eq!(net.resolve_chain_id().unwrap(), 4242);
        net.numeric_chain_id = Some(7);
        assert_eq!(net.resolve_chain_id().unwrap(), 7);
    }
}
