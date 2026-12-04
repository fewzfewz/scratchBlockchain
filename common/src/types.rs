use ed25519_dalek::{Signature as Ed25519Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

// Type aliases for now, can be replaced with specific types later
pub type Hash = [u8; 32];
pub type Address = [u8; 20];
pub type Signature = Vec<u8>; // Changed from [u8; 64] to avoid serde limit
pub type PublicKey = [u8; 32];

/// Domain tags keep transaction and header hashes from ever colliding with each
/// other (or with any other signed message), and version the encodings.
/// V2: `value` is a u128 (16 little-endian bytes in the hash), was a u64.
pub const TX_DOMAIN: &[u8] = b"NEBULA_TX_V2";

/// Largest block, as encoded on the wire (JSON). Proposals and blocks are
/// gossiped whole, so this must stay below the gossip message limit; a block
/// over it would be dropped by every peer and its round could never finish.
pub const MAX_BLOCK_BYTES: usize = 1024 * 1024;
/// V2 adds `timestamp`.
pub const HEADER_DOMAIN: &[u8] = b"NEBULA_HEADER_V3";

/// Domain of the proposer-schedule seed (`Header::schedule_seed`) and of the
/// VRF input (`seed_alpha`).
pub const SEED_DOMAIN: &[u8] = b"NEBULA_SEED_V1";

/// VRF input for the block at `slot` built on a parent whose schedule seed is
/// `parent_seed`. Bound to the chain ID, like every consensus signature.
pub fn seed_alpha(parent_seed: &Hash, slot: u64) -> Vec<u8> {
    let mut alpha = Vec::with_capacity(SEED_DOMAIN.len() + 48);
    alpha.extend_from_slice(SEED_DOMAIN);
    alpha.extend_from_slice(&crate::consensus_types::consensus_chain_id().to_le_bytes());
    alpha.extend_from_slice(parent_seed);
    alpha.extend_from_slice(&slot.to_le_bytes());
    alpha
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Header {
    pub parent_hash: Hash,
    pub state_root: Hash,
    pub extrinsics_root: Hash,
    pub slot: u64,
    pub epoch: u64,
    pub validator_set_id: u64,
    pub signature: Signature,
    pub gas_used: u64, // Total gas used in block
    pub base_fee: u64, // Base fee per gas (EIP-1559)
    /// Block time, UNIX seconds, chosen by the proposer. Never below the
    /// parent's and at most `MAX_FUTURE_DRIFT_SECS` ahead of a validator's
    /// clock (`validate_block`). The EVM's `TIMESTAMP`, which used to be 1
    /// for every block.
    #[serde(default)]
    pub timestamp: u64,
    /// Hash of `Block::last_commit` (zero when there is none), so the
    /// previous block's precommits are fixed by this header's signature.
    #[serde(default)]
    pub last_commit_hash: Hash,
    /// Ed25519 key of the validator that proposed (and signs) this block.
    /// Part of the hash: two proposers can otherwise build byte-identical
    /// blocks (e.g. empty ones on the same parent), and nodes then disagreed
    /// about who proposed the block they finalized — and so about rewards.
    #[serde(default)]
    pub proposer: PublicKey,
    /// `consensus_types::validator_set_hash` of the set that certifies the
    /// *next* block. Validator-set changes take effect only at epoch
    /// boundaries, so the proposer knows this set before executing the block;
    /// a light client uses it to follow set changes.
    #[serde(default)]
    pub next_validators_hash: Hash,
    /// The proposer's VRF proof (`vrf`, 80 bytes) over
    /// `seed_alpha(parent's schedule seed, slot)`. Its output seeds the
    /// proposer schedule of the next height. A VRF has exactly one valid
    /// output per key and input, so the proposer cannot grind it (with the
    /// parent hash as the seed it could, by varying its block). Empty only
    /// for genesis.
    #[serde(default)]
    pub seed_proof: Vec<u8>,
}

impl Header {
    pub fn new(parent_hash: Hash, slot: u64) -> Self {
        Self {
            parent_hash,
            state_root: [0; 32],
            extrinsics_root: [0; 32],
            slot,
            epoch: 0,
            validator_set_id: 0,
            signature: vec![],
            gas_used: 0,
            base_fee: 1_000_000_000, // 1 Gwei default
            timestamp: 0,
            last_commit_hash: [0; 32],
            proposer: [0; 32],
            next_validators_hash: [0; 32],
            seed_proof: Vec::new(),
        }
    }

    /// Seed of the proposer schedule for the height after this block. From
    /// the VRF output if the header carries a proof (checked by
    /// `verify_seed_proof` before the block is accepted), else from the
    /// header hash (genesis).
    pub fn schedule_seed(&self) -> Hash {
        let mut h = Sha256::new();
        h.update(SEED_DOMAIN);
        match crate::vrf::proof_output(&self.seed_proof) {
            Some(output) => {
                h.update(b"vrf");
                h.update(output);
            }
            None => {
                h.update(b"hash");
                h.update(self.hash());
            }
        }
        h.finalize().into()
    }

    /// Check the VRF proof against the proposer's key and the parent's seed.
    pub fn verify_seed_proof(&self, parent_seed: &Hash) -> Result<(), String> {
        crate::vrf::verify(
            &self.proposer,
            &seed_alpha(parent_seed, self.slot),
            &self.seed_proof,
        )
        .map(|_| ())
        .ok_or_else(|| format!("block {} has an invalid VRF seed proof", self.slot))
    }

    /// Canonical, domain-separated header hash. Covers every field except the
    /// proposer's signature (which is computed over this hash).
    pub fn hash(&self) -> Hash {
        let mut hasher = Sha256::new();
        hasher.update(HEADER_DOMAIN);
        hasher.update(self.parent_hash);
        hasher.update(self.state_root);
        hasher.update(self.extrinsics_root);
        hasher.update(self.slot.to_le_bytes());
        hasher.update(self.epoch.to_le_bytes());
        hasher.update(self.validator_set_id.to_le_bytes());
        hasher.update(self.gas_used.to_le_bytes());
        hasher.update(self.base_fee.to_le_bytes());
        hasher.update(self.timestamp.to_le_bytes());
        hasher.update(self.last_commit_hash);
        hasher.update(self.proposer);
        hasher.update(self.next_validators_hash);
        hasher.update((self.seed_proof.len() as u64).to_le_bytes());
        hasher.update(&self.seed_proof);
        hasher.finalize().into()
    }

    /// The header is signed by the key it names as its proposer.
    pub fn verify_proposer_signature(&self) -> bool {
        crate::crypto::verify_signature(&self.proposer, &self.hash(), &self.signature).is_ok()
    }
}

/// Transaction structure
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Transaction {
    pub sender: Address,
    pub nonce: u64,
    /// Ed25519 key that signed the transaction; `sender` must be derived from it.
    pub public_key: PublicKey,
    pub payload: Vec<u8>,
    pub signature: Vec<u8>,

    // Gas fields (EIP-1559 style)
    pub gas_limit: u64,
    pub max_fee_per_gas: u64,
    pub max_priority_fee_per_gas: u64,

    // Optional fields
    pub chain_id: Option<u64>, // For replay protection
    pub to: Option<Address>,   // None for contract creation
    /// Amount to transfer, in wei (18 decimals). A u64 capped a transfer at
    /// ~18.4 tokens. Serialized as a decimal string (see `amount`).
    #[serde(with = "crate::amount")]
    pub value: u128,
}

/// Gas every transaction pays before it does anything: a base cost plus its
/// payload bytes (Ethereum's intrinsic gas: 21,000 + 16 per non-zero byte +
/// 4 per zero byte). Charged to every included transaction, whatever it does,
/// so payload-carrying transactions (governance, staking, WASM deploys) cannot
/// fill blocks or state for free.
pub fn intrinsic_gas(payload: &[u8]) -> u64 {
    const BASE: u64 = 21_000;
    let zeros = payload.iter().filter(|b| **b == 0).count() as u64;
    let nonzeros = payload.len() as u64 - zeros;
    BASE.saturating_add(nonzeros.saturating_mul(16))
        .saturating_add(zeros.saturating_mul(4))
}

impl Transaction {
    /// See [`intrinsic_gas`].
    pub fn intrinsic_gas(&self) -> u64 {
        intrinsic_gas(&self.payload)
    }

    /// Price per gas this transaction pays in a block with `base_fee`
    /// (EIP-1559): `min(max_fee, base_fee + tip)`. `None` when it cannot be
    /// included at that base fee.
    pub fn effective_gas_price(&self, base_fee: u64) -> Option<u64> {
        if self.max_fee_per_gas < base_fee {
            return None;
        }
        Some(
            self.max_fee_per_gas
                .min(base_fee.saturating_add(self.max_priority_fee_per_gas)),
        )
    }

    /// Fee rules that hold regardless of state: the tip cannot exceed the fee
    /// cap, the cap must cover `base_fee`, and the gas limit must cover the
    /// intrinsic gas. A block containing a transaction that breaks one is
    /// invalid; the pool and the block producer filter them out.
    pub fn check_fee_rules(&self, base_fee: u64) -> Result<(), String> {
        if self.max_priority_fee_per_gas > self.max_fee_per_gas {
            return Err(format!(
                "priority fee {} exceeds max fee {}",
                self.max_priority_fee_per_gas, self.max_fee_per_gas
            ));
        }
        if self.max_fee_per_gas < base_fee {
            return Err(format!(
                "max fee {} is below the base fee {}",
                self.max_fee_per_gas, base_fee
            ));
        }
        let intrinsic = self.intrinsic_gas();
        if self.gas_limit < intrinsic {
            return Err(format!(
                "gas limit {} is below the intrinsic gas {}",
                self.gas_limit, intrinsic
            ));
        }
        Ok(())
    }

    /// Canonical transaction hash (the message that gets signed).
    ///
    /// Every variable-length field is length-prefixed and every optional field
    /// carries a presence tag, so no two distinct transactions share an encoding
    /// (e.g. `chain_id` cannot be stripped by shifting bytes into `payload`).
    pub fn hash(&self) -> Hash {
        let mut hasher = Sha256::new();
        hasher.update(TX_DOMAIN);
        hasher.update(self.sender);
        hasher.update(self.nonce.to_le_bytes());
        hasher.update(self.public_key);
        hasher.update((self.payload.len() as u64).to_le_bytes());
        hasher.update(&self.payload);
        hasher.update(self.gas_limit.to_le_bytes());
        hasher.update(self.max_fee_per_gas.to_le_bytes());
        hasher.update(self.max_priority_fee_per_gas.to_le_bytes());
        match self.chain_id {
            Some(chain_id) => {
                hasher.update([1u8]);
                hasher.update(chain_id.to_le_bytes());
            }
            None => hasher.update([0u8]),
        }
        match self.to {
            Some(to) => {
                hasher.update([1u8]);
                hasher.update(to);
            }
            None => hasher.update([0u8]),
        }
        hasher.update(self.value.to_le_bytes());
        hasher.finalize().into()
    }

    /// Verify transaction signature using the public key derived from sender address
    pub fn verify(&self, public_key: &PublicKey) -> bool {
        if self.signature.len() != 64 {
            return false;
        }

        let Ok(verifying_key) = VerifyingKey::from_bytes(public_key) else {
            return false;
        };

        let Ok(signature) = Ed25519Signature::from_slice(&self.signature) else {
            return false;
        };

        let message = self.hash();
        verifying_key.verify_strict(&message, &signature).is_ok()
    }

    /// Set `public_key` and `sender` from `key`, then sign `self.hash()`.
    pub fn sign_with(&mut self, key: &ed25519_dalek::SigningKey) {
        use ed25519_dalek::Signer;
        self.public_key = key.verifying_key().to_bytes();
        self.sender = crate::crypto::derive_address_from_public_key(&self.public_key);
        self.signature = key.sign(&self.hash()).to_bytes().to_vec();
    }

    /// Create a simple transfer transaction with default gas values
    pub fn simple_transfer(
        sender: Address,
        to: Address,
        value: u64,
        nonce: u64,
        chain_id: u64,
    ) -> Self {
        Self {
            sender,
            nonce,
            public_key: [0; 32],
            payload: vec![],
            signature: vec![],
            gas_limit: 21_000,
            max_fee_per_gas: 1_000_000_000,        // 1 Gwei
            max_priority_fee_per_gas: 100_000_000, // 0.1 Gwei
            chain_id: Some(chain_id),
            to: Some(to),
            value: value.into(),
        }
    }

    /// Create a test transaction with minimal gas values
    pub fn test_transaction(sender: Address, nonce: u64) -> Self {
        Self {
            sender,
            nonce,
            public_key: [0; 32],
            payload: vec![],
            signature: vec![0; 64],
            gas_limit: 21_000,
            max_fee_per_gas: 10_000_000_000,         // 10 Gwei
            max_priority_fee_per_gas: 2_000_000_000, // 2 Gwei
            chain_id: Some(1),
            to: Some([0; 20]),
            value: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Block {
    pub header: Header,
    pub extrinsics: Vec<Transaction>,
    /// +2/3 precommits that finalized this block. Not part of the block hash;
    /// attached when the block is finalized so sync peers can verify finality.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<crate::consensus_types::CommitCertificate>,
    /// The precommits that finalized the parent block (CometBFT's
    /// LastCommit), chosen by the proposer and fixed by
    /// `header.last_commit_hash`. Every node pays vote rewards from this, so
    /// rewards follow actual participation without depending on which
    /// precommits each node collected locally. `None` only when the parent
    /// is genesis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<crate::consensus_types::CommitCertificate>,
}

impl Block {
    pub fn new(header: Header, extrinsics: Vec<Transaction>) -> Self {
        Self {
            header,
            extrinsics,
            commit: None,
            last_commit: None,
        }
    }

    /// The value `header.last_commit_hash` must hold for this block.
    pub fn expected_last_commit_hash(&self) -> Hash {
        self.last_commit
            .as_ref()
            .map(|c| c.hash())
            .unwrap_or([0; 32])
    }

    pub fn hash(&self) -> Hash {
        self.header.hash()
    }

    pub fn genesis() -> Self {
        Self {
            header: Header::new([0; 32], 0),
            extrinsics: vec![],
            commit: None,
            last_commit: None,
        }
    }
}

// State Management Types
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Account {
    pub nonce: u64,
    pub balance: u128,
}

impl Account {
    pub fn new(balance: u128) -> Self {
        Self { nonce: 0, balance }
    }
}

// Genesis Configuration
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenesisAccount {
    pub address: Address,
    pub balance: u128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenesisValidator {
    pub address: Address, // [u8; 20]
    pub stake: u128,
    /// Fraction in `[0, 1]` (0.1 = 10%). Stored on chain as a whole percent
    /// via [`GenesisValidator::commission_percent`].
    pub commission_rate: f64,
    pub public_key: String,
}

impl GenesisValidator {
    /// The commission as a whole percent, rounded (a plain `as u64` cast
    /// truncated: 0.29 * 100 = 28.999… became 28). `None` if the rate is not
    /// a finite number in `[0, 1]`.
    pub fn commission_percent(&self) -> Option<u64> {
        let r = self.commission_rate;
        (r.is_finite() && (0.0..=1.0).contains(&r)).then(|| (r * 100.0).round() as u64)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenesisConfig {
    pub chain_id: String,
    pub timestamp: u64,
    pub accounts: Vec<GenesisAccount>,
    pub validators: Vec<GenesisValidator>,
    /// Bridge relayer set; without it the bridge cannot mint.
    #[serde(default)]
    pub bridge: Option<GenesisBridge>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GenesisBridge {
    /// Hex Ed25519 public keys of the relayers.
    pub relayers: Vec<String>,
    /// Distinct relayer attestations a mint needs.
    pub threshold: u32,
    /// Ethereum chain id and `Bridge.sol` address the relayers attest for.
    /// Mints are refused until both are set (here or by governance).
    #[serde(default)]
    pub eth_chain_id: u64,
    #[serde(default)]
    pub eth_bridge: String,
    /// Most wei minted per `limit_window_blocks` blocks (0: no limit).
    #[serde(default, with = "crate::amount")]
    pub mint_limit: u128,
    #[serde(default)]
    pub limit_window_blocks: u64,
}

impl GenesisConfig {
    pub fn load_from_file(path: &str) -> Result<Self, Box<dyn std::error::Error>> {
        let content = std::fs::read_to_string(path)?;
        let config: GenesisConfig = serde_json::from_str(&content)?;
        Ok(config)
    }
}

impl Default for GenesisConfig {
    fn default() -> Self {
        Self {
            chain_id: "modular-blockchain".to_string(),
            timestamp: 0,
            accounts: vec![
                GenesisAccount {
                    address: [1u8; 20],
                    balance: 100_000_000_000_000,
                },
                GenesisAccount {
                    address: [2u8; 20],
                    balance: 50_000_000_000_000,
                },
            ],
            validators: vec![],
            bridge: None,
        }
    }
}

// Transaction Receipt Types
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ExecutionStatus {
    Success,
    Failed(String), // Error message
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransactionReceipt {
    pub tx_hash: Hash,
    pub block_hash: Hash,
    pub block_height: u64,
    pub transaction_index: u32,
    pub gas_used: u64,
    pub cumulative_gas_used: u64, // Total gas used up to this tx in the block
    pub status: ExecutionStatus,
    pub from: Address,
    pub to: Option<Address>,
    pub contract_address: Option<Address>, // If contract creation
}

impl TransactionReceipt {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        tx_hash: Hash,
        block_hash: Hash,
        block_height: u64,
        transaction_index: u32,
        gas_used: u64,
        cumulative_gas_used: u64,
        status: ExecutionStatus,
        from: Address,
        to: Option<Address>,
    ) -> Self {
        Self {
            tx_hash,
            block_hash,
            block_height,
            transaction_index,
            gas_used,
            cumulative_gas_used,
            status,
            from,
            to,
            contract_address: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commission_percent_rounds_and_validates() {
        let v = |rate: f64| GenesisValidator {
            address: [0u8; 20],
            stake: 1,
            commission_rate: rate,
            public_key: String::new(),
        };
        assert_eq!(v(0.1).commission_percent(), Some(10));
        assert_eq!(v(0.29).commission_percent(), Some(29)); // truncated to 28 before
        assert_eq!(v(0.0).commission_percent(), Some(0));
        assert_eq!(v(1.0).commission_percent(), Some(100));
        assert_eq!(v(1.5).commission_percent(), None);
        assert_eq!(v(-0.1).commission_percent(), None);
        assert_eq!(v(f64::NAN).commission_percent(), None);
    }

    #[test]
    fn header_hash_commits_to_fee_fields() {
        let header = Header::new([7; 32], 3);
        let mut other = header.clone();
        other.base_fee += 1;
        assert_ne!(header.hash(), other.hash());
        let mut other = header.clone();
        other.gas_used += 1;
        assert_ne!(header.hash(), other.hash());
        // The proposer signature is over the hash, so it must not be part of it.
        let mut signed = header.clone();
        signed.signature = vec![1; 64];
        assert_eq!(header.hash(), signed.hash());
    }

    #[test]
    fn tx_hash_distinguishes_optional_fields() {
        let mut a = Transaction::test_transaction([1; 20], 0);
        a.to = None;
        a.payload = [9u8; 20].to_vec();
        let mut b = a.clone();
        b.to = Some([9; 20]);
        b.payload.clear();
        assert_ne!(a.hash(), b.hash());
    }

    /// Fixed vectors shared with the JS clients (frontend `txHash`, SDK
    /// `Wallet.signTransaction`). If this changes, every client must change too.
    #[test]
    fn tx_hash_matches_client_vectors() {
        let tx = Transaction {
            sender: [0x11; 20],
            nonce: 7,
            public_key: [0x22; 32],
            payload: vec![1, 2, 3],
            signature: vec![],
            gas_limit: 21_000,
            max_fee_per_gas: 1_000_000_000,
            max_priority_fee_per_gas: 100_000_000,
            chain_id: Some(1),
            to: Some([0x33; 20]),
            value: 5,
        };
        assert_eq!(
            hex::encode(tx.hash()),
            "ef991ddc8fa5ea6c2c2f1dad55e26ee28f355fa05dabe1381e576c14bab2d8a9"
        );
        let bare = Transaction {
            chain_id: None,
            to: None,
            payload: vec![],
            ..tx
        };
        assert_eq!(
            hex::encode(bare.hash()),
            "7d44d86eea8ef9cc6235d8a8a65858025bc39680f12233e1908c79663a4bb73a"
        );
    }
}

#[cfg(test)]
mod devnet_genesis_tests {
    use super::*;

    /// The local devnet genesis must parse and tolerate one validator being
    /// down: every 3-of-4 subset holds more than 2/3 of the stake.
    #[test]
    fn local_devnet_genesis_tolerates_one_validator_down() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../deployment/local/configs/genesis.json"
        );
        let genesis = GenesisConfig::load_from_file(path).unwrap();
        assert_eq!(genesis.validators.len(), 4);
        let total: u128 = genesis.validators.iter().map(|v| v.stake).sum();
        for down in &genesis.validators {
            assert!(
                crate::consensus_types::is_quorum(total - down.stake, total),
                "chain halts without validator {}",
                down.public_key
            );
        }
    }
}

#[cfg(test)]
mod header_proposer_tests {
    use super::*;

    #[test]
    fn identical_blocks_from_different_proposers_have_different_hashes() {
        let sign = |seed: u8| {
            let key = ed25519_dalek::SigningKey::from_bytes(&[seed; 32]);
            let mut h = Header::new([1; 32], 5);
            h.proposer = key.verifying_key().to_bytes();
            use ed25519_dalek::Signer;
            h.signature = key.sign(&h.hash()).to_bytes().to_vec();
            h
        };
        let (a, b) = (sign(1), sign(2));
        assert_ne!(a.hash(), b.hash());
        assert!(a.verify_proposer_signature() && b.verify_proposer_signature());

        // Claiming someone else as proposer breaks the signature.
        let mut forged = a.clone();
        forged.proposer = b.proposer;
        assert!(!forged.verify_proposer_signature());
    }
}
