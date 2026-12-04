//! Load generator for a Nebula network.
//!
//! 1. Funds `--accounts` fresh keys from `--funder-key` (a funded account).
//! 2. Sends signed native transfers from them at `--tps` for `--duration`
//!    seconds, spread over the `--rpc` endpoints.
//! 3. Follows the chain and reports what was included: throughput, latency
//!    from submission to the block being visible over RPC, block intervals
//!    and fill, and why submissions were rejected.
//!
//! ```text
//! cargo run --release -p loadgen -- \
//!   --rpc http://127.0.0.1:39712,http://127.0.0.1:39722 \
//!   --funder-key <64 hex> --accounts 200 --tps 300 --duration 60
//! ```
//!
//! Each node's `api.rate_limit` (requests per minute per IP) must allow the
//! rate, or submissions are refused with HTTP 429.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use clap::Parser;
use common::crypto::SigningKey;
use common::types::{Address, Transaction};
use tokio::sync::{Mutex, Semaphore};

const NBL: u128 = 1_000_000_000_000_000_000;
/// The mempool accepts nonces at most this far ahead of the account's.
const NONCE_WINDOW: u64 = 100;

#[derive(Parser, Debug, Clone)]
#[command(about = "Send signed transfers at a target rate and measure inclusion")]
struct Args {
    /// RPC endpoints (comma separated); submissions rotate over them.
    #[arg(long, value_delimiter = ',', default_value = "http://127.0.0.1:8545")]
    rpc: Vec<String>,
    /// ML-DSA-65 key seed (64 hex) of a funded account.
    #[arg(long, env = "LOADGEN_FUNDER_KEY")]
    funder_key: String,
    /// Numeric chain ID.
    #[arg(long, default_value_t = 1)]
    chain_id: u64,
    /// Sending accounts (more accounts = less nonce contention).
    #[arg(long, default_value_t = 200)]
    accounts: usize,
    /// Target submissions per second.
    #[arg(long, default_value_t = 100)]
    tps: u64,
    /// Seconds of load.
    #[arg(long, default_value_t = 30)]
    duration: u64,
    /// Seconds to keep following the chain after the load stops.
    #[arg(long, default_value_t = 30)]
    settle: u64,
    /// NBL given to each sending account.
    #[arg(long, default_value_t = 10)]
    fund: u128,
    /// Concurrent HTTP submissions.
    #[arg(long, default_value_t = 256)]
    concurrency: usize,
    /// Seed for the sending keys (same seed = same accounts).
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Print the report as JSON.
    #[arg(long)]
    json: bool,
    /// Send every transaction with its 1,952-byte public key. By default
    /// each account registers its key with one warm-up transaction and
    /// then leaves it out.
    #[arg(long)]
    with_keys: bool,
}

struct Rpc {
    http: reqwest::Client,
    urls: Vec<String>,
    next: AtomicU64,
}

impl Rpc {
    fn url(&self) -> &str {
        let i = self.next.fetch_add(1, Ordering::Relaxed) as usize % self.urls.len();
        &self.urls[i]
    }

    async fn get(&self, path: &str) -> Result<serde_json::Value> {
        let url = format!("{}{}", self.urls[0], path);
        Ok(self.http.get(&url).send().await?.json().await?)
    }

    /// `Ok(hash)` if the pool accepted it, `Err(reason)` otherwise.
    async fn submit(&self, tx: &Transaction) -> std::result::Result<String, String> {
        self.submit_to(self.url(), tx).await
    }

    /// Submit to the first endpoint, the one `account` reads. Funding uses
    /// it: the nonce window is checked against the receiving node's state,
    /// which another endpoint may not have caught up to yet.
    async fn submit_first(&self, tx: &Transaction) -> std::result::Result<String, String> {
        self.submit_to(&self.urls[0], tx).await
    }

