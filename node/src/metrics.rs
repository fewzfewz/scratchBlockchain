use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// A Prometheus histogram with fixed upper bounds (cumulative on export).
pub struct Histogram {
    bounds: &'static [f64],
    /// One count per bound, plus the `+Inf` bucket.
    counts: Vec<AtomicU64>,
    /// Sum of observations, in micro-units, so it fits an atomic integer.
    sum_micros: AtomicU64,
}

impl Histogram {
    pub fn new(bounds: &'static [f64]) -> Self {
        Self {
            bounds,
            counts: (0..=bounds.len()).map(|_| AtomicU64::new(0)).collect(),
            sum_micros: AtomicU64::new(0),
        }
    }

    pub fn observe(&self, value: f64) {
        let i = self
            .bounds
            .iter()
            .position(|b| value <= *b)
            .unwrap_or(self.bounds.len());
        self.counts[i].fetch_add(1, Ordering::Relaxed);
        self.sum_micros
            .fetch_add((value.max(0.0) * 1e6) as u64, Ordering::Relaxed);
    }

    fn export(&self, out: &mut String, name: &str, help: &str) {
        out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} histogram\n"));
        let mut cumulative = 0;
        for (i, count) in self.counts.iter().enumerate() {
            cumulative += count.load(Ordering::Relaxed);
            let le = self
                .bounds
                .get(i)
                .map_or_else(|| "+Inf".to_string(), |b| b.to_string());
            out.push_str(&format!("{name}_bucket{{le=\"{le}\"}} {cumulative}\n"));
        }
        out.push_str(&format!(
            "{name}_sum {}\n{name}_count {cumulative}\n",
            self.sum_micros.load(Ordering::Relaxed) as f64 / 1e6
        ));
    }
}

const SECONDS_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];
const ROUND_BUCKETS: &[f64] = &[0.0, 1.0, 2.0, 3.0, 5.0, 10.0];
const INTERVAL_BUCKETS: &[f64] = &[1.0, 2.0, 3.0, 4.0, 6.0, 10.0, 20.0, 60.0];

