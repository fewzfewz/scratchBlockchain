//! # Block Producer Module
//!
//! This module handles block production for validators. It:
//! - Pulls transactions from the mempool
//! - Validates transactions (nonce, balance, signature)
//! - Builds and signs blocks
//! - Submits to BFT consensus
//! - Executes and commits finalized blocks
//!
//! ## Flow
//! 1. Produce block (proposer role)
//! 2. Submit to BFT engine via `create_proposal()`
//! 3. BFT broadcasts proposal and collects votes
//! 4. When finalized, `execute_and_commit()` runs

use crate::tx_pool::TxPool;
use common::types::{Block, Header, Transaction};
use consensus::BftEngine;
use execution::evm::{EvmExecutor, SignedTransaction, TransactionReceipt};
use governance::ChainGovernance;
use std::sync::Arc;
use storage::ChainStore;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};

/// Configuration for block production
#[derive(Debug, Clone)]
pub struct BlockProducerConfig {
    /// Maximum number of transactions per block
    pub max_transactions_per_block: usize,

    /// Maximum gas per block (block gas limit)
    pub max_gas_per_block: u64,

    /// Target block utilization (for gas price calculation)
    pub target_gas_utilization: f64,
}

impl Default for BlockProducerConfig {
    fn default() -> Self {
        Self {
            max_transactions_per_block: 5000,
            max_gas_per_block: 30_000_000, // 30M gas limit
            target_gas_utilization: 0.5,   // Target 50% full
        }
    }
}

/// State writes from one transaction: `(key, Some(value))` puts, `(key, None)` deletes.
type StateDiff = Vec<(Vec<u8>, Option<Vec<u8>>)>;

/// Block executor - wires BFT finalization → EVM execution → atomic storage
///
/// This is the critical link that was missing in the initial code review.
/// It ensures that when BFT finalizes a block, it's properly executed and
/// atomically persisted to storage.
pub struct BlockExecutor {
    /// EVM executor with persistent state backend
    evm: EvmExecutor,

    /// Chain storage with atomic commit support
    pub(crate) chain_store: Arc<ChainStore>,

    /// Fees paid by the last executed block.
    last_fees: BlockFees,

    /// Block gas limit, exposed to contracts as `GASLIMIT`.
    block_gas_limit: u64,
}

/// How far a header's timestamp may run ahead of a validator's clock.
pub const MAX_FUTURE_DRIFT_SECS: u64 = 15;

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Fees the transactions of one block paid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlockFees {
    /// `gas × base_fee`: removed from the supply.
    pub burned: u128,
    /// Everything paid above the base fee: credited to the block's proposer
    /// (by the executor for native txs, by revm's coinbase for EVM txs).
    pub tips: u128,
}

/// The intrinsic fee taken from a sender, with its nonce consumed.
struct Charge {
    gas: u64,
    burned: u128,
    tip: u128,
    /// Sender balance after the fee.
    balance: u128,
    /// Whether the whole fee could be paid. If not, the sender lost what it
    /// had and the transaction fails (its nonce is still consumed).
    paid_in_full: bool,
}

impl BlockExecutor {
    /// Create a new block executor
    pub fn new(evm: EvmExecutor, chain_store: Arc<ChainStore>) -> Self {
        Self {
            evm,
            chain_store,
            last_fees: BlockFees::default(),
            block_gas_limit: 30_000_000,
        }
    }

    /// The configured block gas limit (`security.max_gas_per_block`).
    pub fn set_block_gas_limit(&mut self, gas_limit: u64) {
        self.block_gas_limit = gas_limit;
    }

    /// Fees paid by the most recently executed block.
    pub fn last_block_fees(&self) -> BlockFees {
        self.last_fees
    }

    /// A plain value transfer has no payload. Anything with a payload
    /// (calldata, bytecode) goes to the EVM.
    fn is_native_transfer(tx: &Transaction) -> bool {
        tx.to.is_some() && tx.payload.is_empty()
    }

    /// Transactions whose receipt succeeded, i.e. that were authenticated and
    /// applied. Receipts are produced 1:1 with `block.extrinsics`.
    pub fn successful_txs(block: &Block, receipts: &[TransactionReceipt]) -> Vec<Transaction> {
        block
            .extrinsics
            .iter()
            .zip(receipts)
            .filter(|(_, r)| r.success)
            .map(|(tx, _)| tx.clone())
            .collect()
    }

    /// Account state as of the transactions already executed in this block:
    /// the latest pending diff for `addr` wins over the committed store, so two
    /// txs from one sender in the same block see each other's nonce bump.
    fn load_account_state(
        chain_store: &ChainStore,
        pending: &StateDiff,
        addr: &[u8],
    ) -> (u128, u64) {
        let pending_value = pending
            .iter()
            .rev()
            .find(|(k, _)| k.as_slice() == addr)
            .map(|(_, v)| v.clone());
        match pending_value {
            Some(v) => crate::accounts::decode(v.as_deref()),
            None => crate::accounts::load(chain_store, addr),
        }
    }

    fn encode_account_state(balance: u128, nonce: u64) -> Vec<u8> {
        crate::accounts::encode(balance, nonce)
    }

    fn success_receipt(gas_used: u64) -> TransactionReceipt {
        TransactionReceipt {
            success: true,
            gas_used,
            output: vec![],
            created_address: None,
            revert_reason: None,
            logs: vec![],
        }
    }

    pub fn failed_receipt(reason: impl Into<String>) -> TransactionReceipt {
        Self::failed_receipt_with_gas(reason, 21_000)
    }

    fn failed_receipt_with_gas(reason: impl Into<String>, gas_used: u64) -> TransactionReceipt {
        TransactionReceipt {
            success: false,
            gas_used,
            output: vec![],
            created_address: None,
            revert_reason: Some(reason.into()),
            logs: vec![],
        }
    }

    /// Take a transaction's intrinsic fee and consume its nonce (Ethereum
    /// semantics: once included with the right nonce, a transaction always
    /// pays and always uses its nonce, even if what it does then fails).
    /// Before this, failing and non-EVM transactions paid nothing and a
    /// failed transaction's signature stayed valid forever (a later replay).
    ///
    /// `Err` (no state change) when the nonce is wrong or the transaction is
    /// underpriced or under its intrinsic gas; `validate_block` keeps the last
    /// two out of valid blocks.
    fn charge_intrinsic(
        tx: &Transaction,
        chain_store: &ChainStore,
        pending: &StateDiff,
        base_fee: u64,
    ) -> Result<Charge, String> {
        let (balance, nonce) = Self::load_account_state(chain_store, pending, &tx.sender);
        if nonce != tx.nonce {
            return Err(format!(
                "Invalid nonce: expected {}, got {}",
                nonce, tx.nonce
            ));
        }
        tx.check_fee_rules(base_fee)?;
        let price = tx
            .effective_gas_price(base_fee)
            .ok_or("max fee below the base fee")?;
        let gas = tx.intrinsic_gas();
        let fee = gas as u128 * price as u128;
        let paid = fee.min(balance);
        let burned = (gas as u128 * base_fee as u128).min(paid);
        Ok(Charge {
            gas,
            burned,
            tip: paid - burned,
            balance: balance - paid,
            paid_in_full: paid == fee,
        })
    }

    /// Move `tx.value` to the recipient, from a sender that already paid
    /// its fee (`balance` after the fee, nonce already consumed).
    fn execute_native_transfer(
        tx: &Transaction,
        chain_store: &ChainStore,
        pending: &StateDiff,
        balance: u128,
        gas: u64,
    ) -> (TransactionReceipt, StateDiff) {
        let next_nonce = tx.nonce + 1;
        let sender_only = |balance| {
            vec![(
                tx.sender.to_vec(),
                Some(Self::encode_account_state(balance, next_nonce)),
            )]
        };
        let Some(to) = tx.to else {
            return (
                Self::failed_receipt_with_gas("Native executor only supports transfers", gas),
                sender_only(balance),
            );
        };
        let value = tx.value;
        if balance < value {
            return (
                Self::failed_receipt_with_gas(
                    format!("Insufficient balance: need {}, have {}", value, balance),
                    gas,
                ),
                sender_only(balance),
            );
        }
        // A self-transfer moves nothing (and must not mint `value`).
        if to == tx.sender {
            return (Self::success_receipt(gas), sender_only(balance));
        }
        let (recipient_balance, recipient_nonce) =
            Self::load_account_state(chain_store, pending, &to);
        let Some(new_recipient_balance) = recipient_balance.checked_add(value) else {
            return (
                Self::failed_receipt_with_gas("Recipient balance overflow", gas),
                sender_only(balance),
            );
        };
        let mut diffs = sender_only(balance - value);
        diffs.push((
            to.to_vec(),
            Some(Self::encode_account_state(
                new_recipient_balance,
                recipient_nonce,
            )),
        ));
        (Self::success_receipt(gas), diffs)
    }

