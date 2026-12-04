//! Unified transaction pool: MEV-protected mempool + account abstraction bundler.

use common::types::Transaction;
use execution::account_abstraction::{AccountAbstractionExecutor, UserOperation};
use mempool::{MempoolConfig, MevMempool};
use mev::{DecryptionShare, EncryptedTransaction};
use parking_lot::Mutex;
use std::sync::Arc;

const AA_MAX_BUNDLE: usize = 32;

/// How far ahead of its on-chain nonce a sender may queue transactions.
pub const MAX_NONCE_AHEAD: u64 = 100;

/// Committed `(balance, nonce)` of an account.
pub type AccountReader = Arc<dyn Fn(&[u8; 20]) -> (u128, u64) + Send + Sync>;

pub struct TxPool {
    mev: Arc<Mutex<MevMempool>>,
    aa: Arc<Mutex<AccountAbstractionExecutor>>,
    /// When set, admission checks the sender's committed balance and nonce.
    accounts: Option<AccountReader>,
    key_resolver: Option<Arc<common::validation::KeyResolver>>,
}

impl TxPool {
    pub fn new(config: MempoolConfig, validator_pubkeys: Vec<Vec<u8>>) -> Self {
        Self {
            mev: Arc::new(Mutex::new(MevMempool::new(config, validator_pubkeys))),
            aa: Arc::new(Mutex::new(AccountAbstractionExecutor::new(AA_MAX_BUNDLE))),
            accounts: None,
            key_resolver: None,
        }
    }

    /// Check admissions against committed account state.
    pub fn with_account_reader(mut self, accounts: AccountReader) -> Self {
        self.accounts = Some(accounts);
        self
    }

    /// Registered public keys, for transactions that omit theirs.
    pub fn with_key_resolver(self, resolver: Arc<common::validation::KeyResolver>) -> Self {
        self.mev.lock().set_key_resolver(resolver.clone());
        Self {
            key_resolver: Some(resolver),
            ..self
        }
    }

    /// Authenticate `tx` (resolving an omitted public key), as admission
    /// will. For a clear error at RPC submission.
    pub fn verify_signature(&self, tx: &Transaction, chain_id: u64) -> Result<(), String> {
        match &self.key_resolver {
            Some(resolve) => {
                common::validation::verify_tx_signature_with(tx, chain_id, resolve.as_ref())
            }
            None => common::validation::verify_tx_signature(tx, chain_id),
        }
        .map_err(|e| e.to_string())
    }

    /// Reject what can never execute: a nonce already used or too far
    /// ahead, or a sender that cannot afford `value + gas_limit × max_fee`.
    /// Without this, fresh keypairs with no balance could fill the pool (and
    /// evict paying transactions) with a fee they would never pay.
    ///
    /// Checked per transaction against committed state; a sender's other
    /// pending transactions are not subtracted, so the bound is loose, but
    /// a sender with no funds is always refused.
    fn check_account(&self, tx: &Transaction) -> Result<(), String> {
        let Some(accounts) = &self.accounts else {
            return Ok(());
        };
        let (balance, nonce) = accounts(&tx.sender);
        if tx.nonce < nonce {
            return Err(format!(
                "Nonce too low: account nonce is {}, got {}",
                nonce, tx.nonce
            ));
        }
        if tx.nonce > nonce.saturating_add(MAX_NONCE_AHEAD) {
            return Err(format!(
                "Nonce too far ahead: account nonce is {}, got {} (max {} ahead)",
                nonce, tx.nonce, MAX_NONCE_AHEAD
            ));
        }
        let cost = (tx.gas_limit as u128 * tx.max_fee_per_gas as u128).saturating_add(tx.value);
        if balance < cost {
            return Err(format!(
                "Insufficient balance: need {} (value + gas limit × max fee), have {}",
                cost, balance
            ));
        }
        Ok(())
    }

    pub fn add_transaction(&self, tx: Transaction) -> Result<(), String> {
        // WASM contracts were removed before mainnet (unmetered, no memory
        // limits). Say so, rather than run the payload as EVM init code.
        if tx.payload.starts_with(b"WASM:") || tx.payload.starts_with(b"WASMDEPLOY:") {
            return Err("WASM contracts are not supported; deploy an EVM contract instead".into());
        }
        self.check_account(&tx)?;
        self.mev
            .lock()
            .add_transaction(tx)
            .map_err(|e| e.to_string())
    }

    pub fn remove_transactions(&self, txs: &[Transaction]) {
        self.mev.lock().remove_transactions(txs);
    }

    /// A pending transaction by hash, for rebuilding compact blocks from
    /// gossip (`network::compact`).
    pub fn get(&self, hash: &[u8; 32]) -> Option<Transaction> {
        self.mev.lock().get(hash)
    }

    pub fn size(&self) -> usize {
        self.mev.lock().size() + self.aa.lock().pending_operations()
    }

    pub fn mempool_snapshot(&self, max: usize) -> Vec<Transaction> {
        self.mev.lock().get_transactions(max)
    }

    /// Transactions ready for a block with `base_fee`: AA bundles first, then
    /// the MEV-ready pool, by effective tip.
    pub fn get_transactions_for_block(&self, max: usize, base_fee: u64) -> Vec<Transaction> {
        let mut out = Vec::new();
        if max == 0 {
            return out;
        }
        {
            let mut aa = self.aa.lock();
            out.extend(aa.get_bundled_transactions(max));
        }
        let remaining = max.saturating_sub(out.len());
        if remaining > 0 {
            out.extend(
                self.mev
                    .lock()
                    .get_all_ready_transactions(remaining, base_fee),
            );
        }
        out
    }

    pub fn submit_user_operation(&self, op: UserOperation) -> Result<[u8; 32], String> {
        let hash = op.hash();
        self.aa
            .lock()
            .submit_operation(op)
            .map_err(|e| e.to_string())?;
        Ok(hash)
    }

    pub fn pending_user_operations(&self) -> usize {
        self.aa.lock().pending_operations()
    }

    pub fn submit_committed(
        &self,
        tx_hash: [u8; 32],
        secret: [u8; 32],
        sender: [u8; 20],
        nonce: u64,
        current_height: u64,
    ) -> [u8; 32] {
        self.mev
            .lock()
            .submit_committed(tx_hash, secret, sender, nonce, current_height)
    }

    pub fn reveal_transaction(
        &self,
        tx: Transaction,
        secret: [u8; 32],
        commitment: [u8; 32],
        current_height: u64,
    ) -> Result<Transaction, String> {
        self.mev
            .lock()
            .reveal_transaction(tx, secret, commitment, current_height)
    }

    pub fn submit_encrypted(&self, encrypted: EncryptedTransaction) -> Result<(), String> {
        self.mev.lock().submit_encrypted(encrypted)
    }

    pub fn submit_decryption_share(&self, share: DecryptionShare) -> Result<(), String> {
        self.mev.lock().submit_decryption_share(share)
    }
}
