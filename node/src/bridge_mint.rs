//! Bridge mints and burns as consensus transactions.
//!
//! **ETH → Nebula.** Tokens locked on Ethereum are minted here only by a
//! `bridge_mint` transaction that carries attestations from at least
//! `threshold` distinct relayers of the current relayer set. Each relayer
//! signs [`attestation_message`] (Nebula chain id, Ethereum chain id, bridge
//! contract, lock `messageId`, ETH tx hash, recipient, amount) after checking
//! the lock on Ethereum itself. Every node verifies the attestations while
//! applying the block, and the lock's `messageId` is recorded in consensus
//! state, so each lock mints once — even several locks in one Ethereum
//! transaction — and no single relayer (or RPC node) can mint on its own.
//! Mints are capped per window of blocks (`mint_limit`), so a compromised
//! relayer majority can only mint so much before governance reacts.
//!
//! **Nebula → ETH.** A `bridge_burn` transaction (`to: None`, amount in
//! `tx.value`) burns the tokens and records an unlock request — sequential
//! id, sender, the Ethereum recipient from the signed payload, amount — in
//! consensus state. Relayers read the finalized records and confirm them on
//! `Bridge.sol`. A burn may not exceed what the bridge has minted, so the
//! contract can always pay.
//!
//! The relayer set, threshold, contract binding and limits are seeded from
//! genesis and can be replaced by a passed `parameter_change` proposal with
//! key `bridge_config` (see `governance_store`).
//!
//! Mint payload (JSON, signed and fee-paying like any transaction — anyone
//! may submit it once it has enough attestations):
//!
//! ```json
//! {"action": "bridge_mint", "message_id": 7, "eth_tx_hash": "0x…32 bytes",
//!  "recipient": "0x…20 bytes", "amount": "<u128 wei>",
//!  "attestations": [{"relayer": "<hex ed25519 pk>", "signature": "<hex>"}]}
//! ```

pub use common::bridge::{
    attest, attestation_message, decode_fixed, is_bridge_burn_payload, parse_burn,
    parse_mint as parse, verify_attestations, Attestation, BridgeConfig, BridgeMint, BurnRecord,
    EthBridgeId, EthLock, BRIDGE_MINT_DOMAIN,
};
use std::sync::Arc;
use storage::trie::PatriciaTrie;
use storage::ChainStore;
use tokio::sync::Mutex;

/// Trie key holding the relayer set and threshold (seeded from genesis).
pub const BRIDGE_CONFIG_KEY: &[u8] = b"bridge_config";
/// Flat-state prefix for minted locks: prefix ‖ bridge (20) ‖ messageId (8 BE).
pub const MINTED_PREFIX: &[u8] = b"bridge:minted:v2:";
/// Flat-state key for the amount minted and not yet burned.
pub const TOTAL_MINTED_KEY: &[u8] = b"bridge:total_minted";
/// Flat-state key of the current rate-limit window: start (u64) ‖ minted (u128).
pub const MINT_WINDOW_KEY: &[u8] = b"bridge:mint_window";
/// Flat-state key of the next burn id (u64 LE; burns start at 1).
pub const NEXT_BURN_ID_KEY: &[u8] = b"bridge:next_burn_id";
/// Flat-state prefix of burn records: prefix ‖ id (8 BE).
pub const BURN_PREFIX: &[u8] = b"bridge:burn:";

pub fn is_bridge_mint_payload(payload: &[u8]) -> bool {
    payload.first() == Some(&b'{')
        && serde_json::from_slice::<serde_json::Value>(payload)
            .ok()
            .and_then(|v| v.get("action")?.as_str().map(|a| a == "bridge_mint"))
            .unwrap_or(false)
}

pub async fn load_config(trie: &Arc<Mutex<PatriciaTrie>>) -> Option<BridgeConfig> {
    let data = trie.lock().await.get(BRIDGE_CONFIG_KEY).ok()??;
    serde_json::from_slice(&data).ok()
}

/// Replace the bridge config (genesis or a passed governance proposal).
pub async fn store_config(
    trie: &Arc<Mutex<PatriciaTrie>>,
    config: &BridgeConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    config.validate()?;
    trie.lock()
        .await
        .insert(BRIDGE_CONFIG_KEY, &serde_json::to_vec(config)?)?;
    Ok(())
}

