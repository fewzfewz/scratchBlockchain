//! Bridge routes.
//!
//! ETH → Nebula: relayers pool attestations (`attestations.rs`) and submit
//! `bridge_mint` transactions; `/bridge/mint` is the dev-mode shortcut where
//! this node acts as one relayer. Nebula → ETH: users submit `bridge_burn`
//! transactions; `/bridge/burns` lists the unlock requests consensus
//! recorded, which relayers confirm on `Bridge.sol`.

use super::*;
use common::bridge::EthLock;

pub(super) fn deterministic_address(label: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(label.as_bytes());
    format!("0x{}", hex::encode(&h.finalize()[..20]))
}

/// Most burn records one `/bridge/burns` call returns.
const MAX_BURNS_PER_PAGE: u64 = 500;

pub(super) async fn handle_bridge_status(
    state_trie: Arc<Mutex<PatriciaTrie>>,
    chain_store: Arc<ChainStore>,
    chain_id: u64,
) -> Result<impl warp::Reply, Infallible> {
    let validators_count = {
        let trie = state_trie.lock().await;
        trie.get(b"validators")
            .ok()
            .flatten()
            .and_then(|encoded| serde_json::from_slice::<Vec<ValidatorInfo>>(&encoded).ok())
            .map(|v| v.len())
            .unwrap_or(0)
    };
    // Mints need the relayer set; validators are not relayers.
    let config = crate::bridge_mint::load_config(&state_trie).await;
    let relayer_count = config.as_ref().map(|c| c.relayers.len()).unwrap_or(0);
    let relayer_threshold = config.as_ref().map(|c| c.threshold).unwrap_or(0);
    let relayers_ready = relayer_threshold > 0
        && relayer_count > 0
        && config.as_ref().is_some_and(|c| c.eth_side().is_ok());

    Ok(warp::reply::json(&BridgeStatusResponse {
        defi_pool_address: deterministic_address("nebula-defi-pool-v1"),
        validators_count,
        relayers_ready,
        relayer_count,
        relayer_threshold,
        eth_chain_id: config.as_ref().map(|c| c.eth_chain_id).unwrap_or(0),
        eth_bridge: config.map(|c| c.eth_bridge).unwrap_or_default(),
        eth_rpc_configured: std::env::var("ETH_RPC_URL").is_ok(),
        total_minted: crate::bridge_mint::total_minted(&chain_store).to_string(),
        burns: crate::bridge_mint::next_burn_id(&chain_store).saturating_sub(1),
        chain_id,
    }))
}

/// Finalized unlock requests, oldest first, from burn id `from` (default 1).
pub(super) async fn handle_bridge_burns(
    q: BridgeBurnsQuery,
    chain_store: Arc<ChainStore>,
) -> Result<impl warp::Reply, Infallible> {
    let next = crate::bridge_mint::next_burn_id(&chain_store);
    let from = q.from.unwrap_or(1).max(1);
    let limit = q.limit.unwrap_or(100).clamp(1, MAX_BURNS_PER_PAGE);
    let burns: Vec<common::bridge::BurnRecord> = (from..next.min(from.saturating_add(limit)))
        .filter_map(|id| crate::bridge_mint::load_burn(&chain_store, id))
        .collect();
    Ok(warp::reply::json(&serde_json::json!({
        "burns": burns,
        "next_id": next,
    })))
}

/// Every native-ETH `TokensLocked` event emitted by `bridge` in a receipt.
/// The amount and recipient a relayer attests to come from here, never from
/// the mint request.
pub(super) fn parse_eth_locks(
    receipt: &serde_json::Value,
    bridge: &str,
) -> Result<Vec<EthLock>, String> {
    if receipt.get("status").and_then(|s| s.as_str()) != Some("0x1") {
        return Err("ETH transaction failed".into());
    }
    let logs = receipt
        .get("logs")
        .and_then(|l| l.as_array())
        .ok_or("ETH receipt has no logs")?;
    let mut locks = Vec::new();
    for log in logs {
        if let Some(lock) = common::bridge::parse_tokens_locked_log(log, bridge)? {
            locks.push(lock);
        }
    }
    if locks.is_empty() {
        return Err("no TokensLocked event from the bridge contract in this transaction".into());
    }
    Ok(locks)
}