/// Blockchain metrics for monitoring and observability
#[derive(Clone)]
pub struct Metrics {
    /// Total transactions processed
    pub total_transactions: Arc<AtomicU64>,
    /// Total blocks produced
    pub total_blocks: Arc<AtomicU64>,
    /// Current mempool size
    pub mempool_size: Arc<AtomicUsize>,
    /// Current peer count
    pub peer_count: Arc<AtomicUsize>,
    /// Last block time (unix timestamp)
    pub last_block_time: Arc<AtomicU64>,
    /// Finalized block height
    pub finalized_height: Arc<AtomicU64>,
    /// Total MEV protected transactions
    pub mev_protected_txs: Arc<AtomicU64>,
    /// Total account abstraction operations
    pub aa_operations: Arc<AtomicU64>,
    /// Current consensus round
    pub consensus_round: Arc<AtomicU64>,
    /// Network bytes received
    pub network_bytes_rx: Arc<AtomicU64>,
    /// Network bytes transmitted
    pub network_bytes_tx: Arc<AtomicU64>,
    /// Block production latency (ms)
    pub block_latency: Arc<AtomicU64>,
    /// Active validator count
    pub validator_count: Arc<AtomicUsize>,
    /// Total stake of the active validator set (u128: stake has 18 decimals,
    /// so a u64 truncated it).
    pub validator_stake_total: Arc<Mutex<u128>>,
    /// Time to verify, execute and commit a finalized block.
    pub block_apply_seconds: Arc<Histogram>,
    /// Time for the proposer to build a block.
    pub block_produce_seconds: Arc<Histogram>,
    /// Consensus round in which each block was committed (0 = first try;
    /// higher means timeouts, e.g. offline proposers).
    pub block_commit_round: Arc<Histogram>,
    /// Time to validate a received proposal (execution included).
    pub proposal_validate_seconds: Arc<Histogram>,
    /// Proposals this node refused to vote for.
    pub proposals_rejected: Arc<AtomicU64>,
    /// Time between consecutive finalized blocks applied by this node.
    pub block_interval_seconds: Arc<Histogram>,
    /// When the previous block was applied, for `block_interval_seconds`.
    last_applied: Arc<Mutex<Option<std::time::Instant>>>,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            total_transactions: Arc::new(AtomicU64::new(0)),
            total_blocks: Arc::new(AtomicU64::new(0)),
            mempool_size: Arc::new(AtomicUsize::new(0)),
            peer_count: Arc::new(AtomicUsize::new(0)),
            last_block_time: Arc::new(AtomicU64::new(0)),
            finalized_height: Arc::new(AtomicU64::new(0)),
            mev_protected_txs: Arc::new(AtomicU64::new(0)),
            aa_operations: Arc::new(AtomicU64::new(0)),
            consensus_round: Arc::new(AtomicU64::new(0)),
            network_bytes_rx: Arc::new(AtomicU64::new(0)),
            network_bytes_tx: Arc::new(AtomicU64::new(0)),
            block_latency: Arc::new(AtomicU64::new(0)),
            validator_count: Arc::new(AtomicUsize::new(0)),
            validator_stake_total: Arc::new(Mutex::new(0)),
            block_apply_seconds: Arc::new(Histogram::new(SECONDS_BUCKETS)),
            block_produce_seconds: Arc::new(Histogram::new(SECONDS_BUCKETS)),
            block_commit_round: Arc::new(Histogram::new(ROUND_BUCKETS)),
            proposal_validate_seconds: Arc::new(Histogram::new(SECONDS_BUCKETS)),
            proposals_rejected: Arc::new(AtomicU64::new(0)),
            block_interval_seconds: Arc::new(Histogram::new(INTERVAL_BUCKETS)),
            last_applied: Arc::new(Mutex::new(None)),
        }
    }

    pub fn record_transaction(&self) {
        self.total_transactions.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_block(&self) {
        self.total_blocks.fetch_add(1, Ordering::Relaxed);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        self.last_block_time.store(now, Ordering::Relaxed);
    }

    pub fn update_mempool_size(&self, size: usize) {
        self.mempool_size.store(size, Ordering::Relaxed);
    }

    pub fn update_peer_count(&self, count: usize) {
        self.peer_count.store(count, Ordering::Relaxed);
    }

    pub fn update_consensus_round(&self, round: u64) {
        self.consensus_round.store(round, Ordering::Relaxed);
    }

    pub fn update_network_bytes_rx(&self, bytes: u64) {
        self.network_bytes_rx.store(bytes, Ordering::Relaxed);
    }

    pub fn update_network_bytes_tx(&self, bytes: u64) {
        self.network_bytes_tx.store(bytes, Ordering::Relaxed);
    }

    pub fn update_finalized_height(&self, height: u64) {
        self.finalized_height.store(height, Ordering::Relaxed);
    }

    /// Record a finalized block applied now: feeds `block_interval_seconds`.
    /// Intervals across a sync burst are tiny and those across a restart
    /// are skipped (the first block after start has no predecessor).
    pub fn record_block_interval(&self) {
        if let Ok(mut last) = self.last_applied.lock() {
            let now = std::time::Instant::now();
            if let Some(prev) = last.replace(now) {
                self.block_interval_seconds
                    .observe(now.duration_since(prev).as_secs_f64());
            }
        }
    }

    pub fn update_validator_set(&self, count: usize, stake_total: u128) {
        self.validator_count.store(count, Ordering::Relaxed);
        if let Ok(mut total) = self.validator_stake_total.lock() {
            *total = stake_total;
        }
    }

    pub fn record_mev_protected_tx(&self) {
        self.mev_protected_txs.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_aa_operation(&self) {
        self.aa_operations.fetch_add(1, Ordering::Relaxed);
    }

    /// Get current transactions per second (TPS)
    pub fn get_tps(&self) -> f64 {
        let total_txs = self.total_transactions.load(Ordering::Relaxed);
        let last_block = self.last_block_time.load(Ordering::Relaxed);

        if last_block == 0 {
            return 0.0;
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        let elapsed = now.saturating_sub(last_block).max(1);
        total_txs as f64 / elapsed as f64
    }

    /// Export metrics in Prometheus format
    pub fn export_prometheus(&self) -> String {
        let mut output = String::new();

        output.push_str(
            "# HELP blockchain_transactions_total Total number of transactions processed\n",
        );
        output.push_str("# TYPE blockchain_transactions_total counter\n");
        output.push_str(&format!(
            "blockchain_transactions_total {}\n",
            self.total_transactions.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_blocks_total Total number of blocks produced\n");
        output.push_str("# TYPE blockchain_blocks_total counter\n");
        output.push_str(&format!(
            "blockchain_blocks_total {}\n",
            self.total_blocks.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_mempool_size Current mempool size\n");
        output.push_str("# TYPE blockchain_mempool_size gauge\n");
        output.push_str(&format!(
            "blockchain_mempool_size {}\n",
            self.mempool_size.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_peer_count Current peer count\n");
        output.push_str("# TYPE blockchain_peer_count gauge\n");
        output.push_str(&format!(
            "blockchain_peer_count {}\n",
            self.peer_count.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_finalized_height Finalized block height\n");
        output.push_str("# TYPE blockchain_finalized_height gauge\n");
        output.push_str(&format!(
            "blockchain_finalized_height {}\n",
            self.finalized_height.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_tps Transactions per second\n");
        output.push_str("# TYPE blockchain_tps gauge\n");
        output.push_str(&format!("blockchain_tps {:.2}\n", self.get_tps()));

        output.push_str("# HELP blockchain_mev_protected_txs_total MEV protected transactions\n");
        output.push_str("# TYPE blockchain_mev_protected_txs_total counter\n");
        output.push_str(&format!(
            "blockchain_mev_protected_txs_total {}\n",
            self.mev_protected_txs.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_aa_operations_total Account abstraction operations\n");
        output.push_str(&format!(
            "blockchain_aa_operations_total {}\n",
            self.aa_operations.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_consensus_round Current consensus round\n");
        output.push_str("# TYPE blockchain_consensus_round gauge\n");
        output.push_str(&format!(
            "blockchain_consensus_round {}\n",
            self.consensus_round.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_network_bytes_rx_total Total network bytes received\n");
        output.push_str("# TYPE blockchain_network_bytes_rx_total counter\n");
        output.push_str(&format!(
            "blockchain_network_bytes_rx_total {}\n",
            self.network_bytes_rx.load(Ordering::Relaxed)
        ));

        output
            .push_str("# HELP blockchain_network_bytes_tx_total Total network bytes transmitted\n");
        output.push_str("# TYPE blockchain_network_bytes_tx_total counter\n");
        output.push_str(&format!(
            "blockchain_network_bytes_tx_total {}\n",
            self.network_bytes_tx.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_block_latency_ms Block propagation latency in ms\n");
        output.push_str("# TYPE blockchain_block_latency_ms gauge\n");
        output.push_str(&format!(
            "blockchain_block_latency_ms {}\n",
            self.block_latency.load(Ordering::Relaxed)
        ));

        output.push_str("# HELP blockchain_validator_count Number of active validators\n");
        output.push_str("# TYPE blockchain_validator_count gauge\n");
        output.push_str(&format!(
            "blockchain_validator_count {}\n",
            self.validator_count.load(Ordering::Relaxed)
        ));

        output
            .push_str("# HELP blockchain_validator_stake_total Total stake of active validators\n");
        output.push_str("# TYPE blockchain_validator_stake_total gauge\n");
        output.push_str(&format!(
            "blockchain_validator_stake_total {}\n",
            self.validator_stake_total.lock().map(|t| *t).unwrap_or(0)
        ));

        self.block_apply_seconds.export(
            &mut output,
            "blockchain_block_apply_seconds",
            "Time to verify, execute and commit a finalized block",
        );
        self.block_produce_seconds.export(
            &mut output,
            "blockchain_block_produce_seconds",
            "Time for this node to build a proposed block",
        );
        self.block_commit_round.export(
            &mut output,
            "blockchain_block_commit_round",
            "Consensus round in which each block was committed",
        );
        self.proposal_validate_seconds.export(
            &mut output,
            "blockchain_proposal_validate_seconds",
            "Time to validate a received proposal",
        );
        self.block_interval_seconds.export(
            &mut output,
            "blockchain_block_interval_seconds",
            "Time between consecutive finalized blocks on this node",
        );
        output.push_str(
            "# HELP blockchain_proposals_rejected_total Proposals this node refused to vote for\n# TYPE blockchain_proposals_rejected_total counter\n",
        );
        output.push_str(&format!(
            "blockchain_proposals_rejected_total {}\n",
            self.proposals_rejected.load(Ordering::Relaxed)
        ));

        output
    }
}

impl Default for Metrics {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_metrics_recording() {
        let metrics = Metrics::new();

        metrics.record_transaction();
        metrics.record_transaction();
        metrics.record_block();

        assert_eq!(metrics.total_transactions.load(Ordering::Relaxed), 2);
        assert_eq!(metrics.total_blocks.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn test_prometheus_export() {
        let metrics = Metrics::new();
        metrics.record_transaction();
        metrics.update_mempool_size(5);

        let output = metrics.export_prometheus();
        assert!(output.contains("blockchain_transactions_total 1"));
        assert!(output.contains("blockchain_mempool_size 5"));
    }

    #[test]
    fn histogram_buckets_are_cumulative() {
        let metrics = Metrics::new();
        metrics.block_apply_seconds.observe(0.003);
        metrics.block_apply_seconds.observe(0.2);
        metrics.block_apply_seconds.observe(60.0);
        metrics.update_validator_set(4, 4_000_000_000_000_000_000_000u128);
        let out = metrics.export_prometheus();
        assert!(out.contains("blockchain_block_apply_seconds_bucket{le=\"0.005\"} 1"));
        assert!(out.contains("blockchain_block_apply_seconds_bucket{le=\"0.25\"} 2"));
        assert!(out.contains("blockchain_block_apply_seconds_bucket{le=\"+Inf\"} 3"));
        assert!(out.contains("blockchain_block_apply_seconds_count 3"));
        assert!(out.contains("blockchain_validator_stake_total 4000000000000000000000\n"));
    }
}