    /// Execute all transactions in a block and commit everything atomically.
    /// Called by BlockProducer after BFT finalizes a block.
    ///
    /// Governance transactions are detected by their payload and applied to the
    /// node's own state trie (by `governance_store::apply_extrinsics`) rather
    /// than the EVM. A failing transaction produces a failed receipt instead of
    /// aborting the whole block, so a single bad transaction cannot stall the
    /// chain.
    ///
    /// # Returns
    /// * `Vec<TransactionReceipt>` - Execution receipts for each transaction
    pub fn execute_and_commit(
        &mut self,
        block: &Block,
    ) -> Result<Vec<TransactionReceipt>, Box<dyn std::error::Error>> {
        use revm::primitives::{Address, Bytes, U256};

        // Drop an error left by a read outside block execution (RPC calls
        // share the store); only errors from this block count.
        let _ = self.evm.take_store_error();
        let mut receipts = Vec::with_capacity(block.extrinsics.len());
        let mut state_diffs = Vec::new();
        let chain_id = self.evm.chain_id();
        let base_fee = block.header.base_fee;
        // Tips go to the proposer: native ones are credited below, EVM ones
        // by revm to the coinbase.
        let proposer = crate::accounts::address_of_public_key(&block.header.proposer);
        self.evm.set_block_env(execution::evm::BlockParams {
            number: block.header.slot,
            timestamp: block.header.timestamp,
            base_fee,
            gas_limit: self.block_gas_limit,
            coinbase: Address::from_slice(&proposer),
            prevrandao: block.header.parent_hash,
        });
        let mut fees = BlockFees::default();
        let mut native_tips: u128 = 0;
        let store = self.chain_store.clone();
        let resolve = move |a: &[u8; 20]| crate::accounts::public_key(&store, a);
        prevalidate_signatures(&block.extrinsics, chain_id, &resolve);
        for tx in &block.extrinsics {
            // Authenticate once, before any branch below trusts `tx.sender`.
            if let Err(e) = common::validation::verify_tx_signature_with(tx, chain_id, &resolve) {
                receipts.push(Self::failed_receipt(e.to_string()));
                continue;
            }
            // The first transaction carrying the sender's key registers it,
            // so later ones may omit it.
            if !tx.public_key.is_empty() && resolve(&tx.sender).is_none() {
                let slot = crate::accounts::public_key_slot(&tx.sender);
                if !state_diffs.iter().any(|(k, _)| *k == slot) {
                    state_diffs.push((slot, Some(tx.public_key.clone())));
                }
            }

            let body = tx.payload.as_slice();
            // Governance and staking actions are applied afterwards by
            // governance_store::apply_extrinsics (they need the trie).
            let is_governance = ChainGovernance::is_governance_payload(body)
                || crate::governance_store::is_staking_payload(body)
                || crate::bridge_mint::is_bridge_mint_payload(body)
                || crate::bridge_mint::is_bridge_burn_payload(body);
            let is_native = is_governance || Self::is_native_transfer(tx);

            if is_native {
                // Every native kind pays its intrinsic fee first.
                let charge =
                    match Self::charge_intrinsic(tx, &self.chain_store, &state_diffs, base_fee) {
                        Ok(charge) => charge,
                        Err(e) => {
                            receipts.push(Self::failed_receipt(e));
                            continue;
                        }
                    };
                fees.burned += charge.burned;
                fees.tips += charge.tip;
                native_tips += charge.tip;
                let gas = charge.gas;
                let charged_sender = (
                    tx.sender.to_vec(),
                    Some(Self::encode_account_state(charge.balance, tx.nonce + 1)),
                );
                if !charge.paid_in_full {
                    state_diffs.push(charged_sender);
                    receipts.push(Self::failed_receipt_with_gas(
                        "Insufficient balance for the transaction fee",
                        gas,
                    ));
                    continue;
                }

                // (A plain transfer has no payload, so it is none of the
                // payload kinds above.)
                if Self::is_native_transfer(tx) {
                    let (receipt, diffs) = Self::execute_native_transfer(
                        tx,
                        &self.chain_store,
                        &state_diffs,
                        charge.balance,
                        gas,
                    );
                    state_diffs.extend(diffs);
                    receipts.push(receipt);
                    continue;
                }

                state_diffs.push(charged_sender);

                if crate::governance_store::is_staking_payload(body) {
                    // Fail the receipt up front if the bond cannot be paid
                    // (after the fee); the registration itself is applied by
                    // apply_extrinsics.
                    match crate::governance_store::staking_bond_amount(body) {
                        Some(amount) if amount <= charge.balance => {}
                        Some(amount) => {
                            receipts.push(Self::failed_receipt_with_gas(
                                format!("Insufficient balance to bond {}", amount),
                                gas,
                            ));
                            continue;
                        }
                        None => {
                            receipts
                                .push(Self::failed_receipt_with_gas("Invalid staking amount", gas));
                            continue;
                        }
                    }
                }

                if crate::bridge_mint::is_bridge_burn_payload(body) && tx.value > charge.balance {
                    receipts.push(Self::failed_receipt_with_gas(
                        format!("Insufficient balance to burn {}", tx.value),
                        gas,
                    ));
                    continue;
                }

                // Governance / staking / bridge: applied afterwards by
                // governance_store::apply_extrinsics.
                receipts.push(Self::success_receipt(gas));
                continue;
            }

            let evm_data = Bytes::from(tx.payload.clone());

            // The EVM reads and writes the same account records directly, so
            // it must see every earlier transaction of this block: apply the
            // pending native diffs first (they would otherwise be written at
            // commit, on top of — and clobbering — the EVM's changes).
            for (key, value) in state_diffs.drain(..) {
                match value {
                    Some(v) => self.chain_store.put_state(&key, &v)?,
                    None => self.chain_store.delete_state(&key)?,
                }
            }

            let stx = SignedTransaction {
                caller: Address::from_slice(&tx.sender),
                to: tx.to.map(|a| Address::from_slice(&a)),
                value: U256::from(tx.value),
                data: evm_data,
                nonce: tx.nonce,
                gas_limit: tx.gas_limit,
                gas_price: U256::from(tx.max_fee_per_gas),
                chain_id,
                gas_priority_fee: Some(U256::from(tx.max_priority_fee_per_gas)),
            };

            let result = self.evm.execute_transaction(stx);
            // A database error inside the EVM is not the transaction's fault:
            // fail the whole block (its staged writes are discarded) rather
            // than commit state that differs from other nodes'.
            if let Some(e) = self.evm.take_store_error() {
                return Err(format!(
                    "storage error executing tx {}: {}",
                    hex::encode(tx.hash()),
                    e
                )
                .into());
            }
            match result {
                Ok(receipt) => {
                    // revm charged `gas_used × effective price`, burned the
                    // base fee part and paid the tip to the coinbase.
                    let gas = receipt.gas_used as u128;
                    let price = tx.effective_gas_price(base_fee).unwrap_or(base_fee) as u128;
                    fees.burned += gas * base_fee as u128;
                    fees.tips += gas * price.saturating_sub(base_fee as u128);
                    receipts.push(receipt);
                }
                Err(e) => {
                    warn!("Transaction {} failed: {}", hex::encode(tx.hash()), e);
                    // Rejected before execution (balance, nonce, gas): still
                    // take the intrinsic fee and the nonce when the nonce is
                    // right, so the signed tx cannot be replayed later.
                    match Self::charge_intrinsic(tx, &self.chain_store, &state_diffs, base_fee) {
                        Ok(charge) => {
                            fees.burned += charge.burned;
                            fees.tips += charge.tip;
                            native_tips += charge.tip;
                            state_diffs.push((
                                tx.sender.to_vec(),
                                Some(Self::encode_account_state(charge.balance, tx.nonce + 1)),
                            ));
                            receipts
                                .push(Self::failed_receipt_with_gas(format!("{}", e), charge.gas));
                        }
                        Err(_) => receipts.push(Self::failed_receipt(format!("{}", e))),
                    }
                }
            }
        }

        // Native tips to the proposer (after every tx: the proposer may
        // also have sent transactions in this block).
        if native_tips > 0 {
            let (balance, nonce) =
                Self::load_account_state(&self.chain_store, &state_diffs, &proposer);
            state_diffs.push((
                proposer.to_vec(),
                Some(Self::encode_account_state(
                    balance.saturating_add(native_tips),
                    nonce,
                )),
            ));
        }
        self.last_fees = fees;

        // Build state diff from execution results
        // In a full implementation, this would extract the actual state changes
        // from the EVM's state backend. For now, we store receipts keyed by tx hash.
        // Receipts are keyed by tx hash, so a transaction included again (a
        // proposer re-including an already executed tx, which then fails on
        // its nonce) must not replace the receipt of its real execution:
        // explorers, exchanges and the bridge read that receipt's status.
        // Receipts are node-local (outside the state root), so skipping the
        // write does not affect consensus.
        let mut receipt_pairs: Vec<(Vec<u8>, Vec<u8>)> = Vec::with_capacity(receipts.len());
        let mut seen = std::collections::HashSet::with_capacity(receipts.len());
        for (tx, receipt) in block.extrinsics.iter().zip(receipts.iter()) {
            let hash = tx.hash();
            if !seen.insert(hash) {
                continue;
            }
            if matches!(self.chain_store.get_receipt(&hash), Ok(Some(_))) {
                warn!(
                    "Tx {} was already included earlier; keeping its original receipt",
                    hex::encode(&hash[..8])
                );
                continue;
            }
            let encoded = serde_json::to_vec(receipt).unwrap_or_else(|_| b"{}".to_vec());
            receipt_pairs.push((hash.to_vec(), encoded));
        }

        let block_hash = block.hash();
        let block_height = block.header.slot;
        let block_encoded =
            storage::encode_block(block).map_err(|e| format!("Failed to encode block: {}", e))?;

        // Per-address transaction index (node-local, outside the state root):
        // `/txs/<address>` reads it instead of scanning recent blocks.
        for (i, tx) in block.extrinsics.iter().enumerate() {
            let mut parties = vec![tx.sender];
            if let Some(to) = tx.to.filter(|t| *t != tx.sender) {
                parties.push(to);
            }
            for party in parties {
                state_diffs.push((
                    tx_index_key(&party, block.header.slot, i as u32),
                    Some(vec![]),
                ));
            }
        }

        // Atomic commit: block + height index + receipts + latest_height
        self.chain_store.commit_block(
            block_height,
            &block_hash,
            &block_encoded,
            state_diffs,
            receipt_pairs,
        )?;

        info!(
            "Block {} (height={}) committed with {} transactions",
            hex::encode(&block_hash[..4]),
            block_height,
            receipts.len()
        );

        Ok(receipts)
    }

