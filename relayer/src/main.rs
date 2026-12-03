//! `nebula-relayer`: a standalone Ethereum → Nebula bridge relayer.
//!
//! Each relayer runs independently with its own Ed25519 key (one of the
//! genesis relayer set). It
//!
//! 1. follows `Bridge.sol` on Ethereum for native-ETH `TokensLocked` events,
//!    only once they have `--confirmations` blocks on top;
//! 2. signs an attestation for each lock (amount and recipient come from the
//!    event) and posts it to the Nebula nodes' attestation mailbox;
//! 3. once `threshold` relayers have attested, submits the `bridge_mint`
//!    transaction — relayers take turns per lock, so normally exactly one
//!    pays for it, and consensus rejects any duplicate.
//!
//! Locks are identified by the contract's `messageId`, and attestations are
//! bound to this Ethereum chain id and contract address; the relayer refuses
//! to attest if the Nebula relayer config names a different contract.
//!
//! Progress (last scanned block, unminted locks) is kept in `--state-file`,
//! so a restarted relayer resumes where it stopped.
//!
//! **Monitoring.** Every poll the relayer checks the bridge's backing: the
//! NBL-side ETH minted and not yet burned must never exceed the ETH that
//! `Bridge.sol` holds (`totalLocked(address(0))`). If it does, something
//! minted without a lock (forged attestations, an Ethereum reorg past the
//! confirmation depth); the relayer logs an error and stops attesting until
//! the backing is restored. With `--metrics-port` it serves Prometheus
//! metrics (last successful poll, backlog, backing) for alerting.

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use common::bridge::{self, Attestation, BridgeMint, EthBridgeId, EthLock};
use common::types::Transaction;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, error, info, warn};

/// `totalLocked(address)` selector: keccak256("totalLocked(address)")[..4].
const TOTAL_LOCKED_SELECTOR: &str = "d8fb9337";

#[derive(Parser, Debug)]
#[command(version, about = "Standalone Ethereum → Nebula bridge relayer")]
struct Args {
    /// Ethereum JSON-RPC endpoint.
    #[arg(long, env = "ETH_RPC_URL", default_value = "http://127.0.0.1:9545")]
    eth_rpc: String,
    /// Bridge.sol contract address.
    #[arg(long, env = "ETH_BRIDGE_ADDRESS")]
    bridge: String,
    /// Nebula RPC endpoints (comma-separated); attestations go to all of them.
    #[arg(
        long,
        env = "NEBULA_RPC_URLS",
        default_value = "http://127.0.0.1:8545",
        value_delimiter = ','
    )]
    nebula_rpc: Vec<String>,
    /// Hex Ed25519 seed of this relayer's attestation key.
    #[arg(long, env = "RELAYER_KEY", hide_env_values = true)]
    relayer_key: String,
    /// Hex Ed25519 seed of the Nebula account that pays for mint
    /// transactions (defaults to the relayer key).
    #[arg(long, env = "SUBMITTER_KEY", hide_env_values = true)]
    submitter_key: Option<String>,
    /// Nebula chain id the attestations are bound to.
    #[arg(long, env = "NEBULA_CHAIN_ID", default_value_t = 1)]
    chain_id: u64,
    /// Blocks a lock must be buried under before it is attested.
    #[arg(long, env = "ETH_CONFIRMATIONS", default_value_t = 2)]
    confirmations: u64,
    /// First Ethereum block to scan when there is no saved state.
    #[arg(long, env = "ETH_START_BLOCK", default_value_t = 0)]
    start_block: u64,
    /// Where progress is saved.
    #[arg(long, env = "RELAYER_STATE_FILE", default_value = "relayer-state.json")]
    state_file: PathBuf,
    /// Poll interval.
    #[arg(long, env = "RELAYER_POLL_MS", default_value_t = 2000)]
    poll_ms: u64,
    /// Serve Prometheus metrics on this port (all interfaces). Off if unset.
    #[arg(long, env = "RELAYER_METRICS_PORT")]
    metrics_port: Option<u16>,
}

