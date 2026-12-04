use crate::types::{Account, Address, Transaction};
use anyhow::{anyhow, Result};
use std::collections::HashMap;

/// Comprehensive transaction validation
pub struct TransactionValidator {
    chain_id: u64,
}

impl TransactionValidator {
    pub fn new(chain_id: u64) -> Self {
        Self { chain_id }
    }

    /// Validate transaction before accepting into mempool
    pub fn validate(&self, tx: &Transaction, state: &HashMap<Address, Account>) -> Result<()> {
        // 1. Chain ID validation (replay protection)
        if let Some(tx_chain_id) = tx.chain_id {
            if tx_chain_id != self.chain_id {
                return Err(anyhow!(
                    "Invalid chain ID: expected {}, got {}",
                    self.chain_id,
                    tx_chain_id
                ));
            }
        }

        // 2. Gas validation
        if tx.gas_limit == 0 {
            return Err(anyhow!("Gas limit cannot be zero"));
        }

        if tx.gas_limit > 30_000_000 {
            return Err(anyhow!("Gas limit too high: {}", tx.gas_limit));
        }

        if tx.max_fee_per_gas == 0 {
            return Err(anyhow!("Max fee per gas cannot be zero"));
        }

        if tx.max_priority_fee_per_gas > tx.max_fee_per_gas {
            return Err(anyhow!(
                "Max priority fee ({}) exceeds max fee ({})",
                tx.max_priority_fee_per_gas,
                tx.max_fee_per_gas
            ));
        }

        // 3. Sender account validation
        let account = state
            .get(&tx.sender)
            .ok_or_else(|| anyhow!("Sender account not found"))?;

        // 4. Nonce validation
        if tx.nonce != account.nonce {
            return Err(anyhow!(
                "Invalid nonce: expected {}, got {}",
                account.nonce,
                tx.nonce
            ));
        }

        // 5. Balance validation
        let max_cost = (tx.gas_limit as u128 * tx.max_fee_per_gas as u128).saturating_add(tx.value);
        if account.balance < max_cost {
            return Err(anyhow!(
                "Insufficient balance: has {}, needs {}",
                account.balance,
                max_cost
            ));
        }

        // 6. Signature validation
        // Note: Signature verification is done separately with public key

        Ok(())
    }

    /// Validate transaction for inclusion in block (additional checks)
    pub fn validate_for_block(&self, tx: &Transaction, base_fee: u64) -> Result<()> {
        // Check if transaction can pay base fee
        if tx.max_fee_per_gas < base_fee {
            return Err(anyhow!(
                "Max fee per gas ({}) below base fee ({})",
                tx.max_fee_per_gas,
                base_fee
            ));
        }

        Ok(())
    }

    /// Calculate effective gas price for transaction
    pub fn effective_gas_price(tx: &Transaction, base_fee: u64) -> u64 {
        let max_priority_fee = tx.max_priority_fee_per_gas;
        let max_fee = tx.max_fee_per_gas;

        // Effective priority fee is min of max_priority_fee and (max_fee - base_fee)
        let priority_fee = max_priority_fee.min(max_fee.saturating_sub(base_fee));

        base_fee + priority_fee
    }
}

/// Authenticate a transaction (ML-DSA-65 signature by `tx.public_key`).
///
/// The signature must be over `tx.hash()` by `tx.public_key`, and `sender` must
/// be the address derived from that key. `chain_id` is required, because a tx
/// without one could be replayed on another chain.
///
/// Every executor branch (native, EVM, WASM, governance) must call this before
/// trusting `tx.sender`.
pub fn verify_tx_signature(tx: &Transaction, expected_chain_id: u64) -> Result<()> {
    verify_tx_signature_with(tx, expected_chain_id, &|_| None)
}

/// Looks up an account's registered public key in committed state.
pub type KeyResolver = dyn Fn(&Address) -> Option<Vec<u8>> + Send + Sync;

