//! # Mempool Module
//!
//! This module implements the transaction pool (mempool) for the blockchain node.
//! It handles:
//! - Transaction validation (signatures, nonce, balance)
//! - Priority queue ordering (highest fee first)
//! - Per-sender transaction limits
//! - Efficient removal of included transactions
//!
//! ## Design
//! - Indexed by hash, by (sender, nonce), by priority and by age: adding,
//!   evicting and expiring are O(log n).
//! - Deduplicated by transaction hash; one transaction per (sender, nonce),
//!   replaceable by fee.
//! - A full pool admits a transaction only if it outbids the cheapest.
//! - Blocks take the highest effective tip at the block's base fee.

pub mod mev_protection;

use anyhow::{anyhow, Result};
use common::types::Transaction;
use parking_lot::Mutex;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::time::{Duration, Instant};
use tracing::{debug, info};

/// Mempool configuration
#[derive(Debug, Clone)]
pub struct MempoolConfig {
    /// Maximum number of transactions in the mempool
    pub max_capacity: usize,

    /// Maximum transactions per sender address
    pub max_per_sender: usize,

    /// Minimum fee per gas to accept transaction
    pub min_fee_per_gas: u64,

    /// Chain ID (prevents replay attacks across chains)
    pub chain_id: Option<u64>,

    /// Largest `gas_limit` a transaction may declare: the block gas limit.
    /// A transaction above it can never be included, so it would sit in the
    /// pool forever (and, at the head of the fee order, used to stop block
    /// production) without ever paying a fee.
    pub max_gas_per_tx: u64,

    /// How long a transaction may wait in the pool before it is dropped.
    pub tx_ttl: Duration,
}

/// Smallest `gas_limit` accepted: the intrinsic cost of any transaction.
pub const MIN_TX_GAS: u64 = 21_000;

impl Default for MempoolConfig {
    fn default() -> Self {
        Self {
            max_capacity: 10000,
            max_per_sender: 100,
            min_fee_per_gas: 1_000_000_000, // 1 Gwei
            chain_id: Some(1),
            max_gas_per_tx: 30_000_000,
            tx_ttl: Duration::from_secs(3 * 60 * 60),
        }
    }
}

/// Priority used for eviction: what the transaction pays per gas above the
/// base fee at best (`min(tip, max_fee)`), independent of the base fee.
fn eviction_priority(tx: &Transaction) -> u64 {
    tx.max_priority_fee_per_gas.min(tx.max_fee_per_gas)
}

/// Effective tip at `base_fee`, or `None` if the fee cap cannot pay it.
fn effective_tip(tx: &Transaction, base_fee: u64) -> Option<u64> {
    tx.effective_gas_price(base_fee)
        .map(|price| price.saturating_sub(base_fee))
}

/// `new >= old × (100 + REPLACE_BUMP_PERCENT) / 100`, rounded up.
fn bumped_enough(new: u64, old: u64) -> bool {
    let min = (old as u128 * (100 + REPLACE_BUMP_PERCENT) as u128).div_ceil(100);
    new as u128 >= min
}

/// A replacement (same sender and nonce) must raise both fees by this much,
/// so resubmitting the same nonce cannot be used to churn the pool for free.
pub const REPLACE_BUMP_PERCENT: u64 = 10;

type TxHash = [u8; 32];

#[derive(Debug, Clone)]
struct Entry {
    tx: Transaction,
    /// Insertion order: FIFO tie-break, and the age index.
    seq: u64,
    added: Instant,
}

/// The pool's indexes, all under one lock. Every operation is O(log n)
/// in the pool size, except block selection (O(n log n)).
#[derive(Default)]
struct Pool {
    by_hash: HashMap<TxHash, Entry>,
    /// sender -> nonce -> hash: one transaction per (sender, nonce).
    by_sender: HashMap<[u8; 20], BTreeMap<u64, TxHash>>,
    /// (eviction priority, newest first, hash): `first()` is evicted next.
    by_priority: BTreeSet<(u64, Reverse<u64>, TxHash)>,
    /// seq -> hash, oldest first: expiry.
    by_age: BTreeMap<u64, TxHash>,
    /// Next nonce per sender, learned from finalized blocks.
    next_nonce: HashMap<[u8; 20], u64>,
    seq: u64,
}

