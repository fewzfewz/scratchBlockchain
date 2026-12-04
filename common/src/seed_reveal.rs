//! Proposer-schedule randomness from hash-chain reveals. This replaced an
//! elliptic-curve VRF: there is no standard post-quantum VRF, and this needs
//! nothing but SHA-256.
//!
//! **Setup.** Each validator derives a secret from its key seed. It hashes the
//! secret `n` times (`step`) to get an *anchor*, `stepⁿ(secret)`, and
//! registers the anchor and `n` on chain: in genesis, or in
//! `register_validator`.
//!
//! **Revealing.** The chain state holds each validator's current commitment
//! `c` and how many reveals it has left, `remaining`. A block proposed by
//! that validator must carry the preimage `r` with `step(r) == c`, which is
//! `step^(remaining-1)(secret)`.
//!
//! **Applying a block.** `c` becomes `r` and `remaining` drops by one. The
//! next height's proposer-schedule seed is `next_seed(parent seed, r)`.
//!
//! **Why it cannot be ground.**
//! - Every reveal is fixed the moment the anchor is registered, and a preimage
//!   of SHA-256 is unique in practice. The proposer cannot pick among several
//!   valid values, as it could with a signature or by changing its block.
//! - Its only choice is to publish or withhold, as with a VRF, and
//!   withholding costs it the block and counts as a missed turn.
//! - Before it is published, a reveal is a preimage nobody else can compute,
//!   so the seed stays unpredictable to everyone else.
//!
//! **Quantum resistance.** A quantum computer gains at most Grover's square
//! root against SHA-256 preimages, which still leaves 128-bit security.

use crate::types::Hash;
use sha2::{Digest, Sha256};

/// Length of a reveal.
pub const REVEAL_LEN: usize = 32;
/// Reveals per registered chain unless a shorter one is asked for: 4,194,304.
/// At a quarter of all blocks and ~3.6 s per block that is about 2 years of
/// proposals; a validator with a smaller share lasts proportionally longer.
pub const DEFAULT_CHAIN_LEN: u64 = 1 << 22;
/// Every this many steps a checkpoint is kept, so a reveal costs at most
/// this many hashes (1024 checkpoints, 32 KiB, for the default length).
const CHECKPOINT_EVERY: u64 = 4096;

const SECRET_DOMAIN: &[u8] = b"NEBULA_REVEAL_SECRET_V1";
const STEP_DOMAIN: &[u8] = b"NEBULA_REVEAL_STEP_V1";
const SEED_DOMAIN: &[u8] = b"NEBULA_REVEAL_SEED_V1";

/// One link of the chain.
pub fn step(x: &Hash) -> Hash {
    let mut h = Sha256::new();
    h.update(STEP_DOMAIN);
    h.update(x);
    h.finalize().into()
}

/// The chain secret of a validator key (its 32-byte seed). `generation`
/// allows a fresh chain for the same key.
pub fn chain_secret(key_seed: &[u8; 32], generation: u64) -> Hash {
    let mut h = Sha256::new();
    h.update(SECRET_DOMAIN);
    h.update(key_seed);
    h.update(generation.to_le_bytes());
    h.finalize().into()
}

/// `reveal` opens `commitment`.
pub fn verify(commitment: &Hash, reveal: &[u8]) -> bool {
    match <&[u8; REVEAL_LEN]>::try_from(reveal) {
        Ok(r) => step(r) == *commitment,
        Err(_) => false,
    }
}

/// Proposer-schedule seed of a block that reveals `reveal` on a parent whose
/// seed is `parent_seed`. Bound to the chain ID.
pub fn next_seed(parent_seed: &Hash, reveal: &[u8]) -> Hash {
    let mut h = Sha256::new();
    h.update(SEED_DOMAIN);
    h.update(crate::consensus_types::consensus_chain_id().to_le_bytes());
    h.update(parent_seed);
    h.update(reveal);
    h.finalize().into()
}

/// A validator's chain, with checkpoints so any reveal is cheap.
pub struct RevealChain {
    len: u64,
    /// `checkpoints[k] = step^(k * CHECKPOINT_EVERY)(secret)`.
    checkpoints: Vec<Hash>,
    anchor: Hash,
}

impl RevealChain {
    /// Hash the whole chain once (about a second for the default length in
    /// a release build).
    pub fn new(secret: Hash, len: u64) -> Self {
        let mut checkpoints = Vec::with_capacity((len / CHECKPOINT_EVERY + 1) as usize);
        let mut x = secret;
        for i in 0..len {
            if i % CHECKPOINT_EVERY == 0 {
                checkpoints.push(x);
            }
            x = step(&x);
        }
        if len == 0 {
            checkpoints.push(secret);
        }
        Self {
            len,
            checkpoints,
            anchor: x,
        }
    }

    /// For a validator key: generation 0 of its secret.
    pub fn for_key(key_seed: &[u8; 32], len: u64) -> Self {
        Self::for_generation(key_seed, 0, len)
    }

    /// A validator key's chain of `generation` (each rotation moves to the
    /// next one, so no reveal of an old chain says anything about a new one).
    pub fn for_generation(key_seed: &[u8; 32], generation: u64, len: u64) -> Self {
        Self::new(chain_secret(key_seed, generation), len)
    }

