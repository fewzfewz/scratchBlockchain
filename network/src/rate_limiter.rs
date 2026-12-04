//! # Rate Limiter Module
//!
//! Implements token bucket rate limiting for DoS protection.
//! Each peer has independent buckets for different message types.

use libp2p::PeerId;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Configuration for rate limiting
#[derive(Debug, Clone)]
pub struct RateLimitConfig {
    pub transactions_per_second: u32,
    pub block_requests_per_second: u32,
    pub consensus_msgs_per_second: u32,
    pub ban_duration_secs: u64,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            transactions_per_second: 2_000,
            block_requests_per_second: 5,
            // Per *relaying* peer: only a flood backstop. A relay forwards
            // every validator's messages, so a tight cap here dropped honest
            // votes; the real budget is per validator (`SignerLimiter`).
            consensus_msgs_per_second: 1_000,
            ban_duration_secs: 300, // 5 minutes
        }
    }
}

/// Type of message for rate limiting
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MessageType {
    Transaction,
    BlockRequest,
    ConsensusMessage,
}

/// Token bucket for a single peer
#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_rate: f64, // tokens per second
    last_refill: Instant,
    /// Track last activity for cleanup
    last_activity: Instant,
}

impl TokenBucket {
    fn new(capacity: u32, refill_rate: u32) -> Self {
        let now = Instant::now();
        Self {
            tokens: capacity as f64,
            capacity: capacity as f64,
            refill_rate: refill_rate as f64,
            last_refill: now,
            last_activity: now,
        }
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();

        // Add tokens based on elapsed time
        self.tokens = (self.tokens + elapsed * self.refill_rate).min(self.capacity);
        self.last_refill = now;
    }

    fn try_consume(&mut self, cost: f64) -> bool {
        self.refill();
        self.last_activity = Instant::now();

        if self.tokens >= cost {
            self.tokens -= cost;
            true
        } else {
            false
        }
    }

    fn is_stale(&self, max_idle: Duration) -> bool {
        Instant::now().duration_since(self.last_activity) > max_idle
    }
}

/// Banned peer information
#[derive(Debug, Clone)]
struct BannedPeer {
    until: Instant,
    reason: String,
    violation_count: u32,
}

/// Rate limiter using token bucket algorithm
pub struct RateLimiter {
    config: RateLimitConfig,
    buckets: HashMap<(PeerId, MessageType), TokenBucket>,
    banned_peers: HashMap<PeerId, BannedPeer>,
    violation_counts: HashMap<PeerId, u32>,
}

impl RateLimiter {
    pub fn new(config: RateLimitConfig) -> Self {
        Self {
            config,
            buckets: HashMap::new(),
            banned_peers: HashMap::new(),
            violation_counts: HashMap::new(),
        }
    }

    /// Check if a peer can send a message and consume tokens if allowed
    pub fn check_and_consume(
        &mut self,
        peer: &PeerId,
        msg_type: MessageType,
    ) -> Result<(), String> {
        self.check_and_consume_n(peer, msg_type, 1)
    }

    /// `check_and_consume` for a message carrying `n` items (a batch of
    /// transactions counts as `n` transactions).
    pub fn check_and_consume_n(
        &mut self,
        peer: &PeerId,
        msg_type: MessageType,
        n: u32,
    ) -> Result<(), String> {
        // Check if peer is banned
        if let Some(ban_info) = self.banned_peers.get(peer) {
            if Instant::now() < ban_info.until {
                return Err(format!(
                    "Peer is banned until {:?}. Reason: {}",
                    ban_info.until, ban_info.reason
                ));
            } else {
                // Ban expired, remove it
                self.banned_peers.remove(peer);
            }
        }

        // Get or create token bucket for this peer and message type
        let capacity = self.get_capacity(msg_type);
        let refill_rate = self.get_refill_rate(msg_type);

        let bucket = self
            .buckets
            .entry((*peer, msg_type))
            .or_insert_with(|| TokenBucket::new(capacity, refill_rate));

        // Try to consume a token
        if bucket.try_consume(n.max(1) as f64) {
            Ok(())
        } else {
            // Rate limit exceeded
            self.record_violation(peer, msg_type);
            Err(format!("Rate limit exceeded for {:?}", msg_type))
        }
    }

    /// Record a rate limit violation
    fn record_violation(&mut self, peer: &PeerId, msg_type: MessageType) {
        // Exceeding a rate limit only sheds the excess; it never escalates to
        // a ban. Bursts are what honest relays forward (a burst of user
        // transactions once got every validator banned by its peers, and the
        // ban also dropped their consensus messages, halting the chain).
        // Peers are banned for invalid content, via the reputation system.
        let _ = msg_type;
        let count = self.violation_counts.entry(*peer).or_insert(0);
        *count = count.saturating_add(1);
    }