    async fn submit_to(&self, base: &str, tx: &Transaction) -> std::result::Result<String, String> {
        let url = format!("{}/submit_tx", base);
        let resp = self
            .http
            .post(&url)
            .json(tx)
            .send()
            .await
            .map_err(|e| format!("http: {}", short(&e.to_string())))?;
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err("rate limited (429)".into());
        }
        let body: serde_json::Value = resp.json().await.map_err(|e| format!("body: {}", e))?;
        match body.get("status").and_then(|s| s.as_str()) {
            Some("success") => Ok(body["hash"].as_str().unwrap_or_default().to_string()),
            Some(other) => Err(normalize(other)),
            None => Err(format!("unexpected response: {}", body)),
        }
    }

    async fn account(&self, address: &Address) -> Result<(u128, u64)> {
        let v = self.account_json(address).await?;
        let balance = v["balance"].as_str().unwrap_or("0").parse().unwrap_or(0);
        Ok((balance, v["nonce"].as_u64().unwrap_or(0)))
    }

    async fn account_json(&self, address: &Address) -> Result<serde_json::Value> {
        self.get(&format!("/balance/0x{}", hex::encode(address)))
            .await
    }

    async fn key_registered(&self, address: &Address) -> Result<bool> {
        Ok(self.account_json(address).await?["public_key_registered"] == true)
    }

    async fn height(&self) -> Result<u64> {
        let v = self.get("/block/latest").await?;
        v["block"]["header"]["slot"]
            .as_u64()
            .ok_or_else(|| anyhow!("no latest block: {}", v))
    }

    async fn block(&self, height: u64) -> Result<Option<serde_json::Value>> {
        let v = self.get(&format!("/block/{}", height)).await?;
        Ok(v.get("block").filter(|b| !b.is_null()).cloned())
    }

    async fn base_fee(&self) -> Result<u64> {
        let v = self.get("/gas_price").await?;
        v["base_fee"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(|| anyhow!("no base fee: {}", v))
    }
}

fn short(s: &str) -> String {
    s.chars().take(80).collect()
}

/// Group rejection reasons (strip numbers so they aggregate).
fn normalize(reason: &str) -> String {
    let s: String = reason
        .chars()
        .map(|c| if c.is_ascii_digit() { '#' } else { c })
        .collect();
    let mut out = String::new();
    for c in s.chars() {
        if !(c == '#' && out.ends_with('#')) {
            out.push(c);
        }
    }
    short(&out)
}

fn transfer(
    key: &SigningKey,
    nonce: u64,
    to: Address,
    value: u128,
    chain_id: u64,
    max_fee: u64,
    tip: u64,
) -> Transaction {
    let mut tx = Transaction {
        sender: [0; 20],
        nonce,
        public_key: Vec::new(),
        payload: vec![],
        signature: vec![],
        gas_limit: common::types::intrinsic_gas(&[]),
        max_fee_per_gas: max_fee,
        max_priority_fee_per_gas: tip,
        chain_id: Some(chain_id),
        to: Some(to),
        value,
    };
    tx.sign_with(key);
    tx
}

/// `transfer`, leaving out the public key (already registered on-chain).
fn transfer_keyless(
    key: &SigningKey,
    nonce: u64,
    to: Address,
    value: u128,
    chain_id: u64,
    max_fee: u64,
    tip: u64,
) -> Transaction {
    let mut tx = transfer(key, nonce, to, value, chain_id, max_fee, tip);
    tx.sign_without_key(key);
    tx
}