/// `verify_tx_signature`, for transactions that may omit their public key.
///
/// The first transaction an account sends carries its ML-DSA public key
/// (1,952 bytes), and executing it registers the key on-chain. Later
/// transactions may leave `public_key` empty. Their signature is then
/// checked against the registered key from `resolve`, which saves about
/// 36% of a transfer's size. The signed hash length-prefixes `public_key`,
/// so a transaction signed without the key cannot be turned into one with
/// it, or the reverse.
pub fn verify_tx_signature_with(
    tx: &Transaction,
    expected_chain_id: u64,
    resolve: &(dyn Fn(&Address) -> Option<Vec<u8>> + Sync),
) -> Result<()> {
    match tx.chain_id {
        Some(id) if id == expected_chain_id => {}
        other => {
            return Err(anyhow!(
                "Invalid chain ID: expected {}, got {:?}",
                expected_chain_id,
                other
            ))
        }
    }

    let registered;
    let key: &[u8] = if tx.public_key.is_empty() {
        registered = resolve(&tx.sender).ok_or_else(|| {
            anyhow!("sender has no registered public key yet: include public_key in its first transaction")
        })?;
        &registered
    } else {
        &tx.public_key
    };

    if crate::crypto::derive_address_from_public_key(key) != tx.sender {
        return Err(anyhow!("Public key does not match sender"));
    }

    if !signature_ok(tx, key) {
        return Err(anyhow!("Invalid signature"));
    }

    Ok(())
}

/// Signature checks already done, so a transaction is verified once per node
/// instead of at RPC submit, mempool admission, gossip validation, proposal
/// validation and execution. Keyed by a hash of the signed message *and* the
/// signature, so a transaction re-signed (or tampered) never hits the cache.
struct VerifiedCache {
    set: std::collections::HashSet<[u8; 32]>,
    order: std::collections::VecDeque<[u8; 32]>,
}

const VERIFIED_CACHE_CAP: usize = 200_000;

static VERIFIED: std::sync::Mutex<Option<VerifiedCache>> = std::sync::Mutex::new(None);

fn cache_key(tx: &Transaction) -> [u8; 32] {
    let mut buf = Vec::with_capacity(32 + tx.signature.len());
    buf.extend_from_slice(&tx.hash());
    buf.extend_from_slice(&tx.signature);
    crate::crypto::hash(&buf)
}

fn signature_ok(tx: &Transaction, public_key: &[u8]) -> bool {
    let key = cache_key(tx);
    {
        let guard = VERIFIED.lock().unwrap_or_else(|p| p.into_inner());
        if guard.as_ref().is_some_and(|c| c.set.contains(&key)) {
            return true;
        }
    }
    if !tx.verify(public_key) {
        return false;
    }
    let mut guard = VERIFIED.lock().unwrap_or_else(|p| p.into_inner());
    let cache = guard.get_or_insert_with(|| VerifiedCache {
        set: std::collections::HashSet::new(),
        order: std::collections::VecDeque::new(),
    });
    if cache.set.insert(key) {
        cache.order.push_back(key);
        if cache.order.len() > VERIFIED_CACHE_CAP {
            if let Some(old) = cache.order.pop_front() {
                cache.set.remove(&old);
            }
        }
    }
    true
}

#[cfg(test)]
mod signature_tests {
    use super::*;
    use crate::crypto::SigningKey;

    fn signed_tx(key: &SigningKey, chain_id: Option<u64>) -> Transaction {
        let public_key = key.public_key();
        let sender = crate::crypto::derive_address_from_public_key(&public_key);
        let mut tx = Transaction::simple_transfer(sender, [2u8; 20], 5, 0, 1);
        tx.chain_id = chain_id;
        tx.public_key = public_key;
        tx.signature = key.sign(&tx.hash());
        tx
    }

    #[test]
    fn cached_signature_does_not_cover_a_tampered_one() {
        let key = SigningKey::from_seed([42u8; 32]);
        let tx = signed_tx(&key, Some(1));
        assert!(verify_tx_signature(&tx, 1).is_ok()); // now cached
        let mut forged = tx.clone();
        forged.signature[0] ^= 1;
        assert!(verify_tx_signature(&forged, 1).is_err());
        let mut changed = tx.clone();
        changed.value += 1; // different message, same signature
        assert!(verify_tx_signature(&changed, 1).is_err());
        assert!(verify_tx_signature(&tx, 1).is_ok());
    }

    #[test]
    fn accepts_valid_signature() {
        let key = SigningKey::from_seed([3u8; 32]);
        let tx = signed_tx(&key, Some(1));
        assert!(verify_tx_signature(&tx, 1).is_ok());
    }