pub fn minted_key(bridge: &[u8; 20], message_id: u64) -> Vec<u8> {
    [
        MINTED_PREFIX,
        bridge.as_slice(),
        message_id.to_be_bytes().as_slice(),
    ]
    .concat()
}

pub fn already_minted(chain_store: &ChainStore, bridge: &[u8; 20], message_id: u64) -> bool {
    matches!(
        chain_store.get_state(&minted_key(bridge, message_id)),
        Ok(Some(_))
    )
}

fn read_u128(chain_store: &ChainStore, key: &[u8]) -> u128 {
    chain_store
        .get_state(key)
        .ok()
        .flatten()
        .and_then(|b| <[u8; 16]>::try_from(b.as_slice()).ok())
        .map(u128::from_le_bytes)
        .unwrap_or(0)
}

pub fn total_minted(chain_store: &ChainStore) -> u128 {
    read_u128(chain_store, TOTAL_MINTED_KEY)
}

/// Minted so far in the window containing `height`, and that window's start.
fn window_usage(chain_store: &ChainStore, config: &BridgeConfig, height: u64) -> (u64, u128) {
    let start = height - height % config.limit_window_blocks.max(1);
    let stored = chain_store
        .get_state(MINT_WINDOW_KEY)
        .ok()
        .flatten()
        .filter(|b| b.len() == 24);
    match stored {
        Some(b) => {
            let mut s = [0u8; 8];
            s.copy_from_slice(&b[..8]);
            let mut m = [0u8; 16];
            m.copy_from_slice(&b[8..]);
            if u64::from_le_bytes(s) == start {
                (start, u128::from_le_bytes(m))
            } else {
                (start, 0)
            }
        }
        None => (start, 0),
    }
}

/// Apply a `bridge_mint` transaction (already authenticated by the executor).
/// Mints new tokens to the recipient; any failure leaves state unchanged.
pub async fn apply(
    trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    tx: &common::types::Transaction,
    height: u64,
) -> Result<u128, String> {
    let (mint, lock) = parse(&tx.payload)?;
    let chain_id = tx.chain_id.ok_or("transaction has no chain id")?;
    let config = load_config(trie)
        .await
        .ok_or("bridge is not configured in genesis")?;
    let bridge = config.eth_side()?;
    verify_attestations(&config, chain_id, &mint.attestations, &lock)?;
    if already_minted(chain_store, &bridge.address, lock.message_id) {
        return Err("ETH lock already minted".into());
    }

    let amount = lock.amount;
    let window = if config.mint_limit > 0 {
        let (start, used) = window_usage(chain_store, &config, height);
        let used = used
            .checked_add(amount)
            .filter(|u| *u <= config.mint_limit)
            .ok_or("bridge mint limit for this window reached; retry in a later window")?;
        Some((start, used))
    } else {
        None
    };
    let total = total_minted(chain_store)
        .checked_add(amount)
        .ok_or("bridge total overflow")?;
    let (balance, nonce) = crate::accounts::load(chain_store, &lock.recipient);
    let balance = balance.checked_add(amount).ok_or("balance overflow")?;

    let put = |k: &[u8], v: &[u8]| chain_store.put_state(k, v).map_err(|e| e.to_string());
    crate::accounts::store(chain_store, &lock.recipient, balance, nonce)
        .map_err(|e| e.to_string())?;
    put(&minted_key(&bridge.address, lock.message_id), &[1u8])?;
    put(TOTAL_MINTED_KEY, &total.to_le_bytes())?;
    if let Some((start, used)) = window {
        put(
            MINT_WINDOW_KEY,
            &[
                start.to_le_bytes().as_slice(),
                used.to_le_bytes().as_slice(),
            ]
            .concat(),
        )?;
    }
    Ok(amount)
}

pub fn burn_key(id: u64) -> Vec<u8> {
    [BURN_PREFIX, id.to_be_bytes().as_slice()].concat()
}

pub fn next_burn_id(chain_store: &ChainStore) -> u64 {
    chain_store
        .get_state(NEXT_BURN_ID_KEY)
        .ok()
        .flatten()
        .and_then(|b| <[u8; 8]>::try_from(b.as_slice()).ok())
        .map(u64::from_le_bytes)
        .unwrap_or(1)
}

pub fn load_burn(chain_store: &ChainStore, id: u64) -> Option<BurnRecord> {
    let data = chain_store.get_state(&burn_key(id)).ok()??;
    serde_json::from_slice(&data).ok()
}