    /// Fetch the latest committed block from storage.
    ///
    /// Used as the parent for newly produced blocks so that headers chain to
    /// the real previous block (instead of a snapshot taken at node startup).
    pub fn latest_block(&self) -> Result<Block, Box<dyn std::error::Error>> {
        match self.chain_store.get_latest_height()? {
            Some(height) => {
                let data = self
                    .chain_store
                    .get_block_by_height(height)?
                    .ok_or_else(|| format!("Block not found at height {}", height))?;
                Ok(storage::decode_block(&data)?)
            }
            None => Ok(Block::genesis()),
        }
    }
}

/// Block producer - creates new blocks and submits to consensus
pub struct BlockProducer {
    /// Transaction pool (mempool + MEV + account abstraction)
    tx_pool: Arc<TxPool>,

    /// BFT engine for consensus
    bft_engine: Arc<Mutex<BftEngine>>,

    /// Block executor for finalization
    block_executor: BlockExecutor,

    /// Validator's signer (local key or remote signer)
    signing_key: common::remote_signer::ValidatorSigner,

    /// Current slot (block height) being produced
    current_slot: u64,

    /// Block production configuration
    config: BlockProducerConfig,

    /// `header.next_validators_hash` for the next block, set by the node from
    /// the state trie (`staking::next_validators_hash`) before each proposal.
    pub next_validators_hash: [u8; 32],

    /// Reveals left in this validator's seed chain (`seed_state`), set by
    /// the node from the state trie before each proposal.
    pub seed_remaining: u64,
    /// Generation of that chain (`seed_state::rotate`).
    pub seed_generation: u64,
}

impl BlockProducer {
    /// The key this producer signs blocks with.
    pub fn public_key(&self) -> Vec<u8> {
        self.signing_key.public_key()
    }

    /// Create a new block producer
    pub fn new(
        tx_pool: Arc<TxPool>,
        bft_engine: Arc<Mutex<BftEngine>>,
        block_executor: BlockExecutor,
        signing_key: impl Into<common::remote_signer::ValidatorSigner>,
        config: BlockProducerConfig,
    ) -> Self {
        Self {
            tx_pool,
            bft_engine,
            block_executor,
            signing_key: signing_key.into(),
            current_slot: 0,
            config,
            next_validators_hash: [0; 32],
            seed_remaining: 0,
            seed_generation: 0,
        }
    }

    /// Resume block production from the given slot (used on restart so the chain
    /// continues from its persisted tip instead of restarting at slot 0).
    pub fn set_current_slot(&mut self, slot: u64) {
        self.current_slot = slot;
    }

    /// Produce a new block and return it for the caller to submit to the BFT
    /// engine via `create_proposal()`.
    ///
    /// # Flow
    /// 1. Pull transactions from mempool (respecting gas limit)
    /// 2. Pre-validate transactions (nonce, balance, signature)
    /// 3. Build and sign block header (including state_root)
    ///
    /// The block's slot is derived from the BFT engine's current height: height
    /// h finalizes the block produced at slot h-1 (genesis occupies slot 0).
    /// Deriving it here — rather than keeping a free-running counter — means a
    /// proposer that has been idle for many heights still builds the correct
    /// block for its height, keeping every validator's chain contiguous. The
    /// parent is always the actual latest committed block, so headers chain
    /// properly to their real predecessor.
    #[tracing::instrument(name = "produce_block", skip_all, fields(current_slot = self.current_slot))]
    pub async fn produce_block(&mut self) -> Result<Block, Box<dyn std::error::Error>> {
        let slot = {
            let engine = self.bft_engine.lock().await;
            engine.height.saturating_sub(1)
        };
        self.current_slot = slot;
        let parent = self.block_executor.latest_block()?;
        info!("Producing block at slot {}", slot);

        // The base fee is fixed by the parent; a tx that cannot pay it (or
        // breaks another fee rule) would make the block invalid.
        let base_fee = next_base_fee(&parent, self.config.max_gas_per_block);

        // Step 1: Get transactions from pool (AA bundles + MEV-ready +
        // regular), ordered by what they pay at this base fee.
        let transactions = self
            .tx_pool
            .get_transactions_for_block(self.config.max_transactions_per_block, base_fee);
        info!("Tx pool: {} transactions available", transactions.len());

        // Step 2: Calculate gas limits and filter transactions
        let mut total_gas_used = 0u64;
        let mut valid_transactions = Vec::new();
        // Room for the header, the last commit (the parent's certificate:
        // ~5.3 KB of ML-DSA signature and key per validator) and framing.
        let reserved = 64 * 1024
            + parent
                .commit
                .as_ref()
                .map(common::wire::encoded_len)
                .unwrap_or(0);
        let mut bytes_left = common::types::MAX_BLOCK_BYTES.saturating_sub(reserved);

        // A transaction that does not fit is skipped, never a reason to stop:
        // stopping let one oversized tx at the head of the fee order keep
        // every later block empty. Once a sender's tx is skipped, its later
        // nonces are skipped too (they could only fail on the nonce gap).
        let mut skipped_senders = std::collections::HashSet::new();
        for tx in transactions {
            if skipped_senders.contains(&tx.sender) {
                continue;
            }
            if let Err(e) = tx.check_fee_rules(base_fee) {
                debug!("Skipping tx {}: {}", hex::encode(tx.hash()), e);
                skipped_senders.insert(tx.sender);
                continue;
            }
            let tx_bytes = common::wire::encoded_len(&tx).saturating_add(1);
            let fits_gas = total_gas_used
                .checked_add(tx.gas_limit)
                .filter(|g| *g <= self.config.max_gas_per_block);
            match fits_gas {
                Some(gas) if tx_bytes <= bytes_left => {
                    bytes_left -= tx_bytes;
                    total_gas_used = gas;
                    valid_transactions.push(tx);
                }
                _ => {
                    debug!(
                        "Skipping tx {}: does not fit the remaining block gas/size budget",
                        hex::encode(tx.hash())
                    );
                    skipped_senders.insert(tx.sender);
                }
            }
        }

        // Step 3: Drop anything that would make the block invalid (every tx
        // must authenticate; see `validate_block`).
        let valid_transactions = self.pre_validate_transactions(valid_transactions);

        // Step 5: Build extrinsics root (Merkle root of transactions)
        let extrinsics_root = compute_extrinsics_root(&valid_transactions);

        // Step 6: Commit to the state after the parent block.
        let state_root = self
            .block_executor
            .chain_store
            .get_state_root()?
            .ok_or("No committed state root (genesis not initialized)")?;

        // Step 6: Build block header
        let mut header = Header::new(parent.hash(), self.current_slot);
        header.base_fee = base_fee;
        header.gas_used = block_gas(&valid_transactions);
        // Wall-clock seconds, never behind the parent.
        header.timestamp = unix_now_secs().max(parent.header.timestamp);
        header.extrinsics_root = extrinsics_root;
        header.state_root = state_root;
        header.next_validators_hash = self.next_validators_hash;

        // The parent's commit certificate (CometBFT's LastCommit): pays the
        // validators that actually finalized it. Genesis has none.
        let last_commit = if parent.header.slot == 0 {
            None
        } else {
            Some(
                parent
                    .commit
                    .clone()
                    .ok_or("parent block has no commit certificate")?,
            )
        };
        header.last_commit_hash = last_commit.as_ref().map(|c| c.hash()).unwrap_or([0; 32]);
        header.proposer = self.signing_key.public_key();
        // Hash-chain reveal: opens our committed seed and, mixed with the
        // parent's seed, seeds the next height's proposer schedule.
        let reveal = self
            .signing_key
            .seed_reveal(self.seed_generation, self.seed_remaining)?;
        header.seed_reveal = reveal.to_vec();
        header.seed =
            common::seed_reveal::next_seed(&parent.header.schedule_seed(), &header.seed_reveal);

        // Step 7: Sign the header
        header.signature = self.signing_key.sign_header(&header)?;

        let mut block = Block::new(header, valid_transactions.clone());
        block.last_commit = last_commit;

        // The caller (node main loop) submits the block to the BFT engine via
        // create_proposal(), which broadcasts the proposal and vote. Returning
        // the block here keeps a single code path for proposing.
        Ok(block)
    }

