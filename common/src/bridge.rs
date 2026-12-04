//! Ethereum ↔ Nebula bridge protocol, shared by the node (which verifies
//! mints and records burns in consensus) and the standalone relayer.
//!
//! ETH → Nebula: a relayer watches `Bridge.sol` for native-ETH
//! `TokensLocked` events and signs [`attestation_message`] for each lock with
//! its Ed25519 key. A `bridge_mint` transaction carrying attestations from
//! `threshold` distinct relayers of the current relayer set mints the locked
//! amount on Nebula. Each lock is identified by the contract's `messageId`,
//! so several locks in one Ethereum transaction each mint once.
//!
//! Attestations bind the Nebula chain id, the Ethereum chain id and the
//! bridge contract address, so they cannot be replayed on another network or
//! against another deployment of the contract.
//!
//! Nebula → ETH: a `bridge_burn` transaction burns `tx.value` and records an
//! unlock request (id, sender, Ethereum recipient, amount) in consensus
//! state; relayers confirm it on `Bridge.sol`.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

pub const BRIDGE_MINT_DOMAIN: &[u8] = b"NEBULA_BRIDGE_MINT_V2";

/// keccak256("TokensLocked(uint64,address,address,uint256,bytes32)")
pub const TOKENS_LOCKED_TOPIC: &str =
    "0x1b3a88149ad03e75e48758d7d1b76a639a6883d27b6949badde69a6033bd90de";

/// Most relayers a bridge config may list.
pub const MAX_RELAYERS: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeConfig {
    /// Hex Ed25519 public keys of the relayers.
    pub relayers: Vec<String>,
    /// Distinct relayer attestations a mint needs.
    pub threshold: u32,
    /// Chain id of the Ethereum network the bridge contract lives on.
    #[serde(default)]
    pub eth_chain_id: u64,
    /// Address of `Bridge.sol` (0x-hex). Mints are refused until it is set.
    #[serde(default)]
    pub eth_bridge: String,
    /// Most wei minted per window of `limit_window_blocks` blocks; 0 means
    /// no limit.
    #[serde(default, with = "crate::amount")]
    pub mint_limit: u128,
    #[serde(default)]
    pub limit_window_blocks: u64,
}

impl BridgeConfig {
    /// The Ethereum side this config trusts, if it is set.
    pub fn eth_side(&self) -> Result<EthBridgeId, String> {
        let address = decode_fixed::<20>(&self.eth_bridge)
            .filter(|a| a.iter().any(|b| *b != 0))
            .ok_or("bridge contract address is not configured")?;
        if self.eth_chain_id == 0 {
            return Err("bridge Ethereum chain id is not configured".into());
        }
        Ok(EthBridgeId {
            chain_id: self.eth_chain_id,
            address,
        })
    }

    /// Structural checks for a config set at genesis or by governance.
    pub fn validate(&self) -> Result<(), String> {
        if self.relayers.is_empty() || self.relayers.len() > MAX_RELAYERS {
            return Err(format!("bridge needs 1..={} relayers", MAX_RELAYERS));
        }
        let mut seen = HashSet::new();
        for r in &self.relayers {
            let key = hex::decode(r.trim_start_matches("0x"))
                .ok()
                .filter(|k| k.len() == crate::crypto::PUBLIC_KEY_LEN)
                .ok_or("relayer key is not an ML-DSA-65 public key (hex)")?;
            if !seen.insert(key) {
                return Err("duplicate relayer".into());
            }
        }
        if self.threshold == 0 || self.threshold as usize > self.relayers.len() {
            return Err("threshold must be between 1 and the relayer count".into());
        }
        // A majority, so two disjoint relayer groups cannot both mint.
        if (self.threshold as usize) * 2 <= self.relayers.len() {
            return Err("threshold must be a majority of the relayers".into());
        }
        if self.mint_limit > 0 && self.limit_window_blocks == 0 {
            return Err("mint_limit needs limit_window_blocks".into());
        }
        self.eth_side().map(|_| ())
    }
}

/// The Ethereum chain and contract a lock comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthBridgeId {
    pub chain_id: u64,
    pub address: [u8; 20],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    /// Hex Ed25519 public key of the relayer.
    pub relayer: String,
    /// Hex signature over [`attestation_message`].
    pub signature: String,
}

/// A native-ETH lock, read from a `TokensLocked` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthLock {
    /// The contract's `messageId`: unique per lock.
    pub message_id: u64,
    pub eth_tx_hash: [u8; 32],
    pub recipient: [u8; 20],
    pub amount: u128,
}