impl Pool {
    fn insert(&mut self, tx: Transaction, hash: TxHash, now: Instant) {
        let seq = self.seq;
        self.seq += 1;
        self.by_sender
            .entry(tx.sender)
            .or_default()
            .insert(tx.nonce, hash);
        self.by_priority
            .insert((eviction_priority(&tx), Reverse(seq), hash));
        self.by_age.insert(seq, hash);
        self.by_hash.insert(
            hash,
            Entry {
                tx,
                seq,
                added: now,
            },
        );
    }

    fn remove(&mut self, hash: &TxHash) -> Option<Entry> {
        let entry = self.by_hash.remove(hash)?;
        let tx = &entry.tx;
        if let Some(nonces) = self.by_sender.get_mut(&tx.sender) {
            nonces.remove(&tx.nonce);
            if nonces.is_empty() {
                self.by_sender.remove(&tx.sender);
                self.next_nonce.remove(&tx.sender);
            }
        }
        self.by_priority
            .remove(&(eviction_priority(tx), Reverse(entry.seq), *hash));
        self.by_age.remove(&entry.seq);
        Some(entry)
    }

    /// Remove `hash` and the sender's higher nonces, which can no longer
    /// execute (they would wait on the gap forever).
    fn remove_with_successors(&mut self, hash: &TxHash) -> usize {
        let Some(entry) = self.remove(hash) else {
            return 0;
        };
        let later: Vec<TxHash> = self
            .by_sender
            .get(&entry.tx.sender)
            .map(|n| n.range(entry.tx.nonce..).map(|(_, h)| *h).collect())
            .unwrap_or_default();
        1 + later.iter().filter(|h| self.remove(h).is_some()).count()
    }

    fn prune_expired(&mut self, now: Instant, ttl: Duration) -> usize {
        let mut removed = 0;
        while let Some((&seq, &hash)) = self.by_age.first_key_value() {
            match self.by_hash.get(&hash) {
                Some(e) if now.saturating_duration_since(e.added) < ttl => break,
                Some(_) => {
                    self.remove(&hash);
                    removed += 1;
                }
                // Not reachable (indexes change together); never loop on it.
                None => {
                    self.by_age.remove(&seq);
                }
            }
        }
        removed
    }
}

/// Transaction pool for holding pending transactions.
pub struct Mempool {
    pool: Mutex<Pool>,
    config: MempoolConfig,
    /// Registered public keys (committed state), for transactions that omit
    /// theirs. Without it such transactions are refused.
    key_resolver: Option<std::sync::Arc<common::validation::KeyResolver>>,
}

impl Mempool {
    /// Create a new mempool with the given configuration
    pub fn new(config: MempoolConfig) -> Self {
        Self {
            pool: Mutex::new(Pool::default()),
            config,
            key_resolver: None,
        }
    }

    /// Look up registered keys for transactions without `public_key`.
    pub fn set_key_resolver(&mut self, resolver: std::sync::Arc<common::validation::KeyResolver>) {
        self.key_resolver = Some(resolver);
    }

    /// Stateless checks: signature, chain ID, gas bounds and fee rules.
    fn validate_transaction(&self, tx: &Transaction) -> Result<()> {
        if tx.signature.len() != common::crypto::SIGNATURE_LEN {
            return Err(anyhow!("Invalid signature length: {}", tx.signature.len()));
        }
        // The signature is valid, binds `public_key` to `sender`, and (when
        // configured) covers the expected chain ID.
        self.verify_signer(tx)?;

        // The gas limit must fit in a block and cover intrinsic gas.
        if tx.gas_limit < MIN_TX_GAS || tx.gas_limit > self.config.max_gas_per_tx {
            return Err(anyhow!(
                "Gas limit {} outside [{}, {}]",
                tx.gas_limit,
                MIN_TX_GAS,
                self.config.max_gas_per_tx
            ));
        }
        // The gas limit covers the payload's intrinsic gas, and the tip does
        // not exceed the fee cap (both would make the block invalid).
        tx.check_fee_rules(0).map_err(|e| anyhow!(e))?;

        if tx.max_priority_fee_per_gas < self.config.min_fee_per_gas {
            return Err(anyhow!(
                "Transaction fee {} is below minimum {}",
                tx.max_priority_fee_per_gas,
                self.config.min_fee_per_gas
            ));
        }
        Ok(())
    }