/// Register every sender's public key: one keyed transaction each from
/// those without, then wait until all are on-chain.
async fn register_keys(
    rpc: &Rpc,
    senders: &[SigningKey],
    chain_id: u64,
    fee: (u64, u64),
) -> Result<()> {
    let mut pending = Vec::new();
    for s in senders {
        if !rpc.key_registered(&address(s)).await? {
            pending.push(s);
        }
    }
    eprintln!("registering the public keys of {} accounts", pending.len());
    for s in &pending {
        let (_, nonce) = rpc.account(&address(s)).await?;
        let tx = transfer(s, nonce, [0x5e; 20], 1, chain_id, fee.0, fee.1);
        rpc.submit_first(&tx)
            .await
            .map_err(|e| anyhow!("key registration refused: {}", e))?;
    }
    let deadline = Instant::now() + Duration::from_secs(180);
    for s in &pending {
        while !rpc.key_registered(&address(s)).await? {
            if Instant::now() > deadline {
                bail!("key registration stalled");
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    Ok(())
}

fn address(key: &SigningKey) -> Address {
    common::crypto::derive_address_from_public_key(&key.public_key())
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted[i]
}

/// Fund every sender from the funder, staying inside the nonce window.
async fn fund(
    rpc: &Rpc,
    args: &Args,
    funder: &SigningKey,
    senders: &[SigningKey],
    fee: (u64, u64),
) -> Result<()> {
    let funder_addr = address(funder);
    let amount = args.fund * NBL;
    let (balance, mut nonce) = rpc.account(&funder_addr).await?;
    let needed = amount * senders.len() as u128;
    if balance < needed {
        bail!(
            "funder 0x{} has {} wei, needs {}",
            hex::encode(funder_addr),
            balance,
            needed
        );
    }
    let mut pending = Vec::new();
    for s in senders {
        let (have, _) = rpc.account(&address(s)).await?;
        if have < amount / 2 {
            pending.push(address(s));
        }
    }
    eprintln!(
        "funding {} of {} accounts with {} NBL each",
        pending.len(),
        senders.len(),
        args.fund
    );
    for chunk in pending.chunks((NONCE_WINDOW as usize) - 10) {
        let start = nonce;
        for to in chunk {
            let tx = transfer(funder, nonce, *to, amount, args.chain_id, fee.0, fee.1);
            rpc.submit_first(&tx)
                .await
                .map_err(|e| anyhow!("funding transfer refused: {}", e))?;
            nonce += 1;
        }
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let (_, onchain) = rpc.account(&funder_addr).await?;
            if onchain >= nonce {
                break;
            }
            if Instant::now() > deadline {
                bail!(
                    "funding stalled: funder nonce {} of {} (from {})",
                    onchain,
                    nonce,
                    start
                );
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Observed {
    /// tx hash → (height, when its block was first seen)
    included: HashMap<[u8; 32], (u64, Instant)>,
    /// height → (seen at, tx count, gas used)
    blocks: BTreeMap<u64, (Instant, usize, u64)>,
}

/// Follow the chain from `from` until `stop`, recording every block.
async fn follow(rpc: Arc<Rpc>, from: u64, stop: Instant, seen: Arc<Mutex<Observed>>) -> Result<()> {
    let mut h = from;
    while Instant::now() < stop {
        match rpc.block(h).await {
            Ok(Some(block)) => {
                let now = Instant::now();
                let txs = block["extrinsics"].as_array().cloned().unwrap_or_default();
                let gas = block["header"]["gas_used"].as_u64().unwrap_or(0);
                let mut obs = seen.lock().await;
                for tx in &txs {
                    if let Ok(tx) = serde_json::from_value::<Transaction>(tx.clone()) {
                        obs.included.insert(tx.hash(), (h, now));
                    }
                }
                obs.blocks.insert(h, (now, txs.len(), gas));
                h += 1;
            }
            Ok(None) => tokio::time::sleep(Duration::from_millis(50)).await,
            Err(e) => {
                eprintln!("block {}: {}", h, e);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        }
    }
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    if args.accounts == 0 || args.tps == 0 {
        bail!("--accounts and --tps must be positive");
    }
    let seed: [u8; 32] = hex::decode(args.funder_key.trim_start_matches("0x"))?
        .try_into()
        .map_err(|_| anyhow!("--funder-key must be 32 bytes of hex"))?;
    let funder = SigningKey::from_seed(seed);
    let rpc = Arc::new(Rpc {
        http: reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .pool_max_idle_per_host(args.concurrency)
            .build()?,
        urls: args
            .rpc
            .iter()
            .map(|u| u.trim_end_matches('/').to_string())
            .collect(),
        next: AtomicU64::new(0),
    });

    let senders: Vec<SigningKey> = (0..args.accounts)
        .map(|i| {
            let mut s = [0u8; 32];
            s[..8].copy_from_slice(&args.seed.to_le_bytes());
            s[8..16].copy_from_slice(&(i as u64).to_le_bytes());
            s[16] = 0x4c; // 'L'
            SigningKey::from_seed(s)
        })
        .collect();

    let base_fee = rpc.base_fee().await.context("reading /gas_price")?;
    // Leave room for the base fee to rise under load.
    let tip = 1_000_000_000u64;
    let max_fee = base_fee.saturating_mul(4).saturating_add(tip);
    fund(&rpc, &args, &funder, &senders, (max_fee, tip)).await?;
    if !args.with_keys {
        register_keys(&rpc, &senders, args.chain_id, (max_fee, tip)).await?;
    }

    let mut nonces = Vec::with_capacity(senders.len());
    for s in &senders {
        nonces.push(rpc.account(&address(s)).await?.1);
    }
    let nonces: Arc<Vec<AtomicU64>> = Arc::new(nonces.into_iter().map(AtomicU64::new).collect());
    let senders = Arc::new(senders);

    let start_height = rpc.height().await?;
    let load_start = Instant::now();
    let load_end = load_start + Duration::from_secs(args.duration);
    let follow_end = load_end + Duration::from_secs(args.settle);
    let seen = Arc::new(Mutex::new(Observed::default()));
    let follower = tokio::spawn(follow(
        rpc.clone(),
        start_height + 1,
        follow_end,
        seen.clone(),
    ));

    let submitted: Arc<Mutex<HashMap<[u8; 32], Instant>>> = Arc::new(Mutex::new(HashMap::new()));
    let rejected: Arc<Mutex<HashMap<String, u64>>> = Arc::new(Mutex::new(HashMap::new()));
    let sent = Arc::new(AtomicU64::new(0));
    let permits = Arc::new(Semaphore::new(args.concurrency));
    let interval = Duration::from_secs_f64(1.0 / args.tps as f64);
    eprintln!(
        "load: {} tx/s for {} s from {} accounts over {} endpoint(s), from height {}",
        args.tps,
        args.duration,
        senders.len(),
        rpc.urls.len(),
        start_height
    );

    let mut tick = tokio::time::interval(interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
    let mut i: usize = 0;
    let sink: [u8; 20] = [0x5e; 20];
    while Instant::now() < load_end {
        tick.tick().await;
        let idx = i % senders.len();
        i += 1;
        let permit = permits.clone().acquire_owned().await?;
        let (rpc, senders, nonces) = (rpc.clone(), senders.clone(), nonces.clone());
        let (submitted, rejected, sent) = (submitted.clone(), rejected.clone(), sent.clone());
        let chain_id = args.chain_id;
        let make = if args.with_keys {
            transfer
        } else {
            transfer_keyless
        };
        tokio::spawn(async move {
            let nonce = nonces[idx].fetch_add(1, Ordering::SeqCst);
            let tx = make(&senders[idx], nonce, sink, 1, chain_id, max_fee, tip);
            let hash = tx.hash();
            let at = Instant::now();
            sent.fetch_add(1, Ordering::Relaxed);
            match rpc.submit(&tx).await {
                Ok(_) => {
                    submitted.lock().await.insert(hash, at);
                }
                Err(reason) => {
                    // The nonce was not used: later ones from this account
                    // will be refused as too far ahead until it is resynced.
                    *rejected.lock().await.entry(reason).or_default() += 1;
                    if let Ok((_, onchain)) = rpc.account(&address(&senders[idx])).await {
                        nonces[idx].fetch_max(onchain, Ordering::SeqCst);
                    }
                }
            }
            drop(permit);
        });
    }
    // Let in-flight submissions finish.
    let _ = permits.acquire_many(args.concurrency as u32).await?;
    let load_secs = load_start.elapsed().as_secs_f64();
    eprintln!("load done; following the chain for {} s more", args.settle);
    follower.await??;

    // ------------------------------------------------------------------
    let submitted = submitted.lock().await;
    let rejected = rejected.lock().await;
    let obs = seen.lock().await;
    let mut latencies: Vec<f64> = Vec::new();
    let mut heights: Vec<u64> = Vec::new();
    for (hash, at) in submitted.iter() {
        if let Some((h, seen_at)) = obs.included.get(hash) {
            latencies.push(seen_at.saturating_duration_since(*at).as_secs_f64());
            heights.push(*h);
        }
    }
    latencies.sort_by(|a, b| a.total_cmp(b));
    let included = latencies.len() as u64;
    let (first_h, last_h) = (
        heights.iter().min().copied().unwrap_or(0),
        heights.iter().max().copied().unwrap_or(0),
    );
    // Throughput: our transactions over the span of blocks that carried them
    // (from the block before the first, to the last).
    let span = match (
        obs.blocks
            .get(&first_h.saturating_sub(1))
            .or(obs.blocks.get(&first_h)),
        obs.blocks.get(&last_h),
    ) {
        (Some(a), Some(b)) => b.0.saturating_duration_since(a.0).as_secs_f64(),
        _ => 0.0,
    };
    let throughput = if span > 0.0 {
        included as f64 / span
    } else {
        0.0
    };
    let blocks: Vec<_> = obs.blocks.range(first_h..=last_h).collect();
    let intervals: Vec<f64> = blocks
        .windows(2)
        .map(|w| w[1].1 .0.saturating_duration_since(w[0].1 .0).as_secs_f64())
        .collect();
    let mean = |v: &[f64]| {
        if v.is_empty() {
            0.0
        } else {
            v.iter().sum::<f64>() / v.len() as f64
        }
    };
    let fills: Vec<f64> = blocks.iter().map(|(_, b)| b.1 as f64).collect();
    let max_fill = blocks.iter().map(|(_, b)| b.1).max().unwrap_or(0);
    let mut reasons: Vec<_> = rejected.iter().collect();
    reasons.sort_by(|a, b| b.1.cmp(a.1));

    let report = serde_json::json!({
        "target_tps": args.tps,
        "duration_s": args.duration,
        "accounts": args.accounts,
        "endpoints": rpc.urls.len(),
        "sent": sent.load(Ordering::Relaxed),
        "offered_tps": sent.load(Ordering::Relaxed) as f64 / load_secs,
        "accepted": submitted.len(),
        "rejected": rejected.values().sum::<u64>(),
        "included": included,
        "not_included": submitted.len() as u64 - included,
        "included_tps": throughput,
        "latency_s": {
            "p50": percentile(&latencies, 0.50),
            "p95": percentile(&latencies, 0.95),
            "p99": percentile(&latencies, 0.99),
            "max": latencies.last().copied().unwrap_or(0.0),
        },
        "blocks": {
            "heights": [first_h, last_h],
            "count": blocks.len(),
            "mean_interval_s": mean(&intervals),
            "max_interval_s": intervals.iter().copied().fold(0.0, f64::max),
            "mean_txs": mean(&fills),
            "max_txs": max_fill,
        },
        "rejections": reasons.iter().take(8).map(|(r, n)| serde_json::json!({"reason": r, "count": n})).collect::<Vec<_>>(),
    });
    if args.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("== Nebula load test ==");
        println!(
            "offered   {:.1} tx/s ({} sent in {:.1} s, {} accounts, {} endpoint(s))",
            report["offered_tps"].as_f64().unwrap_or(0.0),
            report["sent"],
            load_secs,
            args.accounts,
            rpc.urls.len()
        );
        println!(
            "accepted  {}   rejected {}   included {}   not included {}",
            report["accepted"], report["rejected"], included, report["not_included"]
        );
        println!(
            "included  {:.1} tx/s over {:.1} s (blocks {}..={})",
            throughput, span, first_h, last_h
        );
        println!(
            "latency   p50 {:.2} s   p95 {:.2} s   p99 {:.2} s   max {:.2} s (submit -> block visible over RPC)",
            percentile(&latencies, 0.5),
            percentile(&latencies, 0.95),
            percentile(&latencies, 0.99),
            latencies.last().copied().unwrap_or(0.0)
        );
        println!(
            "blocks    {} blocks, interval mean {:.2} s / max {:.2} s, txs per block mean {:.0} / max {}",
            blocks.len(),
            mean(&intervals),
            intervals.iter().copied().fold(0.0, f64::max),
            mean(&fills),
            max_fill
        );
        for (reason, n) in reasons.iter().take(8) {
            println!("rejected  {:>6} x {}", n, reason);
        }
    }
    Ok(())
}