    #[test]
    fn rejects_forged_sender() {
        let key = SigningKey::from_seed([3u8; 32]);
        let mut tx = signed_tx(&key, Some(1));
        tx.sender = [9u8; 20];
        tx.signature = key.sign(&tx.hash());
        assert!(verify_tx_signature(&tx, 1).is_err());
    }

    #[test]
    fn rejects_bad_signature_and_missing_key() {
        let key = SigningKey::from_seed([3u8; 32]);
        let mut tx = signed_tx(&key, Some(1));
        tx.signature[0] ^= 0xFF;
        assert!(verify_tx_signature(&tx, 1).is_err());

        // Swapping in another key breaks the sender binding even if it signs.
        let other = SigningKey::from_seed([4u8; 32]);
        let mut swapped = signed_tx(&key, Some(1));
        swapped.public_key = other.public_key();
        swapped.signature = other.sign(&swapped.hash());
        assert!(verify_tx_signature(&swapped, 1).is_err());
    }

    #[test]
    fn signature_does_not_survive_chain_id_stripping() {
        // Old encoding: dropping chain_id and appending its 8 bytes to the
        // payload produced the same hash, so the signature stayed valid.
        let key = SigningKey::from_seed([3u8; 32]);
        let tx = signed_tx(&key, Some(1));
        let mut stripped = tx.clone();
        stripped.chain_id = None;
        stripped.payload.extend_from_slice(&1u64.to_le_bytes());
        assert_ne!(tx.hash(), stripped.hash());
        assert!(!stripped.verify(&tx.public_key));
    }

    #[test]
    fn rejects_wrong_or_missing_chain_id() {
        let key = SigningKey::from_seed([3u8; 32]);
        assert!(verify_tx_signature(&signed_tx(&key, Some(2)), 1).is_err());
    }