    /// Manually ban a peer
    pub fn ban_peer(&mut self, peer: &PeerId, duration: Duration, reason: String) {
        let until = Instant::now() + duration;

        let ban_info = self.banned_peers.entry(*peer).or_insert(BannedPeer {
            until,
            reason: reason.clone(),
            violation_count: 0,
        });

        ban_info.until = until;
        ban_info.reason = reason;
        ban_info.violation_count += 1;

        tracing::warn!("Banned peer {:?} until {:?}", peer, until);
    }

    /// Check if a peer is currently banned
    pub fn is_banned(&mut self, peer: &PeerId) -> bool {
        if let Some(ban_info) = self.banned_peers.get(peer) {
            if Instant::now() < ban_info.until {
                true
            } else {
                // Ban expired
                self.banned_peers.remove(peer);
                false
            }
        } else {
            false
        }
    }

    /// Get the list of currently banned peers
    pub fn get_banned_peers(&self) -> Vec<PeerId> {
        let now = Instant::now();
        self.banned_peers
            .iter()
            .filter(|(_, ban)| now < ban.until)
            .map(|(peer, _)| *peer)
            .collect()
    }

    /// Unban a peer
    pub fn unban_peer(&mut self, peer: &PeerId) {
        self.banned_peers.remove(peer);
        self.violation_counts.remove(peer);
        tracing::info!("Unbanned peer {:?}", peer);
    }

    /// Clean up expired bans and old buckets
    pub fn cleanup(&mut self) {
        let now = Instant::now();
        let max_idle = Duration::from_secs(300); // 5 minutes

        // Remove expired bans
        self.banned_peers.retain(|_, ban| now < ban.until);

        // Remove stale token buckets (no activity for 5 minutes)
        self.buckets.retain(|_, bucket| !bucket.is_stale(max_idle));

        // Clean up violation counts for peers that are no longer active
        let active_peers: std::collections::HashSet<PeerId> =
            self.buckets.keys().map(|(peer, _)| *peer).collect();
        self.violation_counts
            .retain(|peer, _| active_peers.contains(peer));
    }

    /// Get statistics
    pub fn get_stats(&self) -> RateLimiterStats {
        RateLimiterStats {
            active_buckets: self.buckets.len(),
            banned_peers: self.banned_peers.len(),
            total_violations: self.violation_counts.values().sum(),
        }
    }

    /// Export metrics for monitoring
    pub fn export_metrics(&self) -> serde_json::Value {
        serde_json::json!({
            "active_buckets": self.buckets.len(),
            "banned_peers": self.banned_peers.len(),
            "total_violations": self.violation_counts.values().sum::<u32>(),
            "banned_peer_details": self.banned_peers.iter().map(|(peer, ban)| {
                serde_json::json!({
                    "peer": peer.to_string(),
                    "until": ban.until.elapsed().as_secs(),
                    "reason": ban.reason,
                })
            }).collect::<Vec<_>>(),
        })
    }

    // Helper methods
    fn get_capacity(&self, msg_type: MessageType) -> u32 {
        match msg_type {
            MessageType::Transaction => self.config.transactions_per_second * 2, // 2 second burst
            MessageType::BlockRequest => self.config.block_requests_per_second * 2,
            MessageType::ConsensusMessage => self.config.consensus_msgs_per_second * 2,
        }
    }

    fn get_refill_rate(&self, msg_type: MessageType) -> u32 {
        match msg_type {
            MessageType::Transaction => self.config.transactions_per_second,
            MessageType::BlockRequest => self.config.block_requests_per_second,
            MessageType::ConsensusMessage => self.config.consensus_msgs_per_second,
        }
    }
}

/// Consensus messages allowed per validator key, per second (and twice that
/// as a burst). A validator legitimately signs a proposal (rebroadcast about
/// once a second), a prevote and a precommit per round, and relays proofs of
/// lock signed by others (counted against their keys).
pub const CONSENSUS_MSGS_PER_VALIDATOR: u32 = 50;

/// Token buckets keyed by the *signer* of a message, not the peer relaying
/// it. Charge only after the signature verified: otherwise anyone could
/// drain a real validator's budget with forged messages in its name.
pub struct SignerLimiter {
    buckets: HashMap<Vec<u8>, TokenBucket>,
    per_second: u32,
}

impl SignerLimiter {
    pub fn new(per_second: u32) -> Self {
        Self {
            buckets: HashMap::new(),
            per_second,
        }
    }

    /// Consume one message from `signer`'s budget; `false` if exhausted.
    pub fn check(&mut self, signer: &[u8]) -> bool {
        let per_second = self.per_second;
        self.buckets
            .entry(signer.to_vec())
            .or_insert_with(|| TokenBucket::new(per_second * 2, per_second))
            .try_consume(1.0)
    }