    /// Called by the node's main loop when BFT finalizes a block from a remote proposer.
    pub fn handle_finalized_block(
        &mut self,
        block: &Block,
    ) -> Result<Vec<TransactionReceipt>, Box<dyn std::error::Error>> {
        info!(
            "Finalizing block from network height={} txns={}",
            block.header.slot,
            block.extrinsics.len()
        );

        let receipts = self.block_executor.execute_and_commit(block)?;
        self.tx_pool.remove_transactions(&block.extrinsics);

        Ok(receipts)
    }

    /// Pre-validate transactions before EVM execution
    ///
    /// Checks:
    /// - Non-zero gas limit
    /// - Non-empty signature
    /// - Valid signature length
    fn pre_validate_transactions(&self, txns: Vec<Transaction>) -> Vec<Transaction> {
        let chain_id = self.block_executor.evm.chain_id();
        let store = self.block_executor.chain_store.clone();
        let resolve = move |a: &[u8; 20]| crate::accounts::public_key(&store, a);
        txns.into_iter()
            .filter(|tx| {
                if let Err(e) = common::validation::verify_tx_signature_with(tx, chain_id, &resolve)
                {
                    warn!(
                        "Dropping unauthenticated tx {}: {}",
                        hex::encode(tx.hash()),
                        e
                    );
                    return false;
                }
                // Check gas limit
                if tx.gas_limit == 0 {
                    warn!(
                        "Dropping tx with zero gas limit: {:?}",
                        hex::encode(tx.hash())
                    );
                    return false;
                }

                // Check signature presence
                if tx.signature.is_empty() {
                    warn!("Dropping unsigned tx: {:?}", hex::encode(tx.hash()));
                    return false;
                }

                if tx.signature.len() != common::crypto::SIGNATURE_LEN {
                    warn!(
                        "Dropping tx with invalid signature length: {}",
                        tx.signature.len()
                    );
                    return false;
                }

                true
            })
            .collect()
    }
}

/// Merkle root of the block's transaction hashes.
///
/// Leaves and inner nodes are domain-tagged, an odd node is promoted (not
/// duplicated) and the count is committed, so no two distinct transaction
/// lists share a root (duplicating the last leaf lets `[a, b, c]` and
/// `[a, b, c, c]` collide).
pub fn compute_extrinsics_root(transactions: &[Transaction]) -> [u8; 32] {
    let hashes: Vec<[u8; 32]> = transactions.iter().map(|tx| tx.hash()).collect();
    common::types::extrinsics_root_of_hashes(&hashes)
}

/// Everything a validator checks about a proposed block before voting for it,
/// besides consensus signatures: it extends `parent` at `expected_slot`,
/// commits to our current state root, its extrinsics root and base fee are
/// right, it fits the gas limit, and every transaction authenticates (a block
/// carrying an unauthenticated tx is invalid as a whole).
#[allow(clippy::too_many_arguments)] // each input is a distinct consensus fact
pub fn validate_block(
    block: &Block,
    parent: &Block,
    parent_validators: &[consensus::ValidatorInfo],
    expected_slot: u64,
    expected_state_root: &[u8; 32],
    seed_commitment: &[u8; 32],
    chain_id: u64,
    max_gas_per_block: u64,
    resolve_key: &(dyn Fn(&[u8; 20]) -> Option<Vec<u8>> + Sync),
) -> Result<(), String> {
    let header = &block.header;
    if header.slot != expected_slot {
        return Err(format!(
            "slot {} != expected {}",
            header.slot, expected_slot
        ));
    }
    if header.parent_hash != parent.hash() {
        return Err("parent hash does not match our tip".into());
    }
    // The proposer's reveal opens its commitment in the parent state, and
    // the seed follows from it.
    header.verify_seed(&parent.header.schedule_seed(), seed_commitment)?;
    if header.timestamp < parent.header.timestamp {
        return Err(format!(
            "timestamp {} is before the parent's {}",
            header.timestamp, parent.header.timestamp
        ));
    }
    let latest_allowed = unix_now_secs().saturating_add(MAX_FUTURE_DRIFT_SECS);
    if header.timestamp > latest_allowed {
        return Err(format!(
            "timestamp {} is more than {}s ahead of our clock",
            header.timestamp, MAX_FUTURE_DRIFT_SECS
        ));
    }
    if !header.verify_proposer_signature() {
        return Err("header is not signed by its proposer".into());
    }
    let size = common::wire::encoded_len(block);
    if size > common::types::MAX_BLOCK_BYTES {
        return Err(format!(
            "block is {} bytes, over the {} limit",
            size,
            common::types::MAX_BLOCK_BYTES
        ));
    }
    verify_last_commit(block, parent, parent_validators)?;
    if &header.state_root != expected_state_root {
        return Err(format!(
            "state root {} != ours {}",
            hex::encode(&header.state_root[..8]),
            hex::encode(&expected_state_root[..8])
        ));
    }
    if header.extrinsics_root != compute_extrinsics_root(&block.extrinsics) {
        return Err("extrinsics root mismatch".into());
    }
    let expected_base_fee = next_base_fee(parent, max_gas_per_block);
    if header.base_fee != expected_base_fee {
        return Err(format!(
            "base fee {} != expected {}",
            header.base_fee, expected_base_fee
        ));
    }
    prevalidate_signatures(&block.extrinsics, chain_id, resolve_key);
    let mut gas = 0u64;
    let mut hashes = std::collections::HashSet::with_capacity(block.extrinsics.len());
    for tx in &block.extrinsics {
        // A tx can appear once per block: a copy could only fail on its nonce,
        // and it would take block space for free.
        if !hashes.insert(tx.hash()) {
            return Err(format!(
                "tx {} appears more than once",
                hex::encode(&tx.hash()[..8])
            ));
        }
        gas = gas
            .checked_add(tx.gas_limit)
            .filter(|g| *g <= max_gas_per_block)
            .ok_or("block exceeds the gas limit")?;
        tx.check_fee_rules(header.base_fee)
            .map_err(|e| format!("tx {}: {}", hex::encode(&tx.hash()[..8]), e))?;
        // Keys are resolved from committed state: a transaction may omit
        // its key only once an earlier block registered it.
        common::validation::verify_tx_signature_with(tx, chain_id, resolve_key)
            .map_err(|e| format!("tx {}: {}", hex::encode(&tx.hash()[..8]), e))?;
    }
    if header.gas_used != gas {
        return Err(format!(
            "gas used {} != the transactions' gas limits {}",
            header.gas_used, gas
        ));
    }
    Ok(())
}

/// The base fee of the block after `parent` (EIP-1559 on block fullness).
///
/// Fullness is the larger of the parent's gas and its transaction bytes,
/// the bytes scaled to gas (`bytes / MAX_BLOCK_BYTES * max_gas`). With
/// ML-DSA signatures a transfer is about 5.3 KB, so blocks fill up by bytes
/// (about 750 transfers in 4 MiB) well before the gas limit (1,428 at
/// 21,000 gas each). Counting gas alone would leave the base fee falling
/// while every block is full.
pub fn next_base_fee(parent: &Block, max_gas_per_block: u64) -> u64 {
    let bytes: u128 = parent
        .extrinsics
        .iter()
        .map(|tx| common::wire::encoded_len(tx) as u128)
        .sum();
    let bytes_as_gas = bytes.saturating_mul(u128::from(max_gas_per_block))
        / common::types::MAX_BLOCK_BYTES as u128;
    let fullness = u64::try_from(bytes_as_gas)
        .unwrap_or(u64::MAX)
        .max(parent.header.gas_used);
    execution::gas::calculate_next_base_fee(fullness, max_gas_per_block, parent.header.base_fee)
}