    /// Authenticate the transaction: the signature over `tx.hash()` must
    /// verify under `tx.public_key`, and `sender` must be derived from it.
    fn verify_signer(&self, tx: &Transaction) -> Result<()> {
        match self.config.chain_id {
            Some(chain_id) => match &self.key_resolver {
                Some(resolve) => {
                    common::validation::verify_tx_signature_with(tx, chain_id, resolve.as_ref())?;
                }
                None => common::validation::verify_tx_signature(tx, chain_id)?,
            },
            None => {
                if !tx.verify(&tx.public_key) {
                    return Err(anyhow!("Invalid signature"));
                }
                if common::crypto::derive_address_from_public_key(&tx.public_key) != tx.sender {
                    return Err(anyhow!("Public key does not match sender"));
                }
            }
        }
        Ok(())
    }

    /// Add a transaction.
    ///
    /// - A transaction already pooled (same hash) is refused.
    /// - Same sender and nonce as a pooled one: it replaces it only if both
    ///   fees are at least [`REPLACE_BUMP_PERCENT`] higher (replace-by-fee).
    /// - A full pool evicts its lowest-priority transaction (and that
    ///   sender's later nonces) only if the new one pays more; otherwise the
    ///   new one is refused.
    /// - Transactions older than `tx_ttl` are dropped.
    pub fn add_transaction(&self, tx: Transaction) -> Result<()> {
        self.validate_transaction(&tx)?;
        let hash = tx.hash();
        let now = Instant::now();
        let mut pool = self.pool.lock();
        pool.prune_expired(now, self.config.tx_ttl);

        if pool.by_hash.contains_key(&hash) {
            return Err(anyhow!("Transaction already in mempool"));
        }
        if let Some(next) = pool.next_nonce.get(&tx.sender) {
            if tx.nonce < *next {
                return Err(anyhow!(
                    "Nonce too low: expected >= {}, got {}",
                    next,
                    tx.nonce
                ));
            }
        }

        // Replace-by-fee.
        let existing = pool
            .by_sender
            .get(&tx.sender)
            .and_then(|n| n.get(&tx.nonce))
            .copied();
        if let Some(old_hash) = existing {
            let old = &pool.by_hash[&old_hash].tx;
            if !bumped_enough(tx.max_fee_per_gas, old.max_fee_per_gas)
                || !bumped_enough(tx.max_priority_fee_per_gas, old.max_priority_fee_per_gas)
            {
                return Err(anyhow!(
                    "Replacement underpriced: raise max fee and priority fee by at least {}%",
                    REPLACE_BUMP_PERCENT
                ));
            }
            pool.remove(&old_hash);
            pool.insert(tx, hash, now);
            debug!("Replaced transaction {}", hex::encode(old_hash));
            return Ok(());
        }

        let pending = pool.by_sender.get(&tx.sender).map_or(0, |n| n.len());
        if pending >= self.config.max_per_sender {
            return Err(anyhow!(
                "Sender has reached maximum transactions limit ({})",
                self.config.max_per_sender
            ));
        }

        if pool.by_hash.len() >= self.config.max_capacity {
            let Some(&(lowest, _, victim)) = pool.by_priority.first() else {
                return Err(anyhow!("Mempool is full"));
            };
            if eviction_priority(&tx) <= lowest {
                return Err(anyhow!(
                    "Mempool is full: priority fee must exceed {} to enter",
                    lowest
                ));
            }
            let evicted = pool.remove_with_successors(&victim);
            debug!(
                "Evicted {} transaction(s) with priority fee {} to make room",
                evicted, lowest
            );
        }

        pool.insert(tx, hash, now);
        debug!(
            "Transaction added to mempool. Count: {}",
            pool.by_hash.len()
        );
        Ok(())
    }