    /// Drop buckets idle for 5 minutes (signers that left the set).
    pub fn cleanup(&mut self) {
        let max_idle = Duration::from_secs(300);
        self.buckets.retain(|_, b| !b.is_stale(max_idle));
    }
}

/// Statistics about rate limiting
#[derive(Debug, Clone)]
pub struct RateLimiterStats {
    pub active_buckets: usize,
    pub banned_peers: usize,
    pub total_violations: u32,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn signer_budget_is_per_key() {
        let mut limiter = SignerLimiter::new(5);
        // Burst of 2x the rate, then refused.
        assert!((0..10).all(|_| limiter.check(b"validator-a")));
        assert!(!limiter.check(b"validator-a"));
        // Another validator is unaffected by a's spam.
        assert!(limiter.check(b"validator-b"));
    }

    #[test]
    fn test_token_bucket_basic() {
        let mut bucket = TokenBucket::new(10, 5);

        // Should be able to consume up to capacity
        for _ in 0..10 {
            assert!(bucket.try_consume(1.0));
        }

        // Should fail when empty
        assert!(!bucket.try_consume(1.0));
    }

    #[test]
    fn test_token_bucket_refill() {
        let mut bucket = TokenBucket::new(10, 10); // 10 tokens/sec

        // Consume all tokens
        for _ in 0..10 {
            assert!(bucket.try_consume(1.0));
        }
        assert!(!bucket.try_consume(1.0));

        // Wait for refill
        thread::sleep(Duration::from_millis(500)); // 0.5 seconds = 5 tokens

        // Should have ~5 tokens now
        assert!(bucket.try_consume(1.0));
        assert!(bucket.try_consume(1.0));
    }

    #[test]
    fn test_rate_limiter_basic() {
        let config = RateLimitConfig {
            transactions_per_second: 10,
            ..RateLimitConfig::default()
        };
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();

        // Should allow up to capacity
        for _ in 0..20 {
            assert!(limiter
                .check_and_consume(&peer, MessageType::Transaction)
                .is_ok());
        }

        // Should fail when limit exceeded
        assert!(limiter
            .check_and_consume(&peer, MessageType::Transaction)
            .is_err());
    }

    #[test]
    fn test_rate_limiter_different_types() {
        let config = RateLimitConfig::default();
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();

        // Each message type has independent limits
        assert!(limiter
            .check_and_consume(&peer, MessageType::Transaction)
            .is_ok());
        assert!(limiter
            .check_and_consume(&peer, MessageType::BlockRequest)
            .is_ok());
        assert!(limiter
            .check_and_consume(&peer, MessageType::ConsensusMessage)
            .is_ok());
    }

    #[test]
    fn test_peer_banning() {
        let config = RateLimitConfig::default();
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();

        // Ban the peer
        limiter.ban_peer(&peer, Duration::from_secs(1), "Test ban".to_string());

        // Should be banned
        assert!(limiter.is_banned(&peer));
        assert!(limiter
            .check_and_consume(&peer, MessageType::Transaction)
            .is_err());

        // Wait for ban to expire
        thread::sleep(Duration::from_secs(2));

        // Should no longer be banned
        assert!(!limiter.is_banned(&peer));
    }

    /// Exceeding the rate only drops the excess. It must never ban the
    /// peer: honest relays forward user bursts, and a ban also dropped their
    /// consensus messages (a 500-tx burst once halted the devnet this way).
    #[test]
    fn rate_violations_never_ban() {
        let config = RateLimitConfig {
            transactions_per_second: 10,
            ..RateLimitConfig::default()
        };
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();
        for _ in 0..1_000 {
            let _ = limiter.check_and_consume(&peer, MessageType::Transaction);
        }
        assert!(!limiter.is_banned(&peer));
        assert!(limiter
            .check_and_consume(&peer, MessageType::ConsensusMessage)
            .is_ok());
    }

    #[test]
    fn test_cleanup() {
        let config = RateLimitConfig::default();
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();

        // Create some buckets
        let _ = limiter.check_and_consume(&peer, MessageType::Transaction);

        // Ban a peer temporarily
        limiter.ban_peer(&peer, Duration::from_millis(100), "Test".to_string());

        assert_eq!(limiter.get_banned_peers().len(), 1);

        // Wait for ban to expire
        thread::sleep(Duration::from_millis(200));

        // Cleanup should remove expired ban and stale buckets
        limiter.cleanup();
        assert_eq!(limiter.get_banned_peers().len(), 0);
    }

    #[test]
    fn test_export_metrics() {
        let config = RateLimitConfig::default();
        let mut limiter = RateLimiter::new(config);
        let peer = PeerId::random();

        let _ = limiter.check_and_consume(&peer, MessageType::Transaction);

        let metrics = limiter.export_metrics();
        assert!(metrics["active_buckets"].as_u64().unwrap() >= 1);
    }
}