    #[test]
    fn a_registered_key_may_be_omitted() {
        let key = SigningKey::from_seed([6u8; 32]);
        let mut tx = Transaction::simple_transfer([0; 20], [1; 20], 7, 3, 1);
        tx.sign_with(&key);
        let sender = tx.sender;
        // Signed without the key (the client knows it is registered).
        let mut bare = tx.clone();
        bare.public_key = Vec::new();
        bare.signature = key.sign(&bare.hash());
        let pk = key.public_key();
        let registered = move |a: &Address| (*a == sender).then(|| pk.clone());
        assert!(verify_tx_signature_with(&bare, 1, &registered).is_ok());
        // Unregistered sender: refused, with a clear reason.
        assert!(verify_tx_signature(&bare, 1).is_err());
        // The full-key signature does not carry over to the bare form.
        let mut stripped = tx.clone();
        stripped.public_key = Vec::new();
        assert!(verify_tx_signature_with(&stripped, 1, &registered).is_err());
        // Another account's registered key does not authenticate it.
        let other = SigningKey::from_seed([8u8; 32]).public_key();
        assert!(verify_tx_signature_with(&bare, 1, &move |_| Some(other.clone())).is_err());
        assert!(verify_tx_signature(&signed_tx(&key, None), 1).is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Account;

    fn create_test_account(balance: u64, nonce: u64) -> Account {
        Account {
            balance: balance as u128,
            nonce,
        }
    }

    fn create_test_tx(nonce: u64, gas_limit: u64, max_fee: u64, value: u64) -> Transaction {
        Transaction {
            sender: [1; 20],
            nonce,
            public_key: Vec::new(),
            payload: vec![],
            signature: vec![0; crate::crypto::SIGNATURE_LEN],
            gas_limit,
            max_fee_per_gas: max_fee,
            max_priority_fee_per_gas: max_fee / 10,
            chain_id: Some(1),
            to: Some([2; 20]),
            value: value.into(),
        }
    }

    #[test]
    fn test_valid_transaction() {
        let validator = TransactionValidator::new(1);
        let mut state = HashMap::new();
        state.insert([1; 20], create_test_account(100_000_000_000, 0));

        let tx = create_test_tx(0, 21_000, 1_000_000, 100);
        assert!(validator.validate(&tx, &state).is_ok());
    }

    #[test]
    fn test_invalid_nonce() {
        let validator = TransactionValidator::new(1);
        let mut state = HashMap::new();
        state.insert([1; 20], create_test_account(1_000_000_000, 5));

        let tx = create_test_tx(0, 21_000, 1_000_000, 100);
        assert!(validator.validate(&tx, &state).is_err());
    }

    #[test]
    fn test_insufficient_balance() {
        let validator = TransactionValidator::new(1);
        let mut state = HashMap::new();
        state.insert([1; 20], create_test_account(1000, 0));

        let tx = create_test_tx(0, 21_000, 1_000_000, 100);
        assert!(validator.validate(&tx, &state).is_err());
    }

    #[test]
    fn test_invalid_chain_id() {
        let validator = TransactionValidator::new(1);
        let mut state = HashMap::new();
        state.insert([1; 20], create_test_account(1_000_000_000, 0));

        let mut tx = create_test_tx(0, 21_000, 1_000_000, 100);
        tx.chain_id = Some(999);
        assert!(validator.validate(&tx, &state).is_err());
    }

    #[test]
    fn test_effective_gas_price() {
        let tx = create_test_tx(0, 21_000, 1_000_000_000, 0);
        let base_fee = 900_000_000;

        let effective = TransactionValidator::effective_gas_price(&tx, base_fee);
        // Should be base_fee + min(priority_fee, max_fee - base_fee)
        // = 900_000_000 + min(100_000_000, 100_000_000) = 1_000_000_000
        assert_eq!(effective, 1_000_000_000);
    }
}

// Add after the existing code

// =============================================================================
// Transaction Type Validation (EIP-2718)
// =============================================================================

/// Transaction type as defined in EIP-2718
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionType {
    /// Legacy transaction (pre-EIP-2718)
    Legacy = 0x00,
    /// EIP-2930: Access list transaction
    AccessList = 0x01,
    /// EIP-1559: Dynamic fee transaction
    DynamicFee = 0x02,
}

impl TransactionType {
    pub fn from_byte(byte: u8) -> Option<Self> {
        match byte {
            0x00 => Some(Self::Legacy),
            0x01 => Some(Self::AccessList),
            0x02 => Some(Self::DynamicFee),
            _ => None,
        }
    }

    pub fn to_byte(&self) -> u8 {
        *self as u8
    }
}

impl TransactionValidator {
    /// Validate transaction based on its type
    pub fn validate_by_type(
        &self,
        tx: &Transaction,
        tx_type: TransactionType,
        access_list: &[(Address, Vec<[u8; 32]>)],
    ) -> Result<()> {
        match tx_type {
            TransactionType::Legacy => {
                // Legacy: no additional validation
                Ok(())
            }
            TransactionType::AccessList => {
                // EIP-2930: Validate access list
                self.validate_access_list(access_list)
            }
            TransactionType::DynamicFee => {
                // EIP-1559: Additional validation
                if tx.max_fee_per_gas == 0 {
                    return Err(anyhow!("Max fee per gas cannot be zero for EIP-1559 tx"));
                }
                if tx.max_priority_fee_per_gas == 0 {
                    return Err(anyhow!("Max priority fee cannot be zero for EIP-1559 tx"));
                }
                Ok(())
            }
        }
    }

    /// Validate access list (EIP-2930)
    fn validate_access_list(&self, access_list: &[(Address, Vec<[u8; 32]>)]) -> Result<()> {
        for (address, storage_keys) in access_list {
            if address.len() != 20 {
                return Err(anyhow!("Invalid address in access list"));
            }

            for key in storage_keys {
                if key.len() != 32 {
                    return Err(anyhow!("Invalid storage key in access list"));
                }
            }
        }
        Ok(())
    }

    /// Validate transaction gas price against EIP-1559 rules
    pub fn validate_eip1559_gas(&self, tx: &Transaction, base_fee: u64) -> Result<()> {
        if tx.max_fee_per_gas < base_fee {
            return Err(anyhow!(
                "Max fee per gas ({}) below base fee ({})",
                tx.max_fee_per_gas,
                base_fee
            ));
        }

        if tx.max_priority_fee_per_gas > tx.max_fee_per_gas {
            return Err(anyhow!(
                "Max priority fee ({}) exceeds max fee ({})",
                tx.max_priority_fee_per_gas,
                tx.max_fee_per_gas
            ));
        }

        Ok(())
    }
}
