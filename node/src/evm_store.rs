//! Persistent EVM state backed by `ChainStore`.

use execution::evm::{EvmStore, StoredAccount};
use revm::primitives::{Bytecode, B256, U256};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
use storage::ChainStore;

const PREFIX_ACCOUNT: &[u8] = b"evm:acc:";
const PREFIX_STORAGE: &[u8] = b"evm:sto:";
const PREFIX_CODE: &[u8] = b"evm:cod:";

/// RocksDB-backed EVM store using the chain state column family.
pub struct ChainStoreEvmStore {
    chain: Arc<ChainStore>,
    /// First failed read or write; see `EvmStore::take_error`.
    error: Mutex<Option<String>>,
}

impl ChainStoreEvmStore {
    pub fn new(chain: Arc<ChainStore>) -> Self {
        Self {
            chain,
            error: Mutex::new(None),
        }
    }

    fn record(&self, what: &str, e: impl std::fmt::Display) {
        if let Ok(mut slot) = self.error.lock() {
            slot.get_or_insert_with(|| format!("EVM store {}: {}", what, e));
        }
    }

    /// A read: a database error is recorded (failing the block), not
    /// mistaken for an absent key.
    fn read(&self, key: &[u8], what: &str) -> Option<Vec<u8>> {
        match self.chain.get_state(key) {
            Ok(v) => v,
            Err(e) => {
                self.record(what, e);
                None
            }
        }
    }

    fn write<E: std::fmt::Display>(&self, what: &str, r: Result<(), E>) {
        if let Err(e) = r {
            self.record(what, e);
        }
    }

    fn key_account(address: &revm::primitives::Address) -> Vec<u8> {
        let mut k = PREFIX_ACCOUNT.to_vec();
        k.extend_from_slice(address.as_slice());
        k
    }

    fn key_storage(address: &revm::primitives::Address, slot: &U256) -> Vec<u8> {
        let mut k = PREFIX_STORAGE.to_vec();
        k.extend_from_slice(address.as_slice());
        k.extend_from_slice(slot.as_le_slice());
        k
    }

    fn key_code(code_hash: &B256) -> Vec<u8> {
        let mut k = PREFIX_CODE.to_vec();
        k.extend_from_slice(code_hash.as_slice());
        k
    }

    fn encode_account(account: &StoredAccount) -> Vec<u8> {
        let mut buf = Vec::with_capacity(65);
        buf.extend_from_slice(account.balance.as_le_slice());
        buf.extend_from_slice(&account.nonce.to_le_bytes());
        match account.code_hash {
            Some(h) => {
                buf.push(1);
                buf.extend_from_slice(h.as_slice());
            }
            None => buf.push(0),
        }
        buf
    }

    fn decode_account(bytes: &[u8]) -> Option<StoredAccount> {
        if bytes.len() < 41 {
            return None;
        }
        let balance = U256::from_le_slice(&bytes[..32]);
        let nonce = u64::from_le_bytes(bytes[32..40].try_into().ok()?);
        let code_hash = if bytes[40] == 1 && bytes.len() >= 73 {
            Some(B256::from_slice(&bytes[41..73]))
        } else {
            None
        };
        Some(StoredAccount {
            balance,
            nonce,
            code_hash,
        })
    }
}

/// One ledger: an address's balance and nonce always live in its native
/// account record (`crate::accounts`), which transfers, rewards, `/balance`
/// and the EVM all read and write. The EVM record only adds the code hash of
/// a contract. (They used to be separate copies, synced one way before each
/// EVM transaction — EVM spending never reached the native balance.)
impl EvmStore for ChainStoreEvmStore {
    fn get_account(&self, address: &revm::primitives::Address) -> Option<StoredAccount> {
        let native = self.read(address.as_slice(), "read account");
        let evm = self
            .read(&Self::key_account(address), "read account")
            .and_then(|b| Self::decode_account(&b));
        if native.is_none() && evm.is_none() {
            return None;
        }
        let (balance, nonce) = crate::accounts::decode(native.as_deref());
        Some(StoredAccount {
            balance: U256::from(balance),
            nonce,
            code_hash: evm.and_then(|a| a.code_hash),
        })
    }

    fn put_account(&self, address: revm::primitives::Address, account: StoredAccount) {
        // Native balances are u128. A larger EVM balance cannot arise from
        // u128 inputs; if it ever does, fail rather than saturate.
        let Ok(balance) = u128::try_from(account.balance) else {
            self.record("write account", "balance exceeds u128");
            return;
        };
        self.write(
            "write account",
            crate::accounts::store(&self.chain, address.as_slice(), balance, account.nonce),
        );
        if account.code_hash.is_some() {
            let r = self.chain.put_state(
                &Self::key_account(&address),
                &Self::encode_account(&StoredAccount {
                    balance: U256::ZERO,
                    nonce: 0,
                    code_hash: account.code_hash,
                }),
            );
            self.write("write code hash", r);
        }
    }