    /// Select up to `limit` transactions for a block, without removing
    /// them, as if the block's base fee were 0. See [`Self::get_transactions_at`].
    /// The pending transaction with this hash (`Transaction::hash`).
    pub fn get(&self, hash: &TxHash) -> Option<Transaction> {
        self.pool.lock().by_hash.get(hash).map(|e| e.tx.clone())
    }

    pub fn get_transactions(&self, limit: usize) -> Vec<Transaction> {
        self.get_transactions_at(limit, 0)
    }

    /// Select up to `limit` transactions for a block with `base_fee`.
    ///
    /// Each sender's transactions are taken in nonce order from its next
    /// nonce; a gap, or a transaction whose fee cap is below `base_fee`,
    /// stops that sender. Across senders the highest effective tip
    /// (`min(tip, max_fee − base_fee)`, what the proposer earns) goes first,
    /// then the oldest. The pool is unchanged: transactions leave it when a
    /// block including them is finalized (`remove_transactions`).
    pub fn get_transactions_at(&self, limit: usize, base_fee: u64) -> Vec<Transaction> {
        let mut pool = self.pool.lock();
        pool.prune_expired(Instant::now(), self.config.tx_ttl);

        // (effective tip, oldest first, sender, nonce)
        let mut heads: BinaryHeap<(u64, Reverse<u64>, [u8; 20], u64)> = BinaryHeap::new();
        let candidate = |pool: &Pool, sender: &[u8; 20], nonce: u64| {
            let hash = pool.by_sender.get(sender)?.get(&nonce)?;
            let entry = pool.by_hash.get(hash)?;
            let tip = effective_tip(&entry.tx, base_fee)?;
            Some((tip, Reverse(entry.seq), *sender, nonce))
        };
        for (sender, nonces) in &pool.by_sender {
            let start = pool
                .next_nonce
                .get(sender)
                .copied()
                .or_else(|| nonces.keys().next().copied());
            if let Some(c) = start.and_then(|n| candidate(&pool, sender, n)) {
                heads.push(c);
            }
        }

        let mut result = Vec::with_capacity(limit.min(pool.by_hash.len()));
        while result.len() < limit {
            let Some((_, _, sender, nonce)) = heads.pop() else {
                break;
            };
            let hash = pool.by_sender[&sender][&nonce];
            result.push(pool.by_hash[&hash].tx.clone());
            if let Some(c) = nonce
                .checked_add(1)
                .and_then(|n| candidate(&pool, &sender, n))
            {
                heads.push(c);
            }
        }
        result
    }

    /// Remove transactions included in a finalized block and advance each
    /// sender's next nonce past them. Pooled transactions whose nonce is now
    /// used (e.g. a different transaction with the same nonce) are dropped.
    pub fn remove_transactions(&self, txs: &[Transaction]) {
        let mut pool = self.pool.lock();
        let mut next: HashMap<[u8; 20], u64> = HashMap::new();
        for tx in txs {
            let n = next.entry(tx.sender).or_insert(0);
            *n = (*n).max(tx.nonce.saturating_add(1));
        }
        let before = pool.by_hash.len();
        for tx in txs {
            pool.remove(&tx.hash());
        }
        for (sender, n) in next {
            let stale: Vec<TxHash> = pool
                .by_sender
                .get(&sender)
                .map(|m| m.range(..n).map(|(_, h)| *h).collect())
                .unwrap_or_default();
            for h in stale {
                pool.remove(&h);
            }
            // Remembered only while the sender has pooled transactions
            // (bounded memory); admission checks the committed nonce anyway.
            if pool.by_sender.contains_key(&sender) {
                let entry = pool.next_nonce.entry(sender).or_insert(n);
                *entry = (*entry).max(n);
            }
        }
        debug!(
            "Removed {} transactions from mempool. Remaining: {}",
            before - pool.by_hash.len(),
            pool.by_hash.len()
        );
    }