/// `header.gas_used`: the sum of the transactions' gas limits. It is what the
/// next base fee follows, so it must be known when the block is proposed
/// (before execution) and checkable by every validator without executing.
/// It overstates actual use (unused gas is not counted back), which only
/// makes the base fee react faster to demand.
pub fn block_gas(txs: &[Transaction]) -> u64 {
    txs.iter()
        .fold(0u64, |acc, tx| acc.saturating_add(tx.gas_limit))
}

/// Check every transaction's signature on all cores and remember the valid
/// ones (common::validation's cache), so the sequential checks that follow
/// are lookups. Signature checks dominate the cost of validating a full block.
pub fn prevalidate_signatures(
    txs: &[Transaction],
    chain_id: u64,
    resolve: &(dyn Fn(&[u8; 20]) -> Option<Vec<u8>> + Sync),
) {
    use rayon::prelude::*;
    if txs.len() < 16 {
        return;
    }
    txs.par_iter().for_each(|tx| {
        let _ = common::validation::verify_tx_signature_with(tx, chain_id, resolve);
    });
}

/// Prefix of the node-local per-address transaction index.
pub const TX_INDEX_PREFIX: &[u8] = b"local:txidx:";

/// `local:txidx:<address><height BE><tx index BE>`: sorted by height, so a
/// range scan over one address returns its transactions in chain order.
pub fn tx_index_key(address: &[u8; 20], height: u64, index: u32) -> Vec<u8> {
    let mut key = Vec::with_capacity(TX_INDEX_PREFIX.len() + 32);
    key.extend_from_slice(TX_INDEX_PREFIX);
    key.extend_from_slice(address);
    key.extend_from_slice(&height.to_be_bytes());
    key.extend_from_slice(&index.to_be_bytes());
    key
}