    /// `stepⁿ(secret)`, what is registered.
    pub fn anchor(&self) -> Hash {
        self.anchor
    }

    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The reveal owed when the chain state says `remaining` reveals are
    /// left: `step^(remaining-1)(secret)`. `None` when none are left (or
    /// `remaining` is beyond this chain).
    pub fn reveal(&self, remaining: u64) -> Option<Hash> {
        if remaining == 0 || remaining > self.len {
            return None;
        }
        let index = remaining - 1;
        let mut x = *self.checkpoints.get((index / CHECKPOINT_EVERY) as usize)?;
        for _ in 0..index % CHECKPOINT_EVERY {
            x = step(&x);
        }
        Some(x)
    }
}

/// A key's chain, hashed on first use. A chain only ever needs reveals for
/// `remaining` values at or below the first one asked for, so it is built
/// that long (`RevealChain::reveal` depends on the secret, not the length).
#[derive(Default)]
pub struct RevealCache {
    chain: std::sync::Mutex<Option<(u64, RevealChain)>>,
}

impl RevealCache {
    /// The reveal of `generation`'s chain with `remaining` reveals left.
    pub fn reveal(&self, key_seed: &[u8; 32], generation: u64, remaining: u64) -> Option<Hash> {
        let mut guard = self.chain.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .as_ref()
            .is_none_or(|(g, c)| *g != generation || c.len() < remaining)
        {
            *guard = Some((
                generation,
                RevealChain::for_generation(key_seed, generation, remaining),
            ));
        }
        guard.as_ref()?.1.reveal(remaining)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generations_are_unrelated_chains() {
        let seed = [4u8; 32];
        let g0 = RevealChain::for_generation(&seed, 0, 50);
        let g1 = RevealChain::for_generation(&seed, 1, 50);
        assert_ne!(g0.anchor(), g1.anchor());
        let cache = RevealCache::default();
        assert_eq!(cache.reveal(&seed, 0, 40), g0.reveal(40));
        assert_eq!(cache.reveal(&seed, 1, 50), g1.reveal(50));
        assert!(verify(&g1.anchor(), &cache.reveal(&seed, 1, 50).unwrap()));
    }

    #[test]
    fn reveals_open_the_previous_commitment_in_turn() {
        let chain = RevealChain::new([3u8; 32], 10_000);
        let mut commitment = chain.anchor();
        for remaining in (9_990..=10_000).rev() {
            let r = chain.reveal(remaining).unwrap();
            assert!(verify(&commitment, &r));
            // A reveal only opens its own commitment.
            assert!(!verify(&step(&commitment), &r));
            commitment = r;
        }
        assert!(chain.reveal(0).is_none());
        assert!(chain.reveal(10_001).is_none());
        // The last reveal is the secret itself.
        assert_eq!(chain.reveal(1).unwrap(), [3u8; 32]);
        // Checkpoint boundaries agree with straight hashing.
        let mut x = [3u8; 32];
        for _ in 0..CHECKPOINT_EVERY {
            x = step(&x);
        }
        assert_eq!(chain.reveal(CHECKPOINT_EVERY + 1).unwrap(), x);
    }

    /// Shared with the JS SDK (`seedCommitment`).
    #[test]
    fn matches_client_vector() {
        assert_eq!(
            hex::encode(RevealChain::for_key(&[1u8; 32], 16).anchor()),
            "a49bea66d17afd1b8cc748e3171d4187dc5a7c85542fef2e30f047431354c1c2"
        );
    }

    #[test]
    fn wrong_length_or_value_is_refused() {
        let chain = RevealChain::new([1u8; 32], 4);
        assert!(!verify(&chain.anchor(), &[0u8; 31]));
        assert!(!verify(&chain.anchor(), &[0u8; 32]));
        assert_ne!(
            RevealChain::for_key(&[1u8; 32], 4).anchor(),
            RevealChain::for_key(&[2u8; 32], 4).anchor()
        );
    }

    #[test]
    fn cache_matches_the_registered_chain() {
        let registered = RevealChain::for_key(&[5u8; 32], 500);
        let cache = RevealCache::default();
        // Built from the first `remaining` asked for, shorter than 500.
        assert_eq!(cache.reveal(&[5u8; 32], 0, 300), registered.reveal(300));
        assert_eq!(cache.reveal(&[5u8; 32], 0, 299), registered.reveal(299));
        // A larger value rebuilds rather than failing.
        assert_eq!(cache.reveal(&[5u8; 32], 0, 500), registered.reveal(500));
        assert!(verify(
            &registered.anchor(),
            &cache.reveal(&[5u8; 32], 0, 500).unwrap()
        ));
    }

    #[test]
    fn seed_depends_on_parent_and_reveal() {
        let a = next_seed(&[0u8; 32], &[1u8; 32]);
        assert_ne!(a, next_seed(&[1u8; 32], &[1u8; 32]));
        assert_ne!(a, next_seed(&[0u8; 32], &[2u8; 32]));
    }
}