    /// Get current size of mempool
    pub fn size(&self) -> usize {
        self.pool.lock().by_hash.len()
    }

    /// Number of pooled transactions from `sender`.
    pub fn get_sender_count(&self, sender: &[u8; 20]) -> Option<usize> {
        self.pool.lock().by_sender.get(sender).map(|n| n.len())
    }

    /// Clear the entire mempool (useful for testing or chain reorgs)
    pub fn clear(&self) {
        *self.pool.lock() = Pool::default();
        info!("Mempool cleared");
    }
}

/// Initialize the mempool module (for compatibility with existing code)
pub fn init() {
    println!("Mempool initialized");
}

// ============================================================================
// MEV Integration - Private Mempool
// ============================================================================

use mev::{CommitRevealScheme, DecryptionShare, EncryptedTransaction, ThresholdEncryption};

/// Enhanced mempool with MEV protection
pub struct MevMempool {
    /// Regular mempool
    regular: Mempool,
    /// Commit-reveal scheme
    commit_reveal: CommitRevealScheme,
    /// Threshold encryption
    threshold_encryption: ThresholdEncryption,
}

impl MevMempool {
    pub fn new(regular_config: MempoolConfig, validator_pubkeys: Vec<Vec<u8>>) -> Self {
        Self {
            regular: Mempool::new(regular_config),
            commit_reveal: CommitRevealScheme::new(5, 100),
            threshold_encryption: ThresholdEncryption::new(validator_pubkeys, 2),
        }
    }

    /// Submit a transaction with commit-reveal protection
    pub fn submit_committed(
        &mut self,
        tx_hash: [u8; 32],
        secret: [u8; 32],
        sender: [u8; 20],
        nonce: u64,
        current_height: u64,
    ) -> [u8; 32] {
        self.commit_reveal
            .commit(tx_hash, secret, sender, nonce, current_height)
    }

    /// Reveal a committed transaction
    pub fn reveal_transaction(
        &mut self,
        tx: Transaction,
        secret: [u8; 32],
        commitment: [u8; 32],
        current_height: u64,
    ) -> Result<Transaction, String> {
        let revealed = self
            .commit_reveal
            .reveal(tx, secret, commitment, current_height)
            .map_err(|e| format!("{:?}", e))?;
        // Add to regular mempool after reveal
        self.regular
            .add_transaction(revealed.transaction.clone())
            .map_err(|e| format!("{:?}", e))?;
        Ok(revealed.transaction)
    }

    /// Submit an encrypted transaction
    pub fn submit_encrypted(&mut self, encrypted: EncryptedTransaction) -> Result<(), String> {
        self.threshold_encryption.submit_encrypted(encrypted)
    }

    /// Submit decryption share
    pub fn submit_decryption_share(&mut self, share: DecryptionShare) -> Result<(), String> {
        self.threshold_encryption.submit_decryption_share(share)
    }

    /// Get ready transactions (including decrypted ones) for a block with
    /// `base_fee`.
    pub fn get_all_ready_transactions(
        &mut self,
        max_count: usize,
        base_fee: u64,
    ) -> Vec<Transaction> {
        let mut all = Vec::new();

        // Get decrypted transactions
        let decrypted = self
            .threshold_encryption
            .get_decrypted_transactions(max_count);
        all.extend(decrypted);

        // Get revealed transactions
        let revealed = self
            .commit_reveal
            .get_ready_transactions(max_count - all.len());
        all.extend(revealed);

        // Get regular transactions
        let regular = self
            .regular
            .get_transactions_at(max_count.saturating_sub(all.len()), base_fee);
        all.extend(regular);

        all
    }

    /// Forward a validated transaction into the regular mempool pool.
    pub fn add_transaction(&mut self, tx: Transaction) -> Result<()> {
        self.regular.add_transaction(tx)
    }

    /// Remove included transactions from the regular pool.
    pub fn remove_transactions(&mut self, txs: &[Transaction]) {
        self.regular.remove_transactions(txs);
    }