/// Check `block.last_commit` — the precommits that finalized `parent` — and
/// return the validators that signed it, sorted (the vote-reward recipients).
///
/// `parent_validators` must be the set that certified `parent` (BFT height
/// `parent.slot + 1`). The header must commit to the certificate, and every
/// block whose parent is not genesis must carry one with a 2/3+ quorum; a
/// proposer can choose which precommits to include but not forge or omit
/// enough of them to fall under quorum.
pub fn verify_last_commit(
    block: &Block,
    parent: &Block,
    parent_validators: &[consensus::ValidatorInfo],
) -> Result<Vec<Vec<u8>>, String> {
    if block.header.last_commit_hash != block.expected_last_commit_hash() {
        return Err("header does not commit to the block's last commit".into());
    }
    match (&block.last_commit, parent.header.slot) {
        (None, 0) => Ok(Vec::new()),
        (Some(_), 0) => Err("block on genesis must not carry a last commit".into()),
        (None, _) => Err("block is missing the parent's commit (last_commit)".into()),
        (Some(cert), slot) => {
            let mut signers = cert
                .verify(&parent.hash(), slot.saturating_add(1), parent_validators)
                .map_err(|e| format!("invalid last commit: {}", e))?;
            signers.sort();
            Ok(signers)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::crypto::SigningKey;
    use consensus::ValidatorInfo;
    use execution::evm::{EvmExecutor, InMemoryStore};
    use mempool::MempoolConfig;
    use std::sync::Arc;
    use storage::{ChainStore, MemDb};

    const TEST_ROOT: [u8; 32] = [7u8; 32];

    fn make_test_setup() -> (BlockProducer, Arc<TxPool>) {
        let signing_key = SigningKey::from_seed([1u8; 32]);
        let public_key = signing_key.public_key();

        let validator = ValidatorInfo {
            public_key: public_key.clone(),
            stake: 100,
            slashed: false,
        };

        let bft_engine = Arc::new(Mutex::new(BftEngine::new(
            public_key,
            vec![validator],
            1,
            signing_key.clone(),
        )));

        let store = Arc::new(InMemoryStore::default());
        let evm = EvmExecutor::with_store(store, 1);
        let db = Arc::new(MemDb::new());
        {
            use storage::KeyValueStore;
            db.put(
                storage::ColumnFamily::Meta,
                storage::STATE_ROOT_KEY,
                &TEST_ROOT,
            )
            .unwrap();
        }
        let chain_store = Arc::new(ChainStore::new(db));
        let executor = BlockExecutor::new(evm, chain_store);

        let tx_pool = Arc::new(TxPool::new(MempoolConfig::default(), vec![]));

        let mut producer = BlockProducer::new(
            tx_pool.clone(),
            bft_engine,
            executor,
            signing_key,
            BlockProducerConfig::default(),
        );
        producer.seed_remaining = TEST_CHAIN_LEN;

        (producer, tx_pool)
    }

    #[tokio::test]
    async fn test_empty_block_production() {
        let (mut producer, _mempool) = make_test_setup();
        let result = producer.produce_block().await;
        assert!(
            result.is_ok(),
            "Empty block should be produced: {:?}",
            result.err()
        );
        let block = result.unwrap();
        assert_eq!(block.extrinsics.len(), 0);
        // BFT starts at height 1, so the produced block lives at slot 0.
        assert_eq!(block.header.slot, 0);
    }

    #[tokio::test]
    async fn test_slot_tracks_bft_height() {
        let (mut producer, _mempool) = make_test_setup();
        // BFT height 1 -> slot 0
        producer.produce_block().await.unwrap();
        assert_eq!(producer.current_slot, 0);

        // Advance the engine to height 5; a previously-idle proposer must
        // produce the correct slot for that height (4), not a stale counter.
        {
            let mut engine = producer.bft_engine.lock().await;
            engine.height = 5;
        }
        producer.produce_block().await.unwrap();
        assert_eq!(producer.current_slot, 4);
        let block = producer.produce_block().await.unwrap();
        assert_eq!(block.header.slot, 4);
    }

    #[tokio::test]
    async fn test_unsigned_tx_filtered_out() {
        let (mut producer, mempool) = make_test_setup();

        // Add unsigned transaction
        let mut tx = Transaction::test_transaction([1u8; 20], 0);
        tx.gas_limit = 21_000;
        tx.signature = vec![]; // empty - should be dropped
        let _ = mempool.add_transaction(tx);

        let result = producer.produce_block().await;
        assert!(result.is_ok());
        // Unsigned tx should have been filtered before EVM
        assert_eq!(result.unwrap().extrinsics.len(), 0);
    }

    fn governance_vote_tx(key: &common::crypto::SigningKey, nonce: u64) -> Transaction {
        let mut tx = Transaction::simple_transfer([0u8; 20], [0u8; 20], 0, nonce, 1);
        tx.to = None;
        tx.payload = br#"{"action":"vote","proposal_id":1,"choice":"yes"}"#.to_vec();
        tx.gas_limit = tx.intrinsic_gas();
        tx.sign_with(key);
        tx
    }

    /// Give the account of `key` 1 token, so its transactions can pay fees.
    fn fund(chain_store: &ChainStore, key: &common::crypto::SigningKey) -> [u8; 20] {
        let addr = common::crypto::derive_address_from_public_key(&key.public_key());
        crate::accounts::store(chain_store, &addr, 10u128.pow(18), 0).unwrap();
        addr
    }

    /// Sum of all the given accounts' balances.
    fn total(chain_store: &ChainStore, addrs: &[[u8; 20]]) -> u128 {
        addrs
            .iter()
            .map(|a| crate::accounts::load(chain_store, a).0)
            .sum()
    }

    /// Every included tx pays: a governance tx is charged intrinsic gas, a
    /// transfer that cannot cover its value still pays its fee and uses its
    /// nonce (so it cannot be replayed later), and nothing is minted: the
    /// senders lose exactly what is burned plus the proposer's tips.
    #[test]
    fn every_tx_pays_and_supply_is_conserved() {
        let evm = EvmExecutor::with_store(Arc::new(InMemoryStore::default()), 1);
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let mut executor = BlockExecutor::new(evm, chain_store.clone());
        let key = common::crypto::SigningKey::from_seed([21u8; 32]);
        let sender = fund(&chain_store, &key);
        let proposer_key = common::crypto::SigningKey::from_seed([22u8; 32]);
        let proposer = crate::accounts::address_of_public_key(&proposer_key.public_key());
        let recipient = [9u8; 20];

        let mut vote = governance_vote_tx(&key, 0);
        vote.max_priority_fee_per_gas = 1_000_000_000;
        vote.sign_with(&key);
        let mut too_big = Transaction::simple_transfer([0; 20], recipient, u64::MAX, 1, 1);
        too_big.max_priority_fee_per_gas = 1_000_000_000;
        too_big.sign_with(&key);
        let mut ok = Transaction::simple_transfer([0; 20], recipient, 1_000, 2, 1);
        ok.max_priority_fee_per_gas = 1_000_000_000;
        ok.sign_with(&key);

        let mut header = Header::new([0; 32], 1);
        header.base_fee = 400_000_000;
        header.proposer = proposer_key.public_key();
        let block = Block::new(header, vec![vote.clone(), too_big.clone(), ok.clone()]);

        let parties = [sender, proposer, recipient];
        let before = total(&chain_store, &parties);
        let receipts = executor.execute_and_commit(&block).unwrap();
        assert!(receipts[0].success, "{:?}", receipts[0].revert_reason);
        assert_eq!(receipts[0].gas_used, vote.intrinsic_gas());
        assert!(!receipts[1].success, "value above the balance");
        assert!(receipts[2].success, "{:?}", receipts[2].revert_reason);

        let (_, nonce) = crate::accounts::load(&chain_store, &sender);
        assert_eq!(nonce, 3, "the failed transfer still used its nonce");

        // Price = min(max_fee 1 gwei, base 0.4 gwei + tip 1 gwei) = 1 gwei:
        // 0.4 gwei per gas burned, 0.6 gwei per gas tipped.
        let gas = (vote.intrinsic_gas() + 21_000 + 21_000) as u128;
        let fees = executor.last_block_fees();
        assert_eq!(fees.burned, gas * 400_000_000);
        assert_eq!(fees.tips, gas * 600_000_000);
        assert_eq!(crate::accounts::load(&chain_store, &proposer).0, fees.tips);
        assert_eq!(crate::accounts::load(&chain_store, &recipient).0, 1_000);
        assert_eq!(
            before - total(&chain_store, &parties),
            fees.burned,
            "only the base fee leaves the supply"
        );
    }

    /// A sender's first keyed transaction registers its public key; later
    /// ones may omit it. A key-less transaction from an account with no
    /// registered key is unauthenticated, and so is one in the same block
    /// as the registration (keys are resolved from committed state).
    #[test]
    fn first_tx_registers_the_key_and_later_ones_omit_it() {
        let evm = EvmExecutor::with_store(Arc::new(InMemoryStore::default()), 1);
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let mut executor = BlockExecutor::new(evm, chain_store.clone());
        let key = common::crypto::SigningKey::from_seed([31u8; 32]);
        let sender = fund(&chain_store, &key);
        let transfer = |nonce: u64, keyless: bool| {
            let mut tx = Transaction::simple_transfer([0; 20], [9; 20], 1, nonce, 1);
            tx.max_priority_fee_per_gas = 1_000_000_000;
            if keyless {
                tx.sign_without_key(&key);
            } else {
                tx.sign_with(&key);
            }
            tx
        };
        let resolve = |a: &[u8; 20]| crate::accounts::public_key(&chain_store, a);

        assert!(
            common::validation::verify_tx_signature_with(&transfer(0, true), 1, &resolve).is_err()
        );
        let block = Block::new(
            Header::new([0; 32], 1),
            vec![transfer(0, false), transfer(1, true)],
        );
        let receipts = executor.execute_and_commit(&block).unwrap();
        assert!(receipts[0].success, "{:?}", receipts[0].revert_reason);
        assert!(!receipts[1].success, "key not committed yet");
        assert_eq!(
            crate::accounts::public_key(&chain_store, &sender),
            Some(key.public_key())
        );

        let keyless = transfer(1, true);
        assert!(keyless.public_key.is_empty());
        assert!(common::validation::verify_tx_signature_with(&keyless, 1, &resolve).is_ok());
        let receipts = executor
            .execute_and_commit(&Block::new(Header::new([0; 32], 2), vec![keyless]))
            .unwrap();
        assert!(receipts[0].success, "{:?}", receipts[0].revert_reason);
        assert_eq!(crate::accounts::load(&chain_store, &sender).1, 2);
    }

    /// A tx that cannot pay the block's base fee, or whose gas limit does not
    /// cover its payload, makes the block invalid.
    #[test]
    fn fee_rules_are_enforced() {
        let key = common::crypto::SigningKey::from_seed([23u8; 32]);
        let mut tx = governance_vote_tx(&key, 0);
        assert!(tx.check_fee_rules(1_000_000_000).is_ok());
        assert!(tx.check_fee_rules(1_000_000_001).is_err(), "below base fee");
        tx.gas_limit = 21_000;
        assert!(tx.check_fee_rules(0).is_err(), "under intrinsic gas");
        let mut tip = Transaction::simple_transfer([0; 20], [1; 20], 1, 0, 1);
        tip.max_priority_fee_per_gas = tip.max_fee_per_gas + 1;
        assert!(tip.check_fee_rules(0).is_err(), "tip above the fee cap");
    }

    /// Regression: governance / EVM / WASM payloads used to skip signature checks,
    /// so anyone could vote (or call) as any sender.
    #[test]
    fn test_unauthenticated_txs_are_rejected() {
        let key = common::crypto::SigningKey::from_seed([5u8; 32]);
        let valid = governance_vote_tx(&key, 0);
        let mut forged = governance_vote_tx(&key, 0);
        forged.signature = vec![7u8; common::crypto::SIGNATURE_LEN]; // right sender + key, signature not by that key

        let evm = EvmExecutor::with_store(Arc::new(InMemoryStore::default()), 1);
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        fund(&chain_store, &key);
        let mut executor = BlockExecutor::new(evm, chain_store);

        let block = Block {
            header: Header::new([0u8; 32], 1),
            extrinsics: vec![valid.clone(), forged],
            commit: None,
            last_commit: None,
        };
        let receipts = executor.execute_and_commit(&block).unwrap();

        assert!(receipts[0].success, "{:?}", receipts[0].revert_reason);
        assert!(!receipts[1].success);
        assert_eq!(
            BlockExecutor::successful_txs(&block, &receipts),
            vec![valid]
        );
    }

    /// Governance and WASM txs carry no value, but must still consume a nonce
    /// so a signed vote cannot be replayed (in the same block or a later one).
    #[test]
    fn test_governance_tx_replay_is_rejected() {
        let key = common::crypto::SigningKey::from_seed([5u8; 32]);
        let first = governance_vote_tx(&key, 0);
        let second = governance_vote_tx(&key, 1);

        let evm = EvmExecutor::with_store(Arc::new(InMemoryStore::default()), 1);
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        fund(&chain_store, &key);
        let mut executor = BlockExecutor::new(evm, chain_store);

        let block = Block {
            header: Header::new([0u8; 32], 1),
            extrinsics: vec![first.clone(), first.clone(), second],
            commit: None,
            last_commit: None,
        };
        let receipts = executor.execute_and_commit(&block).unwrap();
        assert!(receipts[0].success);
        assert!(!receipts[1].success, "replay in the same block");
        assert!(receipts[2].success, "next nonce sees the in-block bump");

        let later = Block {
            header: Header::new([0u8; 32], 2),
            extrinsics: vec![first.clone()],
            commit: None,
            last_commit: None,
        };
        let hash = first.hash();
        let receipts = executor.execute_and_commit(&later).unwrap();
        assert!(!receipts[0].success, "replay in a later block");

        // The failed replay must not overwrite the stored receipt of the
        // original, successful execution.
        let stored = executor.chain_store.get_receipt(&hash).unwrap().unwrap();
        let stored: serde_json::Value = serde_json::from_slice(&stored).unwrap();
        assert_eq!(
            stored["success"],
            serde_json::json!(true),
            "original receipt was overwritten by a replay"
        );
    }

    fn signed_transfer(seed: u8, nonce: u64) -> Transaction {
        let key = common::crypto::SigningKey::from_seed([seed; 32]);
        let mut tx = Transaction::simple_transfer([0; 20], [9; 20], 1, nonce, 1);
        tx.max_priority_fee_per_gas = 1_000_000_000;
        tx.sign_with(&key);
        tx
    }

    #[tokio::test]
    async fn produced_block_commits_to_state_root_and_validates() {
        let (mut producer, pool) = make_test_setup();
        pool.add_transaction(signed_transfer(3, 0)).unwrap();
        let parent = producer.block_executor.latest_block().unwrap();
        let block = producer.produce_block().await.unwrap();
        assert_eq!(block.header.state_root, TEST_ROOT);
        assert_eq!(block.extrinsics.len(), 1);

        let ok = validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None,
        );
        assert!(ok.is_ok(), "{:?}", ok);

        // A node whose state differs rejects it.
        assert!(validate_block(
            &block,
            &parent,
            &[],
            0,
            &[8u8; 32],
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_err());

        // Wrong slot / chain id / tampered tx list.
        assert!(validate_block(
            &block,
            &parent,
            &[],
            1,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_err());
        assert!(validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            2,
            30_000_000,
            &|_| None
        )
        .is_err());
        let mut extra = block.clone();
        extra.extrinsics.push(signed_transfer(4, 0));
        assert!(validate_block(
            &extra,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_err());
    }

    /// A block carrying the same tx twice is invalid, even when its root and
    /// proposer signature are otherwise correct.
    #[tokio::test]
    async fn block_with_duplicate_tx_is_rejected() {
        let (mut producer, pool) = make_test_setup();
        pool.add_transaction(signed_transfer(3, 0)).unwrap();
        let parent = producer.block_executor.latest_block().unwrap();
        let mut block = producer.produce_block().await.unwrap();
        assert!(validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_ok());

        let dup = block.extrinsics[0].clone();
        block.extrinsics.push(dup);
        block.header.extrinsics_root = compute_extrinsics_root(&block.extrinsics);
        let key = SigningKey::from_seed([1u8; 32]);
        block.header.signature = key.sign(&block.header.hash());

        let err = validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None,
        )
        .expect_err("duplicate tx must be rejected");
        assert!(err.contains("more than once"), "{}", err);
    }

    /// A produced block reveals the next link of its proposer's seed chain;
    /// a missing reveal, a seed for another parent, or another key's reveal
    /// makes the block invalid.
    #[tokio::test]
    async fn block_seed_reveal_is_required_and_checked() {
        let (mut producer, _pool) = make_test_setup();
        let parent = producer.block_executor.latest_block().unwrap();
        let block = producer.produce_block().await.unwrap();
        assert_eq!(
            block.header.seed_reveal.len(),
            common::seed_reveal::REVEAL_LEN
        );
        assert!(validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_ok());
        assert_ne!(block.header.schedule_seed(), parent.header.schedule_seed());

        let key = SigningKey::from_seed([1u8; 32]);
        let check = |mut b: Block| {
            b.header.signature = key.sign(&b.header.hash());
            validate_block(
                &b,
                &parent,
                &[],
                0,
                &TEST_ROOT,
                &test_anchor(),
                1,
                30_000_000,
                &|_| None,
            )
        };
        let mut missing = block.clone();
        missing.header.seed_reveal.clear();
        assert!(check(missing).unwrap_err().contains("seed"));

        let mut wrong_parent = block.clone();
        let mut other = parent.clone();
        other.header.timestamp += 1;
        add_seed_reveal(&mut wrong_parent.header, &other, [1u8; 32]);
        assert!(check(wrong_parent).unwrap_err().contains("schedule seed"));

        let mut other_key = block.clone();
        add_seed_reveal(&mut other_key.header, &parent, [2u8; 32]);
        assert!(check(other_key).unwrap_err().contains("committed seed"));

        // The next reveal opens the one just made, not the anchor.
        let chain = common::seed_reveal::RevealChain::for_key(&[1u8; 32], TEST_CHAIN_LEN);
        let next = chain.reveal(TEST_CHAIN_LEN - 1).unwrap();
        assert!(common::seed_reveal::verify(
            &block.header.seed_reveal.clone().try_into().unwrap(),
            &next
        ));
        assert!(!common::seed_reveal::verify(&test_anchor(), &next));
    }

    /// The proposer sets a real timestamp; one before the parent's or far
    /// ahead of the validator's clock makes the block invalid.
    #[tokio::test]
    async fn block_timestamp_is_set_and_bounded() {
        let (mut producer, _pool) = make_test_setup();
        let parent = producer.block_executor.latest_block().unwrap();
        let block = producer.produce_block().await.unwrap();
        assert!(
            block.header.timestamp >= unix_now_secs() - 5,
            "set to the wall clock"
        );
        assert!(validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None
        )
        .is_ok());

        let key = SigningKey::from_seed([1u8; 32]);
        let resign = |mut b: Block, ts: u64| {
            b.header.timestamp = ts;
            b.header.signature = key.sign(&b.header.hash());
            b
        };
        let future = resign(block.clone(), unix_now_secs() + MAX_FUTURE_DRIFT_SECS + 60);
        let err = validate_block(
            &future,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None,
        )
        .expect_err("far-future timestamp");
        assert!(err.contains("ahead"), "{}", err);

        let mut late_parent = parent.clone();
        late_parent.header.timestamp = block.header.timestamp + 10;
        let mut child = resign(block, late_parent.header.timestamp - 1);
        child.header.parent_hash = late_parent.hash();
        add_seed_reveal(&mut child.header, &late_parent, [1u8; 32]);
        child.header.signature = key.sign(&child.header.hash());
        let err = validate_block(
            &child,
            &late_parent,
            &[],
            0,
            &TEST_ROOT,
            &test_anchor(),
            1,
            30_000_000,
            &|_| None,
        )
        .expect_err("timestamp before the parent");
        assert!(err.contains("before the parent"), "{}", err);
    }

    /// A tx that does not fit the remaining block gas must be skipped, not
    /// stop block building: the cheap tx behind it still gets in.
    #[tokio::test]
    async fn oversized_tx_does_not_stop_block_building() {
        let (mut producer, pool) = make_test_setup();
        let big = |seed: u8, tip: u64| {
            let key = common::crypto::SigningKey::from_seed([seed; 32]);
            let mut tx = Transaction::simple_transfer([0; 20], [9; 20], 1, 0, 1);
            tx.gas_limit = 20_000_000;
            tx.max_fee_per_gas = tip;
            tx.max_priority_fee_per_gas = tip;
            tx.sign_with(&key);
            tx
        };
        // Highest fees first: two 20M-gas txs (only one fits in 30M), then a
        // plain transfer with a lower tip.
        pool.add_transaction(big(10, 9_000_000_000)).unwrap();
        pool.add_transaction(big(11, 8_000_000_000)).unwrap();
        pool.add_transaction(signed_transfer(12, 0)).unwrap();

        let block = producer.produce_block().await.unwrap();
        assert_eq!(
            block.extrinsics.len(),
            2,
            "the small tx must not be blocked"
        );
        let gas: u64 = block.extrinsics.iter().map(|t| t.gas_limit).sum();
        assert!(gas <= 30_000_000);
    }

    /// The pool refuses a tx that could never fit in a block (or is below
    /// intrinsic gas), so it cannot squat at the head of the fee order.
    #[test]
    fn pool_rejects_gas_limit_outside_block_bounds() {
        let (_producer, pool) = make_test_setup();
        let key = common::crypto::SigningKey::from_seed([13; 32]);
        let mut tx = Transaction::simple_transfer([0; 20], [9; 20], 1, 0, 1);
        tx.max_priority_fee_per_gas = 1_000_000_000;
        tx.gas_limit = 30_000_001;
        tx.sign_with(&key);
        assert!(pool.add_transaction(tx.clone()).is_err());
        tx.gas_limit = u64::MAX;
        tx.sign_with(&key);
        assert!(pool.add_transaction(tx.clone()).is_err());
        tx.gas_limit = 20_999;
        tx.sign_with(&key);
        assert!(pool.add_transaction(tx).is_err());
    }

    fn precommit_cert(
        keys: &[common::crypto::SigningKey],
        height: u64,
        block_hash: [u8; 32],
    ) -> common::consensus_types::CommitCertificate {
        use common::consensus_types::{CommitCertificate, Step, Vote};
        let precommits = keys
            .iter()
            .map(|k| {
                let mut v = Vote {
                    height,
                    round: 0,
                    step: Step::Precommit,
                    block_hash: Some(block_hash),
                    signature: vec![],
                    voter: k.public_key(),
                };
                v.signature = k.sign(&v.signing_bytes());
                v
            })
            .collect();
        CommitCertificate {
            height,
            round: 0,
            block_hash,
            precommits,
        }
    }

    #[test]
    fn last_commit_must_be_committed_and_carry_a_quorum() {
        let keys: Vec<_> = (10u8..14)
            .map(|i| common::crypto::SigningKey::from_seed([i; 32]))
            .collect();
        let set: Vec<ValidatorInfo> = keys
            .iter()
            .map(|k| ValidatorInfo {
                public_key: k.public_key(),
                stake: 100,
                slashed: false,
            })
            .collect();
        let parent = Block::new(Header::new([1; 32], 3), vec![]);
        let with_cert = |cert: Option<common::consensus_types::CommitCertificate>| {
            let mut b = Block::new(Header::new(parent.hash(), 4), vec![]);
            b.last_commit = cert;
            b.header.last_commit_hash = b.expected_last_commit_hash();
            b
        };

        // 3 of 4 signed: valid, and those 3 are the reward recipients.
        let block = with_cert(Some(precommit_cert(&keys[..3], 4, parent.hash())));
        let signers = verify_last_commit(&block, &parent, &set).unwrap();
        let mut expected: Vec<Vec<u8>> = set[..3].iter().map(|v| v.public_key.clone()).collect();
        expected.sort();
        assert_eq!(signers, expected);

        // A relayer swapping the certificate breaks the header commitment.
        let mut swapped = block.clone();
        swapped.last_commit = Some(precommit_cert(&keys[1..], 4, parent.hash()));
        assert!(verify_last_commit(&swapped, &parent, &set).is_err());

        // 2 of 4 is not a quorum; a missing or misdirected one is rejected.
        let short = with_cert(Some(precommit_cert(&keys[..2], 4, parent.hash())));
        assert!(verify_last_commit(&short, &parent, &set).is_err());
        assert!(verify_last_commit(&with_cert(None), &parent, &set).is_err());
        let wrong = with_cert(Some(precommit_cert(&keys[..3], 4, [9; 32])));
        assert!(verify_last_commit(&wrong, &parent, &set).is_err());

        // On genesis there is nothing to certify.
        let genesis = Block::genesis();
        let mut first = Block::new(Header::new(genesis.hash(), 1), vec![]);
        assert_eq!(verify_last_commit(&first, &genesis, &[]).unwrap().len(), 0);
        first.last_commit = Some(precommit_cert(&keys[..3], 1, genesis.hash()));
        first.header.last_commit_hash = first.expected_last_commit_hash();
        assert!(verify_last_commit(&first, &genesis, &set).is_err());
    }

    /// Attach the proposer's VRF seed proof (secret key `seed`) for `parent`.
    /// Seed-chain length registered for test keys.
    const TEST_CHAIN_LEN: u64 = 16;

    /// The commitment of the test producer's key (`[1u8; 32]`).
    fn test_anchor() -> [u8; 32] {
        anchor_of([1u8; 32])
    }

    fn anchor_of(seed: [u8; 32]) -> [u8; 32] {
        common::seed_reveal::RevealChain::for_key(&seed, TEST_CHAIN_LEN).anchor()
    }

    /// Give `header` the first reveal of key `seed`'s chain on `parent`.
    fn add_seed_reveal(header: &mut Header, parent: &Block, seed: [u8; 32]) {
        let reveal = common::seed_reveal::RevealChain::for_key(&seed, TEST_CHAIN_LEN)
            .reveal(TEST_CHAIN_LEN)
            .unwrap();
        header.seed_reveal = reveal.to_vec();
        header.seed = common::seed_reveal::next_seed(&parent.header.schedule_seed(), &reveal);
    }

    /// Blocks full by bytes raise the base fee even though their gas is
    /// under the target.
    #[test]
    fn base_fee_follows_bytes_as_well_as_gas() {
        let mut parent = Block::genesis();
        parent.header.base_fee = 1_000_000_000;
        let empty = next_base_fee(&parent, 30_000_000);
        assert!(empty < parent.header.base_fee);

        let tx = signed_transfer(3, 0);
        let per_tx = common::wire::encoded_len(&tx);
        let n = common::types::MAX_BLOCK_BYTES * 9 / 10 / per_tx;
        parent.extrinsics = vec![tx; n];
        parent.header.gas_used = 21_000 * n as u64;
        assert!(
            parent.header.gas_used < 15_000_000,
            "gas alone is under target"
        );
        assert!(next_base_fee(&parent, 30_000_000) > parent.header.base_fee);
    }

    #[test]
    fn block_with_unauthenticated_tx_is_invalid() {
        let parent = Block::genesis();
        let mut forged = signed_transfer(3, 0);
        forged.value = 1_000;
        let mut header = Header::new(parent.hash(), 0);
        header.state_root = TEST_ROOT;
        header.base_fee = next_base_fee(&parent, 30_000_000);
        header.extrinsics_root = compute_extrinsics_root(std::slice::from_ref(&forged));
        let key = common::crypto::SigningKey::from_seed([9u8; 32]);
        header.proposer = key.public_key();
        add_seed_reveal(&mut header, &parent, [9u8; 32]);
        header.signature = key.sign(&header.hash());
        let block = Block::new(header, vec![forged]);
        let err = validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &anchor_of([9u8; 32]),
            1,
            30_000_000,
            &|_| None,
        )
        .unwrap_err();
        assert!(err.contains("Invalid signature"), "{}", err);
    }

    /// A block over MAX_BLOCK_BYTES could not be gossiped, so its round could
    /// never complete: validators must refuse it.
    #[test]
    fn oversized_block_is_invalid() {
        let parent = Block::genesis();
        let key = common::crypto::SigningKey::from_seed([3u8; 32]);
        let mut big = Transaction::simple_transfer([0; 20], [9; 20], 1, 0, 1);
        big.payload = vec![7u8; common::types::MAX_BLOCK_BYTES + 1];
        big.sign_with(&key);
        let mut header = Header::new(parent.hash(), 0);
        header.state_root = TEST_ROOT;
        header.extrinsics_root = compute_extrinsics_root(std::slice::from_ref(&big));
        let proposer = common::crypto::SigningKey::from_seed([9u8; 32]);
        header.proposer = proposer.public_key();
        add_seed_reveal(&mut header, &parent, [9u8; 32]);
        header.signature = proposer.sign(&header.hash());
        let block = Block::new(header, vec![big]);
        let err = validate_block(
            &block,
            &parent,
            &[],
            0,
            &TEST_ROOT,
            &anchor_of([9u8; 32]),
            1,
            30_000_000,
            &|_| None,
        )
        .unwrap_err();
        assert!(err.contains("over the"), "{}", err);
    }

    /// Regression: the old Merkle construction duplicated an odd last leaf, so
    /// `[a, b, c]` and `[a, b, c, c]` had the same root.
    #[test]
    fn extrinsics_root_is_not_malleable() {
        let (a, b, c) = (
            signed_transfer(1, 0),
            signed_transfer(2, 0),
            signed_transfer(3, 0),
        );
        let three = compute_extrinsics_root(&[a.clone(), b.clone(), c.clone()]);
        let four = compute_extrinsics_root(&[a, b, c.clone(), c]);
        assert_ne!(three, four);
        assert_ne!(compute_extrinsics_root(&[]), [0u8; 32]);
    }

    /// EVM and native transactions share one ledger: the EVM used to keep its
    /// own copy of balance and nonce, so `/balance` showed a stale nonce (the
    /// next transaction failed) and EVM spending never left the native
    /// balance.
    #[test]
    fn evm_and_native_transactions_share_one_ledger() {
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let evm = EvmExecutor::with_store(
            Arc::new(crate::evm_store::ChainStoreEvmStore::new(
                chain_store.clone(),
            )),
            1,
        );
        let mut executor = BlockExecutor::new(evm, chain_store.clone());
        let key = common::crypto::SigningKey::from_seed([21u8; 32]);
        let sender = common::crypto::derive_address_from_public_key(&key.public_key());
        let funded = 10u128.pow(18);
        crate::accounts::store(&chain_store, &sender, funded, 0).unwrap();

        let tx = |nonce: u64, to: Option<[u8; 20]>, value: u64, payload: Vec<u8>| {
            let mut t = Transaction::simple_transfer(sender, [0; 20], value, nonce, 1);
            t.to = to;
            t.payload = payload;
            t.gas_limit = 100_000;
            t.max_priority_fee_per_gas = 1_000_000_000;
            t.sign_with(&key);
            t
        };
        // Contract creation (init code returning empty runtime code), a native
        // transfer, then an EVM call — consecutive nonces in one block.
        let block = Block::new(
            Header::new([0; 32], 1),
            vec![
                tx(0, None, 0, vec![0x60, 0x00, 0x60, 0x00, 0xf3]),
                tx(1, Some([9; 20]), 5, vec![]),
                tx(2, Some([7; 20]), 0, vec![0x01]),
            ],
        );
        let receipts = executor.execute_and_commit(&block).unwrap();
        for r in &receipts {
            assert!(r.success, "{:?}", r.revert_reason);
        }
        let (balance, nonce) = crate::accounts::load(&chain_store, &sender);
        assert_eq!(nonce, 3, "every transaction advances the one nonce");
        assert!(
            balance < funded - 5,
            "EVM gas is paid from the native balance"
        );
        assert_eq!(crate::accounts::load(&chain_store, &[9; 20]).0, 5);

        // The next block's EVM transaction uses the nonce `/balance` reports.
        let next = Block::new(
            Header::new([0; 32], 2),
            vec![tx(3, Some([7; 20]), 0, vec![0x02])],
        );
        let receipts = executor.execute_and_commit(&next).unwrap();
        assert!(receipts[0].success, "{:?}", receipts[0].revert_reason);
        assert_eq!(crate::accounts::load(&chain_store, &sender).1, 4);
    }

    #[test]
    fn self_transfer_does_not_mint() {
        let evm = EvmExecutor::with_store(Arc::new(InMemoryStore::default()), 1);
        let chain_store = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let key = common::crypto::SigningKey::from_seed([6u8; 32]);
        let sender = common::crypto::derive_address_from_public_key(&key.public_key());
        crate::accounts::store(&chain_store, &sender, 10u128.pow(18), 0).unwrap();

        let mut tx = Transaction::simple_transfer(sender, sender, 500, 0, 1);
        tx.sign_with(&key);
        let mut executor = BlockExecutor::new(evm, chain_store.clone());
        let block = Block::new(Header::new([0; 32], 1), vec![tx.clone()]);
        let receipts = executor.execute_and_commit(&block).unwrap();
        assert!(receipts[0].success);

        let gas = tx.gas_limit as u128 * tx.max_fee_per_gas as u128;
        assert_eq!(
            crate::accounts::load(&chain_store, &sender),
            (10u128.pow(18) - gas, 1)
        );
    }
}