/// What the relayer last observed, for `/metrics`.
#[derive(Debug, Default, Clone)]
struct Health {
    /// Unix time of the last poll in which both chains answered.
    last_success: u64,
    eth_next_block: u64,
    pending_locks: usize,
    /// Unix time the oldest still-unminted lock was first seen (0: none).
    oldest_pending_since: u64,
    eth_total_locked: u128,
    nebula_total_minted: u128,
    /// `None` until both totals were read once.
    backed: Option<bool>,
}

impl Health {
    fn render(&self) -> String {
        let now = unix_now();
        let mut out = String::new();
        let mut gauge = |name: &str, help: &str, value: String| {
            out.push_str(&format!(
                "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {value}\n"
            ));
        };
        gauge(
            "relayer_last_success_timestamp_seconds",
            "Unix time of the last poll in which Ethereum and Nebula both answered",
            self.last_success.to_string(),
        );
        gauge(
            "relayer_eth_next_block",
            "Next Ethereum block to scan",
            self.eth_next_block.to_string(),
        );
        gauge(
            "relayer_pending_locks",
            "Ethereum locks seen and not yet minted on Nebula",
            self.pending_locks.to_string(),
        );
        gauge(
            "relayer_oldest_pending_lock_age_seconds",
            "Age of the oldest lock not yet minted (0 if none)",
            if self.oldest_pending_since == 0 {
                "0".into()
            } else {
                now.saturating_sub(self.oldest_pending_since).to_string()
            },
        );
        gauge(
            "bridge_eth_total_locked_wei",
            "ETH held by Bridge.sol for Nebula",
            self.eth_total_locked.to_string(),
        );
        gauge(
            "bridge_nebula_total_minted_wei",
            "Bridged ETH minted on Nebula and not yet burned",
            self.nebula_total_minted.to_string(),
        );
        gauge(
            "bridge_backing_ok",
            "1 if Nebula's minted supply is covered by the ETH locked, 0 if not, -1 unknown",
            match self.backed {
                Some(true) => "1".into(),
                Some(false) => "0".into(),
                None => "-1".into(),
            },
        );
        out
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Minimal HTTP server: every request gets the metrics.
async fn serve_metrics(port: u16, health: Arc<Mutex<Health>>) -> Result<()> {
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;
    info!("📈 Metrics on :{}/metrics", port);
    loop {
        let (mut socket, _) = listener.accept().await?;
        let body = health.lock().map(|h| h.render()).unwrap_or_default();
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            let _ = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut buf)).await;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = socket.write_all(response.as_bytes()).await;
        });
    }
}