    /// Pending transaction count (regular pool only).
    pub fn size(&self) -> usize {
        self.regular.size()
    }

    /// See `Mempool::set_key_resolver`.
    pub fn set_key_resolver(&mut self, resolver: std::sync::Arc<common::validation::KeyResolver>) {
        self.regular.set_key_resolver(resolver);
    }

    /// A pending regular transaction by hash (to rebuild compact blocks).
    pub fn get(&self, hash: &[u8; 32]) -> Option<Transaction> {
        self.regular.get(hash)
    }

    /// Snapshot of regular mempool transactions (for RPC listing).
    pub fn get_transactions(&mut self, max_count: usize) -> Vec<Transaction> {
        self.regular.get_transactions(max_count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use common::crypto::SigningKey;

    /// A correctly signed tx from the account whose key is derived from `seed`.
    fn create_test_tx(nonce: u64, fee: u64, seed: [u8; 20]) -> Transaction {
        let key = SigningKey::from_seed([seed[0]; 32]);
        let mut tx = Transaction::test_transaction([0; 20], nonce);
        tx.max_priority_fee_per_gas = fee;
        tx.chain_id = Some(1);
        tx.sign_with(&key);
        tx
    }

    #[test]
    fn rejects_forged_or_mismatched_signatures() {
        let mempool = Mempool::new(MempoolConfig::default());

        let mut forged = create_test_tx(1, 1_000_000_000, [1; 20]);
        forged.value = 1_000_000; // altered after signing
        assert!(mempool.add_transaction(forged).is_err());

        let mut wrong_sender = create_test_tx(1, 1_000_000_000, [1; 20]);
        wrong_sender.sender = [9; 20];
        assert!(mempool.add_transaction(wrong_sender).is_err());

        let mut wrong_chain = Transaction::test_transaction([0; 20], 1);
        wrong_chain.max_priority_fee_per_gas = 1_000_000_000;
        wrong_chain.chain_id = Some(2);
        wrong_chain.sign_with(&SigningKey::from_seed([1; 32]));
        assert!(mempool.add_transaction(wrong_chain).is_err());

        assert_eq!(mempool.size(), 0);
    }

    #[test]
    fn test_add_transaction() {
        let mempool = Mempool::new(MempoolConfig::default());
        let tx = create_test_tx(1, 1_000_000_000, [1; 20]);

        assert!(mempool.add_transaction(tx).is_ok());
        assert_eq!(mempool.size(), 1);
    }

    #[test]
    fn test_priority_ordering() {
        let mempool = Mempool::new(MempoolConfig::default());

        let low_fee = create_test_tx(1, 1_000_000_000, [1; 20]);
        let high_fee = create_test_tx(1, 3_000_000_000, [2; 20]);
        let mid_fee = create_test_tx(1, 2_000_000_000, [3; 20]);

        mempool.add_transaction(low_fee).unwrap();
        mempool.add_transaction(high_fee).unwrap();
        mempool.add_transaction(mid_fee).unwrap();

        let batch = mempool.get_transactions(3);
        assert_eq!(batch.len(), 3);
        assert_eq!(batch[0].max_priority_fee_per_gas, 3_000_000_000);
        assert_eq!(batch[1].max_priority_fee_per_gas, 2_000_000_000);
        assert_eq!(batch[2].max_priority_fee_per_gas, 1_000_000_000);
    }

    #[test]
    fn test_nonce_ordering() {
        let mempool = Mempool::new(MempoolConfig::default());
        let sender = [1; 20];

        // Add in nonce order
        let tx1 = create_test_tx(1, 1_000_000_000, sender);
        let tx2 = create_test_tx(2, 2_000_000_000, sender);

        mempool.add_transaction(tx1).unwrap();
        mempool.add_transaction(tx2).unwrap();

        // Both are ready, in nonce order (the higher fee does not jump ahead).
        let batch = mempool.get_transactions(2);
        assert_eq!(
            batch.iter().map(|t| t.nonce).collect::<Vec<_>>(),
            vec![1, 2]
        );
    }

    #[test]
    fn test_remove_transactions() {
        let mempool = Mempool::new(MempoolConfig::default());
        let sender = [1; 20];

        let tx1 = create_test_tx(1, 1_000_000_000, sender);
        let tx2 = create_test_tx(2, 2_000_000_000, sender);

        mempool.add_transaction(tx1.clone()).unwrap();
        mempool.add_transaction(tx2.clone()).unwrap();

        assert_eq!(mempool.size(), 2);

        let sender_addr = tx1.sender;
        mempool.remove_transactions(&[tx1]);
        assert_eq!(mempool.size(), 1);

        // Sender state should be updated
        assert_eq!(mempool.get_sender_count(&sender_addr), Some(1));
    }

    #[test]
    fn test_capacity_eviction() {
        let config = MempoolConfig {
            max_capacity: 2,
            max_per_sender: 10,
            min_fee_per_gas: 0,
            chain_id: Some(1),
            max_gas_per_tx: 30_000_000,
            ..MempoolConfig::default()
        };
        let mempool = Mempool::new(config);

        let low_fee = create_test_tx(1, 1_000_000_000, [1; 20]);
        let high_fee = create_test_tx(1, 3_000_000_000, [2; 20]);
        let medium_fee = create_test_tx(1, 2_000_000_000, [3; 20]);

        mempool.add_transaction(low_fee).unwrap();
        mempool.add_transaction(high_fee).unwrap();
        mempool.add_transaction(medium_fee).unwrap(); // Should evict low_fee

        assert_eq!(mempool.size(), 2);

        let batch = mempool.get_transactions(2);
        assert_eq!(batch[0].max_priority_fee_per_gas, 3_000_000_000);
        assert_eq!(batch[1].max_priority_fee_per_gas, 2_000_000_000);
    }

    /// Regression: selecting transactions for a block removed them from the
    /// pool, so finalizing never advanced the sender's nonce and every later
    /// transaction from that sender was stuck forever.
    #[test]
    fn selection_is_non_destructive_and_finalization_advances_nonce() {
        let mempool = Mempool::new(MempoolConfig::default());
        let tx0 = create_test_tx(0, 1_000_000_000, [1; 20]);
        mempool.add_transaction(tx0.clone()).unwrap();

        let block1 = mempool.get_transactions(10);
        assert_eq!(block1, vec![tx0.clone()]);
        assert_eq!(mempool.size(), 1, "selection must not remove");

        // The next tx arrives before block 1 is finalized.
        let tx1 = create_test_tx(1, 1_000_000_000, [1; 20]);
        mempool.add_transaction(tx1.clone()).unwrap();
        mempool.remove_transactions(&block1);
        assert_eq!(mempool.get_transactions(10), vec![tx1.clone()]);

        mempool.remove_transactions(&[tx1]);
        assert_eq!(mempool.size(), 0);
    }

    #[test]
    fn finalized_nonces_evict_stale_duplicates() {
        let mempool = Mempool::new(MempoolConfig::default());
        let a = create_test_tx(0, 1_000_000_000, [1; 20]);
        let b = create_test_tx(0, 2_000_000_000, [1; 20]); // same nonce, other tx
        mempool.add_transaction(b).unwrap();
        // `a` (never in our pool) is finalized via another node's block:
        // `b` reuses its nonce and can never execute.
        mempool.remove_transactions(&[a]);
        assert_eq!(mempool.size(), 0);
    }

    /// A signed tx with explicit fee cap and tip.
    fn tx_with_fees(nonce: u64, max_fee: u64, tip: u64, seed: u8) -> Transaction {
        let key = SigningKey::from_seed([seed; 32]);
        let mut tx = Transaction::test_transaction([0; 20], nonce);
        tx.max_fee_per_gas = max_fee;
        tx.max_priority_fee_per_gas = tip;
        tx.chain_id = Some(1);
        tx.sign_with(&key);
        tx
    }

    fn small_pool(capacity: usize) -> Mempool {
        Mempool::new(MempoolConfig {
            max_capacity: capacity,
            min_fee_per_gas: 0,
            ..MempoolConfig::default()
        })
    }

    #[test]
    fn duplicate_hash_is_refused() {
        let pool = small_pool(10);
        let tx = create_test_tx(0, 1_000_000_000, [1; 20]);
        pool.add_transaction(tx.clone()).unwrap();
        assert!(pool.add_transaction(tx).is_err());
        assert_eq!(pool.size(), 1);
    }

    #[test]
    fn replace_by_fee_needs_ten_percent_on_both_fees() {
        let pool = small_pool(10);
        let gwei = 1_000_000_000;
        let a = tx_with_fees(0, 10 * gwei, 2 * gwei, 1);
        pool.add_transaction(a).unwrap();

        // Higher tip but the same fee cap: underpriced.
        assert!(pool
            .add_transaction(tx_with_fees(0, 10 * gwei, 3 * gwei, 1))
            .is_err());
        // +10% on both: replaces.
        let b = tx_with_fees(0, 11 * gwei, 2_200_000_000, 1);
        pool.add_transaction(b.clone()).unwrap();
        assert_eq!(pool.size(), 1);
        assert_eq!(pool.get_transactions(10), vec![b]);
    }

    #[test]
    fn full_pool_refuses_cheaper_and_evicts_with_successors() {
        let pool = small_pool(3);
        let gwei = 1_000_000_000;
        // Sender 1: nonces 0 and 1 at 1 gwei; sender 2: 3 gwei.
        pool.add_transaction(tx_with_fees(0, 10 * gwei, gwei, 1))
            .unwrap();
        pool.add_transaction(tx_with_fees(1, 10 * gwei, 2 * gwei, 1))
            .unwrap();
        pool.add_transaction(tx_with_fees(0, 10 * gwei, 3 * gwei, 2))
            .unwrap();

        // Not above the cheapest (1 gwei): refused, nothing evicted.
        assert!(pool
            .add_transaction(tx_with_fees(0, 10 * gwei, gwei, 3))
            .is_err());
        assert_eq!(pool.size(), 3);

        // Pays more: evicts sender 1's nonce 0 and its now-stuck nonce 1.
        pool.add_transaction(tx_with_fees(0, 10 * gwei, 5 * gwei, 3))
            .unwrap();
        assert_eq!(pool.size(), 2);
        let picked = pool.get_transactions(10);
        assert_eq!(
            picked
                .iter()
                .map(|t| t.max_priority_fee_per_gas)
                .collect::<Vec<_>>(),
            vec![5 * gwei, 3 * gwei]
        );
    }

    #[test]
    fn transactions_expire_after_ttl() {
        let pool = Mempool::new(MempoolConfig {
            tx_ttl: Duration::from_millis(20),
            ..MempoolConfig::default()
        });
        pool.add_transaction(create_test_tx(0, 1_000_000_000, [1; 20]))
            .unwrap();
        assert_eq!(pool.get_transactions(10).len(), 1);
        std::thread::sleep(Duration::from_millis(40));
        assert!(pool.get_transactions(10).is_empty());
        assert_eq!(pool.size(), 0);
    }

    #[test]
    fn selection_uses_effective_tip_and_skips_unpayable() {
        let pool = small_pool(10);
        let gwei = 1_000_000_000;
        // A declares a huge tip but its cap leaves 1 gwei above a 9 gwei
        // base fee; B's 2 gwei tip is fully payable. C cannot pay 9 gwei.
        let a = tx_with_fees(0, 10 * gwei, 8 * gwei, 1);
        let b = tx_with_fees(0, 20 * gwei, 2 * gwei, 2);
        let c = tx_with_fees(0, 8 * gwei, 2 * gwei, 3);
        for t in [&a, &b, &c] {
            pool.add_transaction(t.clone()).unwrap();
        }
        assert_eq!(
            pool.get_transactions_at(10, 9 * gwei),
            vec![b.clone(), a.clone()]
        );
        // At base fee 0 the declared tips decide.
        assert_eq!(pool.get_transactions_at(10, 0)[0], a);
    }
}