/// `bridge_mint` transaction payload (with `"action": "bridge_mint"`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeMint {
    pub message_id: u64,
    pub eth_tx_hash: String,
    pub recipient: String,
    pub amount: String,
    #[serde(default)]
    pub attestations: Vec<Attestation>,
}

impl BridgeMint {
    pub fn new(lock: &EthLock, attestations: Vec<Attestation>) -> Self {
        Self {
            message_id: lock.message_id,
            eth_tx_hash: format!("0x{}", hex::encode(lock.eth_tx_hash)),
            recipient: format!("0x{}", hex::encode(lock.recipient)),
            amount: lock.amount.to_string(),
            attestations,
        }
    }

    /// JSON payload for a `bridge_mint` transaction.
    pub fn to_payload(&self) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "action": "bridge_mint",
            "message_id": self.message_id,
            "eth_tx_hash": self.eth_tx_hash,
            "recipient": self.recipient,
            "amount": self.amount,
            "attestations": self.attestations,
        }))
        .unwrap_or_default()
    }
}

/// What a relayer signs for one lock.
pub fn attestation_message(chain_id: u64, bridge: &EthBridgeId, lock: &EthLock) -> Vec<u8> {
    let mut msg = Vec::with_capacity(BRIDGE_MINT_DOMAIN.len() + 128);
    msg.extend_from_slice(BRIDGE_MINT_DOMAIN);
    msg.extend_from_slice(&chain_id.to_le_bytes());
    msg.extend_from_slice(&bridge.chain_id.to_le_bytes());
    msg.extend_from_slice(&bridge.address);
    msg.extend_from_slice(&lock.message_id.to_le_bytes());
    msg.extend_from_slice(&lock.eth_tx_hash);
    msg.extend_from_slice(&lock.recipient);
    msg.extend_from_slice(&lock.amount.to_le_bytes());
    msg
}

/// Sign an attestation for one lock.
pub fn attest(
    key: &crate::crypto::SigningKey,
    chain_id: u64,
    bridge: &EthBridgeId,
    lock: &EthLock,
) -> Attestation {
    let msg = attestation_message(chain_id, bridge, lock);
    Attestation {
        relayer: hex::encode(key.public_key()),
        signature: hex::encode(key.sign(&msg)),
    }
}

pub fn decode_fixed<const N: usize>(hex_str: &str) -> Option<[u8; N]> {
    hex::decode(hex_str.trim().trim_start_matches("0x"))
        .ok()?
        .try_into()
        .ok()
}

/// Parse and check a mint payload.
pub fn parse_mint(payload: &[u8]) -> Result<(BridgeMint, EthLock), String> {
    let mint: BridgeMint =
        serde_json::from_slice(payload).map_err(|e| format!("bad bridge_mint: {}", e))?;
    let lock = EthLock {
        message_id: mint.message_id,
        eth_tx_hash: decode_fixed::<32>(&mint.eth_tx_hash).ok_or("bad eth_tx_hash")?,
        recipient: decode_fixed::<20>(&mint.recipient).ok_or("bad recipient")?,
        amount: mint
            .amount
            .parse::<u128>()
            .ok()
            .filter(|a| *a > 0)
            .ok_or("bad amount")?,
    };
    Ok((mint, lock))
}

/// Check one attestation: from a relayer of `config`, signing this lock as
/// coming from the configured bridge contract. Returns the relayer's
/// lowercase hex key.
pub fn verify_attestation(
    config: &BridgeConfig,
    chain_id: u64,
    att: &Attestation,
    lock: &EthLock,
) -> Result<String, String> {
    let bridge = config.eth_side()?;
    let relayer = att.relayer.trim_start_matches("0x").to_lowercase();
    if !config
        .relayers
        .iter()
        .any(|r| r.trim_start_matches("0x").eq_ignore_ascii_case(&relayer))
    {
        return Err("not a relayer of the current relayer set".into());
    }
    let pk = hex::decode(&relayer).map_err(|_| "bad relayer key")?;
    let sig = hex::decode(att.signature.trim_start_matches("0x"))
        .map_err(|_| "bad attestation signature")?;
    let msg = attestation_message(chain_id, &bridge, lock);
    crate::crypto::verify_signature(&pk, &msg, &sig).map_err(|_| {
        format!(
            "invalid attestation from relayer {}",
            &relayer[..8.min(relayer.len())]
        )
    })?;
    Ok(relayer)
}