    fn get_storage(&self, address: &revm::primitives::Address, slot: &U256) -> Option<U256> {
        self.read(&Self::key_storage(address, slot), "read storage")
            .map(|b| U256::from_le_slice(&b))
    }

    fn put_storage(&self, address: revm::primitives::Address, slot: U256, value: U256) {
        let key = Self::key_storage(&address, &slot);
        // A zero slot reads the same as an absent one: delete it instead of
        // storing 32 zero bytes forever.
        let r = if value.is_zero() {
            self.chain.delete_state(&key)
        } else {
            self.chain.put_state(&key, value.as_le_slice())
        };
        self.write("write storage", r);
    }

    fn get_code(&self, code_hash: &B256) -> Option<Bytecode> {
        use revm::primitives::Bytes;
        self.read(&Self::key_code(code_hash), "read code")
            .map(|b| Bytecode::new_raw(Bytes::from(b)))
    }

    fn put_code(&self, code_hash: B256, bytecode: Bytecode) {
        let r = self
            .chain
            .put_state(&Self::key_code(&code_hash), bytecode.bytecode.as_ref());
        self.write("write code", r);
    }

    fn delete_account(&self, address: &revm::primitives::Address) {
        let r = self.chain.delete_state(&Self::key_account(address));
        self.write("delete account", r);
        let r = self.chain.delete_state(address.as_slice());
        self.write("delete account", r);
    }

    fn take_error(&self) -> Option<String> {
        self.error.lock().ok().and_then(|mut e| e.take())
    }

    fn state_root(&self) -> [u8; 32] {
        let mut hasher = Sha256::new();
        if let Ok(iter) = self.chain.iter_state() {
            let mut pairs: Vec<(Vec<u8>, Vec<u8>)> = iter.collect();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            for (k, v) in pairs {
                if k.starts_with(PREFIX_ACCOUNT)
                    || k.starts_with(PREFIX_STORAGE)
                    || k.starts_with(PREFIX_CODE)
                {
                    hasher.update(&k);
                    hasher.update(&v);
                }
            }
        }
        hasher.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use execution::evm::InMemoryStore;
    use revm::primitives::Address;
    use std::sync::Arc;
    use storage::{ChainStore, MemDb};

    #[test]
    fn chain_store_evm_roundtrip() {
        let inner = Arc::new(MemDb::new());
        let chain = Arc::new(ChainStore::new(inner));
        let store = ChainStoreEvmStore::new(chain);
        let addr = Address::from_slice(&[1u8; 20]);
        store.put_account(
            addr,
            StoredAccount {
                balance: U256::from(1000u64),
                nonce: 2,
                code_hash: None,
            },
        );
        let got = store.get_account(&addr).unwrap();
        assert_eq!(got.balance, U256::from(1000u64));
        assert_eq!(got.nonce, 2);
        assert_ne!(store.state_root(), [0u8; 32]);
    }

    #[test]
    fn zero_storage_is_deleted_and_no_error_recorded() {
        let chain = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let store = ChainStoreEvmStore::new(chain.clone());
        let addr = Address::from_slice(&[2u8; 20]);
        let slot = U256::from(7u64);
        store.put_storage(addr, slot, U256::from(5u64));
        assert_eq!(store.get_storage(&addr, &slot), Some(U256::from(5u64)));
        store.put_storage(addr, slot, U256::ZERO);
        assert_eq!(store.get_storage(&addr, &slot), None);
        assert!(chain
            .get_state(&ChainStoreEvmStore::key_storage(&addr, &slot))
            .unwrap()
            .is_none());
        assert!(store.take_error().is_none());
    }

    #[test]
    fn oversized_balance_is_an_error_not_saturated() {
        let chain = Arc::new(ChainStore::new(Arc::new(MemDb::new())));
        let store = ChainStoreEvmStore::new(chain);
        let addr = Address::from_slice(&[3u8; 20]);
        store.put_account(
            addr,
            StoredAccount {
                balance: U256::MAX,
                nonce: 0,
                code_hash: None,
            },
        );
        assert!(store.take_error().is_some());
        assert!(store.take_error().is_none(), "taken once");
    }

    #[test]
    fn in_memory_state_root() {
        // Empty stores agree on a (non-zero) root, and the root moves with state.
        let store = InMemoryStore::default();
        let empty_root = store.state_root();
        assert_eq!(empty_root, InMemoryStore::default().state_root());
        assert_ne!(empty_root, [0u8; 32]);

        store.put_account(
            Address::from_slice(&[1u8; 20]),
            StoredAccount {
                balance: U256::from(1u64),
                nonce: 0,
                code_hash: None,
            },
        );
        assert_ne!(store.state_root(), empty_root);
    }
}