pub(super) async fn verify_eth_lock_tx(
    eth_rpc: &str,
    tx_hash: &str,
    bridge_address: &str,
) -> Result<Vec<EthLock>, String> {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_getTransactionReceipt",
        "params": [tx_hash],
        "id": 1
    });
    let client = reqwest::Client::new();
    let resp = client
        .post(eth_rpc)
        .json(&body)
        .send()
        .await
        .map_err(|e| format!("ETH RPC unreachable: {e}"))?;
    let val: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid ETH RPC response: {e}"))?;
    let receipt = val
        .get("result")
        .ok_or_else(|| "Missing result in ETH RPC response".to_string())?;
    if receipt.is_null() {
        return Err("ETH transaction not yet mined".into());
    }
    parse_eth_locks(receipt, bridge_address)
}

fn error(e: impl std::fmt::Display) -> warp::reply::Json {
    warp::reply::json(&serde_json::json!({ "error": e.to_string() }))
}

/// Dev-mode relayer: verifies the ETH lock against the node's own ETH
/// endpoint, attests to it with the dev key (which must be one of the
/// relayers) and submits a `bridge_mint` transaction once the threshold is
/// met. The mint itself happens in consensus, which checks the attestations
/// against the relayer set and records the lock's `messageId` so it can
/// never be minted twice.
pub(super) async fn handle_bridge_mint(
    req: BridgeMintRequest,
    chain_store: Arc<ChainStore>,
    state_trie: Arc<Mutex<PatriciaTrie>>,
    signer: Option<Arc<DevSigner>>,
    bridge_minted: Arc<Mutex<HashSet<String>>>,
    attestation_pool: Arc<Mutex<super::attestations::AttestationPool>>,
) -> Result<impl warp::Reply, Infallible> {
    let Some(signer) = signer else {
        return Ok(error(
            "Bridge mint disabled: set api.dev_funding_key (NODE_API_DEV_FUNDING_KEY)",
        ));
    };
    let Some(recipient) = parse_address(req.recipient.trim()) else {
        return Ok(error("Invalid recipient address"));
    };
    let amount: Option<u128> = match req.amount.as_deref().map(str::parse::<u128>) {
        None => None,
        Some(Ok(a)) if a > 0 => Some(a),
        Some(_) => return Ok(error("Amount must be a positive integer")),
    };
    // Every mint must be backed by an Ethereum lock; there is no free mint.
    let Some(eth_hash) = req.eth_tx_hash.as_deref() else {
        return Ok(error("eth_tx_hash is required"));
    };
    let eth_hash = eth_hash.trim().to_lowercase();
    if common::bridge::decode_fixed::<32>(&eth_hash).is_none() {
        return Ok(error("Invalid eth_tx_hash"));
    }

    let Some(config) = crate::bridge_mint::load_config(&state_trie).await else {
        return Ok(error("bridge is not configured in genesis"));
    };
    let bridge = match config.eth_side() {
        Ok(b) => b,
        Err(e) => return Ok(error(e)),
    };
    // Only the node's own ETH endpoint is trusted (a caller-supplied URL
    // could report any tx as a lock), and only the configured contract.
    let eth_rpc = std::env::var("ETH_RPC_URL").unwrap_or_default();
    if eth_rpc.is_empty() {
        return Ok(error("ETH_RPC_URL not configured on the node"));
    }
    let bridge_hex = format!("0x{}", hex::encode(bridge.address));
    let locks = match verify_eth_lock_tx(&eth_rpc, &eth_hash, &bridge_hex).await {
        Ok(l) => l,
        Err(e) => return Ok(error(e)),
    };

    // Hold the lock across verify + submit so two concurrent requests for the
    // same lock cannot both submit (consensus would reject the second).
    let mut pending = bridge_minted.lock().await;
    let Some(lock) = locks.into_iter().find(|l| {
        l.recipient == recipient
            && amount.is_none_or(|a| a == l.amount)
            && req.message_id.is_none_or(|id| id == l.message_id)
            && !crate::bridge_mint::already_minted(&chain_store, &bridge.address, l.message_id)
            && !pending.contains(&l.message_id.to_string())
    }) else {
        return Ok(error(
            "no unminted lock in this transaction matches the recipient/amount",
        ));
    };

    // This node is one relayer of the set: pool its attestation with the
    // others', and submit the mint once the threshold is met (otherwise the
    // standalone relayers complete it).
    let attestation = common::bridge::attest(&signer.key, signer.chain_id, &bridge, &lock);
    let sub = super::attestations::AttestationSubmission {
        message_id: lock.message_id,
        eth_tx_hash: format!("0x{}", hex::encode(lock.eth_tx_hash)),
        recipient: format!("0x{}", hex::encode(lock.recipient)),
        amount: lock.amount.to_string(),
        attestation,
    };
    let (count, config, minted) = match super::attestations::add_attestation(
        &sub,
        &state_trie,
        &chain_store,
        &attestation_pool,
        signer.chain_id,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => return Ok(error(e)),
    };
    if minted {
        return Ok(error("ETH lock already processed"));
    }
    if (count as u64) < u64::from(config.threshold) {
        return Ok(warp::reply::json(&serde_json::json!({
            "status": "attested",
            "attestations": count,
            "threshold": config.threshold,
            "message_id": lock.message_id,
            "note": "Waiting for the other relayers to attest; one of them submits the mint",
        })));
    }
    let attestations = attestation_pool
        .lock()
        .await
        .get(lock.message_id)
        .into_iter()
        .find(|e| e.lock == lock)
        .map(|e| e.attestations.into_values().collect())
        .unwrap_or_default();
    let payload = common::bridge::BridgeMint::new(&lock, attestations).to_payload();
    match signer.submit(None, 0, payload).await {
        Ok(hash) => {
            pending.insert(lock.message_id.to_string());
            Ok(warp::reply::json(&serde_json::json!({
                "status": "submitted",
                "recipient": sub.recipient,
                "amount": sub.amount,
                "message_id": lock.message_id,
                "hash": hash,
                "eth_tx_hash": sub.eth_tx_hash,
            })))
        }
        Err(e) => Ok(error(format!("Mint transaction failed: {}", e))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::bridge::TOKENS_LOCKED_TOPIC;

    const BRIDGE: &str = "0x5fbdb2315678afecb367f032d93f642f64180aa3";

    fn log(
        address: &str,
        id: u64,
        token: &str,
        amount_hex: &str,
        recipient: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "address": address,
            "transactionHash": format!("0x{}", "11".repeat(32)),
            "topics": [
                TOKENS_LOCKED_TOPIC,
                format!("0x{:064x}", id),
                format!("0x{:064x}", 1),
                token,
            ],
            "data": format!("0x{:0>64}{:0>64}", amount_hex, recipient),
        })
    }

    fn receipt(logs: Vec<serde_json::Value>) -> serde_json::Value {
        serde_json::json!({ "status": "0x1", "logs": logs })
    }

    #[test]
    fn eth_locks_come_from_the_bridge_events() {
        let zero = format!("0x{}", "0".repeat(64));
        let recip = "ab".repeat(20);
        let locks = parse_eth_locks(
            &receipt(vec![
                log(BRIDGE, 7, &zero, "de0b6b3a7640000", &recip),
                log(BRIDGE, 8, &zero, "1", &recip),
            ]),
            BRIDGE,
        )
        .unwrap();
        assert_eq!(locks.len(), 2);
        assert_eq!(locks[0].amount, 1_000_000_000_000_000_000);
        assert_eq!(locks[0].recipient, [0xab; 20]);
        assert_eq!((locks[0].message_id, locks[1].message_id), (7, 8));

        // Another contract emitting the same event, an ERC20 lock, or a
        // failed transaction is not a lock.
        let other = "0x1111111111111111111111111111111111111111";
        assert!(
            parse_eth_locks(&receipt(vec![log(other, 7, &zero, "1", &recip)]), BRIDGE).is_err()
        );
        let usdc = format!("0x{:0>64}", "e7f1725e7734ce288f8367e1bb143e90bb3f0512");
        assert!(
            parse_eth_locks(&receipt(vec![log(BRIDGE, 7, &usdc, "1", &recip)]), BRIDGE).is_err()
        );
        let mut failed = receipt(vec![log(BRIDGE, 7, &zero, "1", &recip)]);
        failed["status"] = serde_json::json!("0x0");
        assert!(parse_eth_locks(&failed, BRIDGE).is_err());
    }
}
