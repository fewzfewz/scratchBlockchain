//! Bridge attestation mailbox (Ethereum → Nebula).
//!
//! Independent relayers each watch Ethereum, sign an attestation for every
//! lock they see, and post it here; whichever relayer sees `threshold` of them
//! submits the `bridge_mint` transaction. The pool is node-local scratch space
//! — only attestations with a valid signature from a genesis relayer are
//! kept, and consensus re-verifies everything in the mint transaction.

use super::*;
use common::bridge::{Attestation, BridgeConfig, EthLock};
use std::collections::{BTreeMap, VecDeque};

/// Locks remembered at most; the oldest are dropped first.
const MAX_LOCKS: usize = 10_000;
/// Conflicting claims kept per lock (honest relayers agree on one).
const MAX_CLAIMS_PER_LOCK: usize = 8;

#[derive(Debug, Clone)]
pub(crate) struct PoolEntry {
    pub lock: EthLock,
    /// Keyed by relayer key, so each relayer counts once.
    pub attestations: BTreeMap<String, Attestation>,
}

#[derive(Default)]
pub(crate) struct AttestationPool {
    /// Per lock `messageId`. Relayers that disagree on the lock's fields
    /// form separate entries; only one can reach the threshold with honest
    /// relayers.
    locks: BTreeMap<u64, Vec<PoolEntry>>,
    order: VecDeque<u64>,
}

impl AttestationPool {
    /// Add a verified attestation; returns how many distinct relayers have
    /// now attested to exactly this lock.
    pub(crate) fn add(
        &mut self,
        lock: EthLock,
        relayer: String,
        attestation: Attestation,
    ) -> usize {
        let id = lock.message_id;
        if !self.locks.contains_key(&id) {
            if self.order.len() >= MAX_LOCKS {
                if let Some(old) = self.order.pop_front() {
                    self.locks.remove(&old);
                }
            }
            self.order.push_back(id);
        }
        let entries = self.locks.entry(id).or_default();
        let idx = match entries.iter().position(|e| e.lock == lock) {
            Some(i) => i,
            None if entries.len() >= MAX_CLAIMS_PER_LOCK => return 0,
            None => {
                entries.push(PoolEntry {
                    lock,
                    attestations: BTreeMap::new(),
                });
                entries.len() - 1
            }
        };
        let entry = &mut entries[idx];
        entry.attestations.insert(relayer, attestation);
        entry.attestations.len()
    }

    pub(crate) fn get(&self, message_id: u64) -> Vec<PoolEntry> {
        self.locks.get(&message_id).cloned().unwrap_or_default()
    }

    pub(crate) fn remove(&mut self, message_id: u64) {
        self.locks.remove(&message_id);
        self.order.retain(|h| *h != message_id);
    }
}

#[derive(Debug, Deserialize)]
pub(super) struct AttestationSubmission {
    pub message_id: u64,
    pub eth_tx_hash: String,
    pub recipient: String,
    pub amount: String,
    pub attestation: Attestation,
}

impl AttestationSubmission {
    fn lock(&self) -> Result<EthLock, String> {
        Ok(EthLock {
            message_id: self.message_id,
            eth_tx_hash: common::bridge::decode_fixed::<32>(&self.eth_tx_hash)
                .ok_or("bad eth_tx_hash")?,
            recipient: common::bridge::decode_fixed::<20>(&self.recipient)
                .ok_or("bad recipient")?,
            amount: self
                .amount
                .parse::<u128>()
                .ok()
                .filter(|a| *a > 0)
                .ok_or("bad amount")?,
        })
    }
}

/// Check and pool one relayer attestation. Shared by the public route and
/// the dev-mode relayer route.
pub(super) async fn add_attestation(
    sub: &AttestationSubmission,
    state_trie: &Arc<Mutex<PatriciaTrie>>,
    chain_store: &ChainStore,
    pool: &Mutex<AttestationPool>,
    chain_id: u64,
) -> Result<(usize, BridgeConfig, bool), String> {
    let lock = sub.lock()?;
    let config = crate::bridge_mint::load_config(state_trie)
        .await
        .ok_or("bridge is not configured in genesis")?;
    let bridge = config.eth_side()?;
    if crate::bridge_mint::already_minted(chain_store, &bridge.address, lock.message_id) {
        return Ok((0, config, true));
    }
    let relayer = common::bridge::verify_attestation(&config, chain_id, &sub.attestation, &lock)?;
    let count = pool
        .lock()
        .await
        .add(lock, relayer, sub.attestation.clone());
    Ok((count, config, false))
}

pub(super) async fn handle_post_attestation(
    sub: AttestationSubmission,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
    pool: Arc<Mutex<AttestationPool>>,
    chain_id: u64,
) -> Result<impl warp::Reply, Infallible> {
    let reply = match add_attestation(&sub, &state_trie, &chain_store, &pool, chain_id).await {
        Ok((_, _, true)) => serde_json::json!({ "status": "minted" }),
        Ok((count, config, false)) => serde_json::json!({
            "status": "accepted",
            "attestations": count,
            "threshold": config.threshold,
        }),
        Err(e) => serde_json::json!({ "error": e }),
    };
    Ok(warp::reply::json(&reply))
}

pub(super) async fn handle_get_attestations(
    message_id: u64,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
    pool: Arc<Mutex<AttestationPool>>,
) -> Result<impl warp::Reply, Infallible> {
    let config = crate::bridge_mint::load_config(&state_trie).await;
    let minted = config
        .as_ref()
        .and_then(|c| c.eth_side().ok())
        .is_some_and(|b| crate::bridge_mint::already_minted(&chain_store, &b.address, message_id));
    if minted {
        pool.lock().await.remove(message_id);
    }
    let entries: Vec<serde_json::Value> = pool
        .lock()
        .await
        .get(message_id)
        .into_iter()
        .map(|e| {
            serde_json::json!({
                "eth_tx_hash": format!("0x{}", hex::encode(e.lock.eth_tx_hash)),
                "recipient": format!("0x{}", hex::encode(e.lock.recipient)),
                "amount": e.lock.amount.to_string(),
                "attestations": e.attestations.values().collect::<Vec<_>>(),
            })
        })
        .collect();
    Ok(warp::reply::json(&serde_json::json!({
        "message_id": message_id,
        "minted": minted,
        "threshold": config.as_ref().map(|c| c.threshold).unwrap_or(0),
        "eth_chain_id": config.as_ref().map(|c| c.eth_chain_id).unwrap_or(0),
        "eth_bridge": config.as_ref().map(|c| c.eth_bridge.clone()).unwrap_or_default(),
        "relayers": config.map(|c| c.relayers).unwrap_or_default(),
        "entries": entries,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_counts_each_relayer_once_per_claim() {
        let mut pool = AttestationPool::default();
        let att = |r: &str| Attestation {
            relayer: r.into(),
            signature: "00".into(),
        };
        let lock = EthLock {
            message_id: 1,
            eth_tx_hash: [1; 32],
            recipient: [1; 20],
            amount: 5,
        };
        assert_eq!(pool.add(lock, "r1".into(), att("r1")), 1);
        assert_eq!(pool.add(lock, "r1".into(), att("r1")), 1);
        assert_eq!(pool.add(lock, "r2".into(), att("r2")), 2);
        // A different claim about the same lock is tracked separately.
        let other = EthLock { amount: 6, ..lock };
        assert_eq!(pool.add(other, "r3".into(), att("r3")), 1);
        assert_eq!(pool.get(1).len(), 2);
        pool.remove(1);
        assert!(pool.get(1).is_empty());
    }
}