/// Check that `threshold` distinct relayers of `config` signed this lock.
/// Attestations from keys outside the set carry no weight.
pub fn verify_attestations(
    config: &BridgeConfig,
    chain_id: u64,
    attestations: &[Attestation],
    lock: &EthLock,
) -> Result<(), String> {
    if config.threshold == 0 || config.relayers.is_empty() {
        return Err("bridge has no relayer set".into());
    }
    let mut signed = HashSet::new();
    for att in attestations {
        match verify_attestation(config, chain_id, att, lock) {
            Ok(relayer) => {
                signed.insert(relayer);
            }
            Err(e) if e.starts_with("not a relayer") => {}
            Err(e) => return Err(e),
        }
    }
    if (signed.len() as u64) < u64::from(config.threshold) {
        return Err(format!(
            "{} of {} required relayer attestations",
            signed.len(),
            config.threshold
        ));
    }
    Ok(())
}

/// Parse one Ethereum log (`eth_getLogs` / receipt format). `Ok(None)` when it
/// is not a `TokensLocked` event of `bridge`; an error when it is one that
/// cannot be bridged (an ERC20 lock, or malformed data).
pub fn parse_tokens_locked_log(
    log: &serde_json::Value,
    bridge: &str,
) -> Result<Option<EthLock>, String> {
    let bridge = bridge.trim().to_lowercase();
    let from_bridge = log
        .get("address")
        .and_then(|a| a.as_str())
        .is_some_and(|a| a.to_lowercase() == bridge);
    let topics: Vec<&str> = log
        .get("topics")
        .and_then(|t| t.as_array())
        .map(|t| t.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    if !from_bridge || topics.len() != 4 || topics[0].to_lowercase() != TOKENS_LOCKED_TOPIC {
        return Ok(None);
    }
    // A removed log (chain reorg) is not a lock.
    if log.get("removed").and_then(|r| r.as_bool()) == Some(true) {
        return Ok(None);
    }
    // topics: [sig, messageId, user, token]; token must be address(0).
    let id = decode_fixed::<32>(topics[1]).ok_or("malformed messageId topic")?;
    if id[..24].iter().any(|b| *b != 0) {
        return Err("messageId exceeds u64".into());
    }
    let mut id8 = [0u8; 8];
    id8.copy_from_slice(&id[24..]);
    let token = hex::decode(topics[3].trim_start_matches("0x")).unwrap_or_default();
    if token.len() != 32 || token.iter().any(|b| *b != 0) {
        return Err("only native ETH locks can be bridged".into());
    }
    let eth_tx_hash = log
        .get("transactionHash")
        .and_then(|h| h.as_str())
        .and_then(decode_fixed::<32>)
        .ok_or("log has no transactionHash")?;
    // data: amount (uint256) ‖ recipient (bytes32, address left-padded)
    let data = log
        .get("data")
        .and_then(|d| d.as_str())
        .and_then(|d| hex::decode(d.trim_start_matches("0x")).ok())
        .filter(|d| d.len() == 64)
        .ok_or("malformed TokensLocked data")?;
    if data[..16].iter().any(|b| *b != 0) {
        return Err("locked amount exceeds u128".into());
    }
    let mut amount = [0u8; 16];
    amount.copy_from_slice(&data[16..32]);
    if data[32..44].iter().any(|b| *b != 0) {
        return Err("lock recipient is not a 20-byte address".into());
    }
    let mut recipient = [0u8; 20];
    recipient.copy_from_slice(&data[44..64]);
    Ok(Some(EthLock {
        message_id: u64::from_be_bytes(id8),
        eth_tx_hash,
        recipient,
        amount: u128::from_be_bytes(amount),
    }))
}

/// `bridge_burn` payload: `{"action":"bridge_burn","eth_recipient":"0x…"}`,
/// with the amount in `tx.value`.
pub fn parse_burn(payload: &[u8]) -> Option<[u8; 20]> {
    if payload.first() != Some(&b'{') {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(payload).ok()?;
    if v.get("action")?.as_str()? != "bridge_burn" {
        return None;
    }
    decode_fixed::<20>(v.get("eth_recipient")?.as_str()?).filter(|a| a.iter().any(|b| *b != 0))
}

pub fn is_bridge_burn_payload(payload: &[u8]) -> bool {
    payload.first() == Some(&b'{')
        && serde_json::from_slice::<serde_json::Value>(payload)
            .ok()
            .and_then(|v| v.get("action")?.as_str().map(|a| a == "bridge_burn"))
            .unwrap_or(false)
}

/// An unlock request recorded in consensus by a `bridge_burn` transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BurnRecord {
    /// Sequential, starting at 1: the `id` of the Ethereum unlock message.
    pub id: u64,
    pub nebula_tx_hash: String,
    pub sender: String,
    pub eth_recipient: String,
    #[serde(with = "crate::amount")]
    pub amount: u128,
    pub nonce: u64,
    pub height: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(relayer: &crate::crypto::SigningKey) -> BridgeConfig {
        BridgeConfig {
            relayers: vec![hex::encode(relayer.public_key())],
            threshold: 1,
            eth_chain_id: 11155111,
            eth_bridge: format!("0x{}", hex::encode([9u8; 20])),
            mint_limit: 0,
            limit_window_blocks: 0,
        }
    }

    #[test]
    fn attestation_round_trip_and_set_membership() {
        let relayer = crate::crypto::SigningKey::from_seed([4; 32]);
        let outsider = crate::crypto::SigningKey::from_seed([5; 32]);
        let config = config(&relayer);
        let bridge = config.eth_side().unwrap();
        let lock = EthLock {
            message_id: 3,
            eth_tx_hash: [1; 32],
            recipient: [2; 20],
            amount: 7,
        };
        let good = attest(&relayer, 1, &bridge, &lock);
        assert!(verify_attestation(&config, 1, &good, &lock).is_ok());
        // Wrong chain, amount or message id: the signature no longer matches.
        assert!(verify_attestation(&config, 2, &good, &lock).is_err());
        let more = EthLock { amount: 8, ..lock };
        assert!(verify_attestation(&config, 1, &good, &more).is_err());
        let other_id = EthLock {
            message_id: 4,
            ..lock
        };
        assert!(verify_attestation(&config, 1, &good, &other_id).is_err());
        // Another deployment of the contract: refused.
        let mut moved = config.clone();
        moved.eth_bridge = format!("0x{}", hex::encode([8u8; 20]));
        assert!(verify_attestation(&moved, 1, &good, &lock).is_err());

        let foreign = attest(&outsider, 1, &bridge, &lock);
        assert!(verify_attestation(&config, 1, &foreign, &lock)
            .unwrap_err()
            .starts_with("not a relayer"));

        let mint = BridgeMint::new(&lock, vec![foreign, good]);
        let (parsed, l) = parse_mint(&mint.to_payload()).unwrap();
        assert_eq!(l, lock);
        assert!(verify_attestations(&config, 1, &parsed.attestations, &l).is_ok());
    }

    #[test]
    fn config_validation() {
        let relayer = crate::crypto::SigningKey::from_seed([4; 32]);
        let mut c = config(&relayer);
        assert!(c.validate().is_ok());
        c.eth_bridge = String::new();
        assert!(c.validate().is_err());
        let mut c = config(&relayer);
        c.relayers.push(hex::encode(
            crate::crypto::SigningKey::from_seed([6; 32]).public_key(),
        ));
        c.relayers.push(hex::encode([6u8; 32]));
        // A key that is not ML-DSA-65 is refused.
        assert!(c.validate().is_err());
        c.relayers.pop();
        // 1 of 2 is not a majority.
        assert!(c.validate().is_err());
        c.threshold = 2;
        assert!(c.validate().is_ok());
        c.relayers.push(c.relayers[0].clone());
        assert!(c.validate().is_err());
    }

    #[test]
    fn locks_are_identified_by_message_id() {
        let bridge = format!("0x{}", hex::encode([9u8; 20]));
        let log = |id: u8| {
            serde_json::json!({
                "address": bridge,
                "transactionHash": format!("0x{}", hex::encode([1u8; 32])),
                "topics": [
                    TOKENS_LOCKED_TOPIC,
                    format!("0x{:064x}", id),
                    format!("0x{:064x}", 5),
                    format!("0x{:064x}", 0),
                ],
                "data": format!("0x{:064x}{:064x}", 10, 0x77),
            })
        };
        let a = parse_tokens_locked_log(&log(1), &bridge).unwrap().unwrap();
        let b = parse_tokens_locked_log(&log(2), &bridge).unwrap().unwrap();
        assert_eq!((a.message_id, b.message_id), (1, 2));
        assert_eq!(a.eth_tx_hash, b.eth_tx_hash);
        assert_eq!(a.amount, 10);
        assert_eq!(a.recipient[19], 0x77);
    }

    #[test]
    fn burn_payload() {
        let p = br#"{"action":"bridge_burn","eth_recipient":"0x0101010101010101010101010101010101010101"}"#;
        assert!(is_bridge_burn_payload(p));
        assert_eq!(parse_burn(p), Some([1u8; 20]));
        assert!(parse_burn(br#"{"action":"bridge_burn","eth_recipient":"0x00"}"#).is_none());
    }
}
