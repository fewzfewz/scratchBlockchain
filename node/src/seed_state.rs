//! Each validator's hash-chain commitment (`common::seed_reveal`), kept in
//! the state trie under `seed_reveal/<sha256(public key)>`.
//!
//! It is registered with the validator, in genesis or by
//! `register_validator`. Each block its proposer reveals the preimage of the
//! current commitment, and applying the block moves the commitment to that
//! preimage.

use std::sync::Arc;

use common::seed_reveal;
use common::types::{Hash, Header};
use serde::{Deserialize, Serialize};
use storage::trie::PatriciaTrie;
use tokio::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevealState {
    /// Hex of the current commitment: the anchor, then the last reveal.
    pub commitment: String,
    /// Reveals left in the registered chain.
    pub remaining: u64,
}

impl RevealState {
    pub fn commitment(&self) -> Result<Hash, String> {
        hex::decode(&self.commitment)
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| "corrupt seed commitment".to_string())
    }
}

fn key(public_key: &[u8]) -> Vec<u8> {
    format!(
        "seed_reveal/{}",
        hex::encode(common::crypto::hash(public_key))
    )
    .into_bytes()
}

pub async fn get(
    trie: &Arc<Mutex<PatriciaTrie>>,
    public_key: &[u8],
) -> Result<Option<RevealState>, String> {
    let bytes = trie
        .lock()
        .await
        .get(&key(public_key))
        .map_err(|e| e.to_string())?;
    bytes
        .map(|b| serde_json::from_slice(&b).map_err(|e| e.to_string()))
        .transpose()
}

async fn put(
    trie: &Arc<Mutex<PatriciaTrie>>,
    public_key: &[u8],
    state: &RevealState,
) -> Result<(), String> {
    let bytes = serde_json::to_vec(state).map_err(|e| e.to_string())?;
    trie.lock()
        .await
        .insert(&key(public_key), &bytes)
        .map_err(|e| e.to_string())
}

/// Parse a registration: 32-byte hex anchor and a chain length of at least 1.
pub fn parse_registration(commitment: &str, length: u64) -> Result<Hash, String> {
    if length == 0 {
        return Err("seed chain length must be positive".into());
    }
    hex::decode(commitment.trim_start_matches("0x"))
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| "seed commitment must be 32 bytes of hex".to_string())
}

/// Record a validator's anchor. Replaces any earlier chain for the key.
pub async fn register(
    trie: &Arc<Mutex<PatriciaTrie>>,
    public_key: &[u8],
    anchor: Hash,
    length: u64,
) -> Result<(), String> {
    if length == 0 {
        return Err("seed chain length must be positive".into());
    }
    put(
        trie,
        public_key,
        &RevealState {
            commitment: hex::encode(anchor),
            remaining: length,
        },
    )
    .await
}

/// The proposer's commitment that `header`'s reveal must open.
pub async fn commitment_for(
    trie: &Arc<Mutex<PatriciaTrie>>,
    proposer: &[u8],
) -> Result<Hash, String> {
    let state = get(trie, proposer)
        .await?
        .ok_or("the proposer has no seed commitment")?;
    if state.remaining == 0 {
        return Err("the proposer's seed chain is used up".into());
    }
    state.commitment()
}

/// Apply a block's reveal: check it opens the proposer's commitment, then
/// advance the commitment.
pub async fn apply(trie: &Arc<Mutex<PatriciaTrie>>, header: &Header) -> Result<(), String> {
    let mut state = get(trie, &header.proposer)
        .await?
        .ok_or("the proposer has no seed commitment")?;
    if state.remaining == 0 {
        return Err("the proposer's seed chain is used up".into());
    }
    if !seed_reveal::verify(&state.commitment()?, &header.seed_reveal) {
        return Err(format!(
            "block {} does not reveal its proposer's committed seed",
            header.slot
        ));
    }
    state.commitment = hex::encode(&header.seed_reveal);
    state.remaining -= 1;
    put(trie, &header.proposer, &state).await
}