/// Apply a `bridge_burn` transaction (already authenticated, fee charged and
/// nonce consumed by the executor): take `tx.value` from the sender, burn it
/// and record the unlock request. Any failure leaves state unchanged.
pub fn apply_burn(
    chain_store: &ChainStore,
    tx: &common::types::Transaction,
    height: u64,
) -> Result<BurnRecord, String> {
    let eth_recipient = parse_burn(&tx.payload).ok_or("bad bridge_burn: needs eth_recipient")?;
    let amount = tx.value;
    if amount == 0 {
        return Err("bridge_burn needs a value".into());
    }
    let outstanding = total_minted(chain_store);
    if amount > outstanding {
        return Err(format!(
            "bridge can return at most {} wei (minted and not yet burned)",
            outstanding
        ));
    }
    let (balance, nonce) = crate::accounts::load(chain_store, &tx.sender);
    let balance = balance
        .checked_sub(amount)
        .ok_or("insufficient balance to burn")?;
    let id = next_burn_id(chain_store);
    let record = BurnRecord {
        id,
        nebula_tx_hash: format!("0x{}", hex::encode(tx.hash())),
        sender: format!("0x{}", hex::encode(tx.sender)),
        eth_recipient: format!("0x{}", hex::encode(eth_recipient)),
        amount,
        nonce: tx.nonce,
        height,
    };
    let data = serde_json::to_vec(&record).map_err(|e| e.to_string())?;

    let put = |k: &[u8], v: &[u8]| chain_store.put_state(k, v).map_err(|e| e.to_string());
    crate::accounts::store(chain_store, &tx.sender, balance, nonce).map_err(|e| e.to_string())?;
    put(TOTAL_MINTED_KEY, &(outstanding - amount).to_le_bytes())?;
    put(&burn_key(id), &data)?;
    put(NEXT_BURN_ID_KEY, &(id + 1).to_le_bytes())?;
    Ok(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relayer(seed: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
    }

    const ETH_BRIDGE: [u8; 20] = [9u8; 20];

    fn bridge_id() -> EthBridgeId {
        EthBridgeId {
            chain_id: 11155111,
            address: ETH_BRIDGE,
        }
    }

    fn lock(message_id: u64, amount: u128) -> EthLock {
        EthLock {
            message_id,
            eth_tx_hash: [3u8; 32],
            recipient: [7u8; 20],
            amount,
        }
    }

    fn mint_tx(
        signers: &[&ed25519_dalek::SigningKey],
        lock: EthLock,
    ) -> common::types::Transaction {
        let attestations = signers
            .iter()
            .map(|k| attest(k, 1, &bridge_id(), &lock))
            .collect();
        let key = relayer(99);
        let mut tx = common::types::Transaction::simple_transfer([0; 20], [0; 20], 0, 0, 1);
        tx.to = None;
        tx.payload = BridgeMint::new(&lock, attestations).to_payload();
        tx.sign_with(&key);
        tx
    }

    async fn setup(threshold: u32, mint_limit: u128) -> (Arc<Mutex<PatriciaTrie>>, ChainStore) {
        let inner = Arc::new(storage::MemDb::new());
        let chain_store = ChainStore::new(inner.clone());
        let trie = Arc::new(Mutex::new(PatriciaTrie::new(inner).unwrap()));
        let config = BridgeConfig {
            relayers: (1u8..=3)
                .map(|i| hex::encode(relayer(i).verifying_key().to_bytes()))
                .collect(),
            threshold,
            eth_chain_id: 11155111,
            eth_bridge: format!("0x{}", hex::encode(ETH_BRIDGE)),
            mint_limit,
            limit_window_blocks: if mint_limit > 0 { 100 } else { 0 },
        };
        trie.lock()
            .await
            .insert(BRIDGE_CONFIG_KEY, &serde_json::to_vec(&config).unwrap())
            .unwrap();
        (trie, chain_store)
    }

    #[tokio::test]
    async fn mint_needs_threshold_of_distinct_relayers_and_happens_once() {
        let (trie, chain) = setup(2, 0).await;
        let (r1, r2, outsider) = (relayer(1), relayer(2), relayer(50));
        let amount = 25_000_000_000_000_000_000u128; // above the old u64 cap
        let l = lock(1, amount);

        // One relayer, the same relayer twice, or an outsider: not enough.
        assert!(is_bridge_mint_payload(&mint_tx(&[&r1], l).payload));
        assert!(apply(&trie, &chain, &mint_tx(&[&r1], l), 1).await.is_err());
        assert!(apply(&trie, &chain, &mint_tx(&[&r1, &r1], l), 1)
            .await
            .is_err());
        assert!(apply(&trie, &chain, &mint_tx(&[&r1, &outsider], l), 1)
            .await
            .is_err());
        assert_eq!(crate::accounts::load(&chain, &[7u8; 20]).0, 0);

        // Two distinct relayers: minted, and only once.
        let tx = mint_tx(&[&r1, &r2], l);
        assert_eq!(apply(&trie, &chain, &tx, 1).await.unwrap(), amount);
        assert_eq!(crate::accounts::load(&chain, &[7u8; 20]).0, amount);
        assert!(apply(&trie, &chain, &tx, 2).await.is_err(), "replayed lock");
        assert_eq!(crate::accounts::load(&chain, &[7u8; 20]).0, amount);

        // A second lock in the same Ethereum transaction mints too.
        let second = lock(2, 5);
        apply(&trie, &chain, &mint_tx(&[&r1, &r2], second), 2)
            .await
            .unwrap();
        assert_eq!(crate::accounts::load(&chain, &[7u8; 20]).0, amount + 5);
        assert_eq!(total_minted(&chain), amount + 5);
    }

    #[tokio::test]
    async fn attestation_binds_amount_and_recipient() {
        let (trie, chain) = setup(2, 0).await;
        let mut tx = mint_tx(&[&relayer(1), &relayer(2)], lock(1, 100));
        // Raise the amount after signing: the attestation no longer matches.
        let mut payload: serde_json::Value = serde_json::from_slice(&tx.payload).unwrap();
        payload["amount"] = serde_json::json!("1000000");
        tx.payload = serde_json::to_vec(&payload).unwrap();
        let err = apply(&trie, &chain, &tx, 1).await.unwrap_err();
        assert!(err.contains("invalid attestation"), "{}", err);
    }

    #[tokio::test]
    async fn mints_are_rate_limited_per_window() {
        let (trie, chain) = setup(2, 100).await;
        let (r1, r2) = (relayer(1), relayer(2));
        apply(&trie, &chain, &mint_tx(&[&r1, &r2], lock(1, 60)), 10)
            .await
            .unwrap();
        let err = apply(&trie, &chain, &mint_tx(&[&r1, &r2], lock(2, 50)), 20)
            .await
            .unwrap_err();
        assert!(err.contains("limit"), "{}", err);
        // The next window (blocks 100..200) has room again.
        apply(&trie, &chain, &mint_tx(&[&r1, &r2], lock(2, 50)), 120)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn burn_records_unlock_and_is_bounded_by_minted_supply() {
        let (trie, chain) = setup(2, 0).await;
        apply(
            &trie,
            &chain,
            &mint_tx(&[&relayer(1), &relayer(2)], lock(1, 100)),
            1,
        )
        .await
        .unwrap();
        let user = relayer(7);
        let mut tx = common::types::Transaction::simple_transfer([0; 20], [0; 20], 0, 0, 1);
        tx.to = None;
        tx.sender =
            common::crypto::derive_address_from_public_key(&user.verifying_key().to_bytes());
        crate::accounts::store(&chain, &tx.sender, 500, 1).unwrap();
        tx.payload = format!(
            r#"{{"action":"bridge_burn","eth_recipient":"0x{}"}}"#,
            hex::encode([0xab; 20])
        )
        .into_bytes();

        // More than the bridge holds on Ethereum: refused.
        tx.value = 101;
        assert!(apply_burn(&chain, &tx, 5).is_err());

        tx.value = 40;
        let rec = apply_burn(&chain, &tx, 5).unwrap();
        assert_eq!(rec.id, 1);
        assert_eq!(rec.eth_recipient, format!("0x{}", hex::encode([0xab; 20])));
        assert_eq!(load_burn(&chain, 1), Some(rec));
        assert_eq!(crate::accounts::load(&chain, &tx.sender), (460, 1));
        assert_eq!(total_minted(&chain), 60);
        assert_eq!(apply_burn(&chain, &tx, 6).unwrap().id, 2);
    }
}