/// Whether minted-and-not-burned on Nebula is covered by the ETH locked.
fn is_backed(eth_total_locked: u128, nebula_total_minted: u128) -> bool {
    nebula_total_minted <= eth_total_locked
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PendingLock {
    eth_tx_hash: String,
    recipient: String,
    amount: String,
    /// Polls since the lock reached the attestation threshold.
    #[serde(default)]
    ready_polls: u64,
    /// Unix time this relayer first saw the lock (for the backlog alert).
    #[serde(default)]
    seen_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct State {
    next_block: u64,
    /// Lock `messageId` → lock, until it is minted on Nebula.
    pending: BTreeMap<u64, PendingLock>,
}

impl State {
    fn load(path: &PathBuf, start_block: u64) -> State {
        std::fs::read(path)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or(State {
                next_block: start_block,
                pending: BTreeMap::new(),
            })
    }

    fn save(&self, path: &PathBuf) -> Result<()> {
        let tmp = path.with_extension("tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

struct Relayer {
    args: Args,
    http: reqwest::Client,
    key: ed25519_dalek::SigningKey,
    submitter: ed25519_dalek::SigningKey,
    /// The Ethereum chain and contract attestations are bound to.
    eth_side: EthBridgeId,
    state: State,
    health: Arc<Mutex<Health>>,
}

impl PendingLock {
    fn lock(&self, message_id: u64) -> Result<EthLock> {
        Ok(EthLock {
            message_id,
            eth_tx_hash: bridge::decode_fixed(&self.eth_tx_hash)
                .ok_or_else(|| anyhow!("bad tx hash"))?,
            recipient: bridge::decode_fixed(&self.recipient)
                .ok_or_else(|| anyhow!("bad recipient"))?,
            amount: self.amount.parse()?,
        })
    }
}

fn parse_key(hex_seed: &str) -> Result<ed25519_dalek::SigningKey> {
    let seed: [u8; 32] =
        bridge::decode_fixed(hex_seed).ok_or_else(|| anyhow!("key must be 32 hex bytes"))?;
    Ok(ed25519_dalek::SigningKey::from_bytes(&seed))
}

impl Relayer {
    async fn eth(&self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        let res: serde_json::Value = self
            .http
            .post(&self.args.eth_rpc)
            .json(&serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
            .send()
            .await?
            .json()
            .await?;
        if let Some(err) = res.get("error") {
            bail!("{} failed: {}", method, err);
        }
        Ok(res
            .get("result")
            .cloned()
            .unwrap_or(serde_json::Value::Null))
    }

    /// Scan newly confirmed Ethereum blocks for bridge locks.
    async fn scan(&mut self) -> Result<()> {
        let head = self.eth("eth_blockNumber", serde_json::json!([])).await?;
        let head =
            u64::from_str_radix(head.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16)?;
        // A block has `confirmations` confirmations when head - n + 1 >= it.
        let Some(safe) = (head + 1).checked_sub(self.args.confirmations.max(1)) else {
            return Ok(());
        };
        while self.state.next_block <= safe {
            let from = self.state.next_block;
            let to = safe.min(from + 999);
            let logs = self
                .eth(
                    "eth_getLogs",
                    serde_json::json!([{
                        "address": self.args.bridge,
                        "fromBlock": format!("0x{:x}", from),
                        "toBlock": format!("0x{:x}", to),
                        "topics": [bridge::TOKENS_LOCKED_TOPIC],
                    }]),
                )
                .await?;
            for log in logs.as_array().into_iter().flatten() {
                let tx = log
                    .get("transactionHash")
                    .and_then(|h| h.as_str())
                    .unwrap_or_default()
                    .to_lowercase();
                match bridge::parse_tokens_locked_log(log, &self.args.bridge) {
                    Ok(Some(lock)) => {
                        info!(
                            "🔒 ETH lock #{} ({}) — {} wei to 0x{}",
                            lock.message_id,
                            short(&tx),
                            lock.amount,
                            hex::encode(lock.recipient)
                        );
                        self.state
                            .pending
                            .entry(lock.message_id)
                            .or_insert(PendingLock {
                                eth_tx_hash: format!("0x{}", hex::encode(lock.eth_tx_hash)),
                                recipient: format!("0x{}", hex::encode(lock.recipient)),
                                amount: lock.amount.to_string(),
                                ready_polls: 0,
                                seen_at: unix_now(),
                            });
                    }
                    Ok(None) => {}
                    Err(e) => warn!("Skipping lock in {}: {}", short(&tx), e),
                }
            }
            self.state.next_block = to + 1;
            self.state.save(&self.args.state_file)?;
        }
        Ok(())
    }

    /// Read both sides' totals and check the backing. `Ok(false)` means the
    /// bridge is under-collateralized and nothing may be attested.
    async fn check_backing(&mut self) -> Result<bool> {
        let call = serde_json::json!([
            { "to": self.args.bridge, "data": format!("0x{}{}", TOTAL_LOCKED_SELECTOR, "0".repeat(64)) },
            "latest"
        ]);
        let locked = self.eth("eth_call", call).await?;
        let locked = locked.as_str().unwrap_or("0x").trim_start_matches("0x");
        // uint256; anything above u128 is more than enough backing.
        let eth_total_locked =
            if locked.len() > 32 && locked[..locked.len() - 32].bytes().any(|b| b != b'0') {
                u128::MAX
            } else {
                u128::from_str_radix(&locked[locked.len().saturating_sub(32)..], 16).unwrap_or(0)
            };
        let status = self.nebula_get("/bridge/status").await?;
        let nebula_total_minted: u128 = status["total_minted"]
            .as_str()
            .ok_or_else(|| anyhow!("/bridge/status has no total_minted"))?
            .parse()?;
        let backed = is_backed(eth_total_locked, nebula_total_minted);
        if let Ok(mut h) = self.health.lock() {
            h.eth_total_locked = eth_total_locked;
            h.nebula_total_minted = nebula_total_minted;
            h.backed = Some(backed);
        }
        if !backed {
            error!(
                "🚨 BRIDGE UNDER-COLLATERALIZED: Nebula has {} wei minted but Bridge.sol holds only {} wei. Not attesting until this is resolved.",
                nebula_total_minted, eth_total_locked
            );
        }
        Ok(backed)
    }

    fn update_health(&self) {
        if let Ok(mut h) = self.health.lock() {
            h.last_success = unix_now();
            h.eth_next_block = self.state.next_block;
            h.pending_locks = self.state.pending.len();
            h.oldest_pending_since = self
                .state
                .pending
                .values()
                .map(|p| p.seen_at)
                .filter(|t| *t > 0)
                .min()
                .unwrap_or(0);
        }
    }

    /// Attest every pending lock and submit the ones that are ready.
    async fn process_pending(&mut self) -> Result<()> {
        let me = hex::encode(self.key.verifying_key().to_bytes());
        let ours = format!("0x{}", hex::encode(self.eth_side.address));
        let locks: Vec<(u64, PendingLock)> = self
            .state
            .pending
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        for (id, pending) in locks {
            let status = match self
                .nebula_get(&format!("/bridge/attestations/{}", id))
                .await
            {
                Ok(s) => s,
                Err(e) => {
                    warn!("No Nebula node reachable: {}", e);
                    return Ok(());
                }
            };
            // Attest only for the contract and chain Nebula trusts.
            let theirs = status["eth_bridge"].as_str().unwrap_or_default();
            if !theirs.eq_ignore_ascii_case(&ours)
                || status["eth_chain_id"].as_u64() != Some(self.eth_side.chain_id)
            {
                warn!(
                    "Nebula's bridge config ({} on chain {}) is not this relayer's ({} on chain {}); not attesting",
                    theirs, status["eth_chain_id"], ours, self.eth_side.chain_id
                );
                return Ok(());
            }
            if status["minted"].as_bool() == Some(true) {
                info!("✅ Lock #{} is minted on Nebula", id);
                self.state.pending.remove(&id);
                continue;
            }
            let lock = pending.lock(id)?;

            // Post our attestation to every node (idempotent), so the pool is
            // complete wherever the mint gets assembled.
            let attestation = bridge::attest(&self.key, self.args.chain_id, &self.eth_side, &lock);
            let body = serde_json::json!({
                "message_id": id,
                "eth_tx_hash": pending.eth_tx_hash,
                "recipient": pending.recipient,
                "amount": pending.amount,
                "attestation": attestation,
            });
            for url in &self.args.nebula_rpc {
                match self.post(url, "/bridge/attestations", &body).await {
                    Ok(r) if r.get("error").is_some() => {
                        warn!("{} refused attestation: {}", url, r["error"])
                    }
                    Ok(_) => {}
                    Err(e) => debug!("{} unreachable: {}", url, e),
                }
            }

            // Attestations for exactly this lock, from any node's pool.
            let threshold = status["threshold"].as_u64().unwrap_or(u64::MAX);
            let mut attestations: BTreeMap<String, Attestation> = BTreeMap::new();
            attestations.insert(me.clone(), attestation);
            for url in &self.args.nebula_rpc {
                let Ok(s) = self.get(url, &format!("/bridge/attestations/{}", id)).await else {
                    continue;
                };
                for entry in s["entries"].as_array().into_iter().flatten() {
                    let same = entry["recipient"]
                        .as_str()
                        .is_some_and(|r| r.eq_ignore_ascii_case(&pending.recipient))
                        && entry["eth_tx_hash"]
                            .as_str()
                            .is_some_and(|h| h.eq_ignore_ascii_case(&pending.eth_tx_hash))
                        && entry["amount"].as_str() == Some(pending.amount.as_str());
                    if !same {
                        continue;
                    }
                    for a in entry["attestations"].as_array().into_iter().flatten() {
                        if let Ok(a) = serde_json::from_value::<Attestation>(a.clone()) {
                            attestations.insert(a.relayer.to_lowercase(), a);
                        }
                    }
                }
            }
            if (attestations.len() as u64) < threshold {
                debug!(
                    "Lock #{}: {}/{} attestations",
                    id,
                    attestations.len(),
                    threshold
                );
                continue;
            }

            // Take turns: relayer i submits after waiting i polls, so the
            // first in line normally mints and the others see it minted.
            let mut relayers: Vec<String> = status["relayers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|r| {
                    r.as_str()
                        .map(|s| s.trim_start_matches("0x").to_lowercase())
                })
                .collect();
            relayers.sort();
            let n = relayers.len().max(1);
            let pos = relayers.iter().position(|r| *r == me).unwrap_or(0);
            let turn = (pos + n - (id as usize % n)) % n;
            let ready = self.state.pending.get_mut(&id).map(|l| {
                l.ready_polls += 1;
                l.ready_polls
            });
            if ready.unwrap_or(0) <= turn as u64 * 2 {
                continue;
            }
            let mint = BridgeMint::new(&lock, attestations.into_values().collect());
            match self.submit_mint(&mint).await {
                Ok(hash) => info!("🌉 Submitted mint for lock #{} (tx {})", id, short(&hash)),
                Err(e) => warn!("Mint submission for lock #{} failed: {}", id, e),
            }
        }
        self.state.save(&self.args.state_file)?;
        Ok(())
    }

    async fn submit_mint(&self, mint: &BridgeMint) -> Result<String> {
        let sender = common::crypto::derive_address_from_public_key(
            &self.submitter.verifying_key().to_bytes(),
        );
        let balance = self
            .nebula_get(&format!("/balance/{}", hex::encode(sender)))
            .await?;
        let nonce = balance["nonce"].as_u64().unwrap_or(0);
        let mut tx = Transaction::simple_transfer(sender, [0; 20], 0, nonce, self.args.chain_id);
        tx.to = None;
        tx.payload = mint.to_payload();
        tx.gas_limit = 100_000;
        tx.max_priority_fee_per_gas = 1_000_000_000;
        tx.sign_with(&self.submitter);
        let mut last_err = anyhow!("no Nebula node reachable");
        for url in &self.args.nebula_rpc {
            match self
                .post(url, "/submit_tx", &serde_json::to_value(&tx)?)
                .await
            {
                Ok(serde_json::Value::String(hash)) => return Ok(hash),
                Ok(r) => {
                    let status = r["status"].as_str().unwrap_or_default();
                    if status.starts_with("error") {
                        last_err = anyhow!("{}", status);
                        continue;
                    }
                    return Ok(r["hash"].as_str().unwrap_or_default().to_string());
                }
                Err(e) => last_err = e,
            }
        }
        Err(last_err)
    }

    async fn get(&self, base: &str, path: &str) -> Result<serde_json::Value> {
        Ok(self
            .http
            .get(format!("{}{}", base, path))
            .send()
            .await?
            .json()
            .await?)
    }

    async fn post(
        &self,
        base: &str,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        let text = self
            .http
            .post(format!("{}{}", base, path))
            .json(body)
            .send()
            .await?
            .text()
            .await?;
        serde_json::from_str(&text).or_else(|_| Ok(serde_json::json!({ "status": text })))
    }

    /// First reachable node.
    async fn nebula_get(&self, path: &str) -> Result<serde_json::Value> {
        let mut last = anyhow!("no Nebula RPC configured");
        for url in &self.args.nebula_rpc {
            match self.get(url, path).await {
                Ok(v) => return Ok(v),
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

fn short(h: &str) -> &str {
    &h[..h.len().min(12)]
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    let key = parse_key(&args.relayer_key).context("RELAYER_KEY")?;
    let submitter = match &args.submitter_key {
        Some(k) => parse_key(k).context("SUBMITTER_KEY")?,
        None => key.clone(),
    };
    let state = State::load(&args.state_file, args.start_block);
    info!(
        "Relayer {} — Ethereum {} bridge {} from block {}, {} Nebula node(s), {} confirmations",
        hex::encode(key.verifying_key().to_bytes()),
        args.eth_rpc,
        args.bridge,
        state.next_block,
        args.nebula_rpc.len(),
        args.confirmations
    );
    let poll = Duration::from_millis(args.poll_ms);
    let address: [u8; 20] = bridge::decode_fixed(&args.bridge)
        .ok_or_else(|| anyhow!("ETH_BRIDGE_ADDRESS must be a 20-byte hex address"))?;
    let mut relayer = Relayer {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?,
        args,
        key,
        submitter,
        eth_side: EthBridgeId {
            chain_id: 0,
            address,
        },
        state,
        health: Arc::new(Mutex::new(Health::default())),
    };
    if let Some(port) = relayer.args.metrics_port {
        let health = relayer.health.clone();
        tokio::spawn(async move {
            if let Err(e) = serve_metrics(port, health).await {
                error!("Metrics server stopped: {}", e);
            }
        });
    }
    // Attestations are bound to the chain the RPC actually serves.
    let chain = relayer
        .eth("eth_chainId", serde_json::json!([]))
        .await
        .context("eth_chainId")?;
    relayer.eth_side.chain_id =
        u64::from_str_radix(chain.as_str().unwrap_or("0x0").trim_start_matches("0x"), 16)?;
    info!("Ethereum chain id {}", relayer.eth_side.chain_id);
    loop {
        let scanned = relayer.scan().await;
        if let Err(e) = &scanned {
            warn!("Ethereum scan failed: {}", e);
        }
        match relayer.check_backing().await {
            Ok(true) => match relayer.process_pending().await {
                Ok(()) if scanned.is_ok() => relayer.update_health(),
                Ok(()) => {}
                Err(e) => warn!("Processing pending locks failed: {}", e),
            },
            Ok(false) => {} // logged; attesting is paused
            Err(e) => warn!("Backing check failed: {}", e),
        }
        tokio::time::sleep(poll).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backing_requires_locked_to_cover_minted() {
        assert!(is_backed(100, 100));
        assert!(is_backed(100, 40)); // burned on Nebula, unlock still pending
        assert!(!is_backed(99, 100));
        assert!(is_backed(0, 0));
    }

    #[test]
    fn metrics_render_backlog_and_backing() {
        let h = Health {
            last_success: 1,
            pending_locks: 2,
            oldest_pending_since: unix_now() - 120,
            eth_total_locked: 5,
            nebula_total_minted: 6,
            backed: Some(false),
            ..Health::default()
        };
        let out = h.render();
        assert!(out.contains("relayer_pending_locks 2\n"));
        assert!(out.contains("bridge_backing_ok 0\n"));
        assert!(out.contains("bridge_nebula_total_minted_wei 6\n"));
        let age: u64 = out
            .lines()
            .find_map(|l| l.strip_prefix("relayer_oldest_pending_lock_age_seconds "))
            .unwrap()
            .parse()
            .unwrap();
        assert!((120..130).contains(&age));
        assert!(Health::default()
            .render()
            .contains("bridge_backing_ok -1\n"));
    }
}
