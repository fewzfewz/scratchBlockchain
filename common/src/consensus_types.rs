use crate::types::{Block, Hash};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// Domain tags so a vote signature can never be replayed as a proposal (or a
/// transaction / header) signature, and to version the encodings.
///
/// V2 adds the chain ID after the domain tag, so a vote or proposal signed on
/// one network (a testnet) is not valid on another (mainnet). Without it, a
/// validator reusing its key on two networks could be slashed on one with a
/// pair of votes taken from both.
pub const VOTE_DOMAIN: &[u8] = b"NEBULA_VOTE_V2";
///
/// Proposal V3 also signs `valid_round` (Tendermint's POL round).
pub const PROPOSAL_DOMAIN: &[u8] = b"NEBULA_PROPOSAL_V3";
pub const COMMIT_DOMAIN: &[u8] = b"NEBULA_COMMIT_V2";
pub const VALIDATOR_SET_DOMAIN: &[u8] = b"NEBULA_VALSET_V1";

static CONSENSUS_CHAIN_ID: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

/// Fix the chain ID signed into votes and proposals for this process. The
/// node calls it once at startup, before any consensus message is signed or
/// verified. Setting a different value later is an error.
pub fn set_consensus_chain_id(chain_id: u64) -> Result<(), String> {
    let set = *CONSENSUS_CHAIN_ID.get_or_init(|| chain_id);
    if set == chain_id {
        Ok(())
    } else {
        Err(format!(
            "consensus chain ID already set to {}, cannot change it to {}",
            set, chain_id
        ))
    }
}

/// The chain ID bound into consensus signatures (0 until set, e.g. in tests).
pub fn consensus_chain_id() -> u64 {
    CONSENSUS_CHAIN_ID.get().copied().unwrap_or(0)
}

/// BFT quorum: strictly more than two thirds of the total stake.
///
/// With `n = 3f + 1` equal-stake validators this needs `2f + 1` votes, so two
/// quorums always share at least one honest validator. (`>= floor(2n/3)` let
/// 2 of 4 validators finalize, so two disjoint pairs could finalize conflicting
/// blocks.)
pub fn is_quorum(stake: u128, total_stake: u128) -> bool {
    total_stake > 0 && stake.saturating_mul(3) > total_stake.saturating_mul(2)
}

/// More than one third of the stake: at least one honest validator is in any
/// such set, so it is safe to follow it (e.g. to skip to a higher round).
pub fn is_one_third_plus(stake: u128, total_stake: u128) -> bool {
    total_stake > 0 && stake.saturating_mul(3) > total_stake
}

/// Stake-weighted proposer for `(height, round)` on top of `parent_hash`.
///
/// `parent_hash` is the hash of the chain tip the proposal builds on (the
/// proposed block's `header.parent_hash`). Mixing it in means the schedule
/// is only known one block ahead: with `(height, round)` alone every future
/// proposer was public forever, so attackers could line up a DoS against
/// each one in advance. (The previous proposer can grind its block's hash to
/// bias the next pick slightly; it cannot choose it outright.)
///
/// A point is drawn from `[0, total_stake)` with
/// SHA-256(domain || parent_hash || height || round) and
/// the validators, sorted by public key, are walked until their cumulative
/// stake passes it. A validator's chance of proposing is therefore its share
/// of the stake, so a tiny validator (or one with no node behind it) only
/// costs the rounds its stake is worth. Zero-stake validators never propose.
/// Every node must call this with the same set to agree on the proposer.
pub fn select_proposer<'a, I>(
    validators: I,
    parent_hash: &Hash,
    height: u64,
    round: u64,
) -> Option<Vec<u8>>
where
    I: IntoIterator<Item = (&'a [u8], u128)>,
{
    let mut sorted: Vec<(&[u8], u128)> = validators.into_iter().filter(|(_, s)| *s > 0).collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let total = sorted
        .iter()
        .fold(0u128, |acc, (_, s)| acc.saturating_add(*s));
    if total == 0 {
        return None;
    }

    let mut seed_input = Vec::with_capacity(64);
    seed_input.extend_from_slice(b"NEBULA_PROPOSER_V2");
    seed_input.extend_from_slice(parent_hash);
    seed_input.extend_from_slice(&height.to_le_bytes());
    seed_input.extend_from_slice(&round.to_le_bytes());
    let seed = crate::crypto::hash(&seed_input);
    let mut draw = [0u8; 16];
    draw.copy_from_slice(&seed[..16]);
    let mut point = u128::from_le_bytes(draw) % total;

    for (pk, stake) in &sorted {
        if point < *stake {
            return Some(pk.to_vec());
        }
        point -= *stake;
    }
    sorted.last().map(|(pk, _)| pk.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Step {
    Propose,
    Prevote,
    Precommit,
    Commit,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vote {
    pub height: u64,
    pub round: u64,
    pub step: Step,
    pub block_hash: Option<Hash>, // None for nil
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub voter: Vec<u8>,
}

impl Vote {
    /// Canonical bytes the voter signs (domain-separated, nil vs. block tagged).
    pub fn signing_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(VOTE_DOMAIN.len() + 104);
        bytes.extend_from_slice(VOTE_DOMAIN);
        bytes.extend_from_slice(&consensus_chain_id().to_le_bytes());
        bytes.extend_from_slice(&self.height.to_le_bytes());
        bytes.extend_from_slice(&self.round.to_le_bytes());
        bytes.push(self.step as u8);
        match &self.block_hash {
            Some(hash) => {
                bytes.push(1);
                bytes.extend_from_slice(hash);
            }
            None => bytes.push(0),
        }
        bytes.extend_from_slice(&(self.voter.len() as u64).to_le_bytes());
        bytes.extend_from_slice(&self.voter);
        bytes
    }

    pub fn verify_signature(&self) -> bool {
        crate::crypto::verify_signature(&self.voter, &self.signing_bytes(), &self.signature).is_ok()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub height: u64,
    pub round: u64,
    pub block: Block,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub proposer: Vec<u8>,
    /// Tendermint's `validRound`: the round in which `block` got a prevote
    /// quorum (a proof of lock), re-proposed here. `None` is the paper's -1:
    /// a fresh block. A validator locked in an earlier round may prevote for
    /// a re-proposed block only if `valid_round` is at or after its lock and
    /// it has seen that round's prevote quorum.
    #[serde(default)]
    pub valid_round: Option<u64>,
}

/// Canonical bytes a proposer signs. Only the block's hash is signed, so a
/// proposal can be proven (e.g. as evidence) without its block.
fn proposal_signing_bytes(
    height: u64,
    round: u64,
    valid_round: Option<u64>,
    block_hash: &Hash,
    proposer: &[u8],
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(PROPOSAL_DOMAIN.len() + 120);
    bytes.extend_from_slice(PROPOSAL_DOMAIN);
    bytes.extend_from_slice(&consensus_chain_id().to_le_bytes());
    bytes.extend_from_slice(&height.to_le_bytes());
    bytes.extend_from_slice(&round.to_le_bytes());
    match valid_round {
        Some(vr) => {
            bytes.push(1);
            bytes.extend_from_slice(&vr.to_le_bytes());
        }
        None => bytes.push(0),
    }
    bytes.extend_from_slice(block_hash);
    bytes.extend_from_slice(&(proposer.len() as u64).to_le_bytes());
    bytes.extend_from_slice(proposer);
    bytes
}

impl Proposal {
    /// Canonical bytes the proposer signs.
    pub fn signing_bytes(&self) -> Vec<u8> {
        proposal_signing_bytes(
            self.height,
            self.round,
            self.valid_round,
            &self.block.hash(),
            &self.proposer,
        )
    }

    pub fn verify_signature(&self) -> bool {
        crate::crypto::verify_signature(&self.proposer, &self.signing_bytes(), &self.signature)
            .is_ok()
    }

    /// The signed part of this proposal, without the block.
    pub fn signed_header(&self) -> SignedProposal {
        SignedProposal {
            height: self.height,
            round: self.round,
            valid_round: self.valid_round,
            block_hash: self.block.hash(),
            proposer: self.proposer.clone(),
            signature: self.signature.clone(),
        }
    }
}

/// Everything a proposer signs, with the block replaced by its hash: small
/// enough to put on chain as evidence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedProposal {
    pub height: u64,
    pub round: u64,
    pub valid_round: Option<u64>,
    pub block_hash: Hash,
    #[serde(with = "serde_bytes")]
    pub proposer: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}

impl SignedProposal {
    pub fn verify_signature(&self) -> bool {
        let bytes = proposal_signing_bytes(
            self.height,
            self.round,
            self.valid_round,
            &self.block_hash,
            &self.proposer,
        );
        crate::crypto::verify_signature(&self.proposer, &bytes, &self.signature).is_ok()
    }
}

/// Two different proposals signed by one proposer for the same height and
/// round: proof of proposer equivocation, slashable like a double vote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposalEquivocationEvidence {
    pub first: SignedProposal,
    pub second: SignedProposal,
}

impl ProposalEquivocationEvidence {
    /// Both are validly signed by the same proposer for the same
    /// height/round, and differ in what they propose.
    pub fn is_valid(&self) -> bool {
        let (a, b) = (&self.first, &self.second);
        a.proposer == b.proposer
            && a.height == b.height
            && a.round == b.round
            && (a.block_hash != b.block_hash || a.valid_round != b.valid_round)
            && a.verify_signature()
            && b.verify_signature()
    }
}

/// Proof that a block was finalized: the +2/3 precommits for it from one round.
/// Stored with every finalized block, so a syncing node can check finality
/// itself instead of trusting the peer (or a single proposer signature).
///
/// **Wire form** (`CommitWire`): the height, round and block hash once, then
/// one (validator address, signature) pair per precommit. Every precommit
/// in a certificate is for the same height, round and block, and the
/// validator's 1,952-byte ML-DSA key is known from the validator set, so
/// neither is repeated. That saves about 37% of each vote.
///
/// Decoded precommits therefore carry the 20-byte validator *address* in
/// `voter`. Locally built ones may carry the full key. `verify` accepts
/// both, resolving addresses through the validator set it is given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "CommitWire", into = "CommitWire")]
pub struct CommitCertificate {
    pub height: u64,
    pub round: u64,
    pub block_hash: Hash,
    pub precommits: Vec<Vote>,
}

/// One precommit of a certificate on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitSig {
    /// The validator's address (`derive_address_from_public_key`).
    #[serde(with = "serde_bytes")]
    pub validator: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
}

#[derive(Serialize, Deserialize)]
struct CommitWire {
    height: u64,
    round: u64,
    block_hash: Hash,
    signers: Vec<CommitSig>,
}

/// The validator address a vote's `voter` names: itself if it is already an
/// address, else derived from the public key.
pub fn voter_address(voter: &[u8]) -> [u8; 20] {
    if voter.len() == 20 {
        let mut a = [0u8; 20];
        a.copy_from_slice(voter);
        a
    } else {
        crate::crypto::derive_address_from_public_key(voter)
    }
}

impl From<CommitWire> for CommitCertificate {
    fn from(w: CommitWire) -> Self {
        let precommits = w
            .signers
            .into_iter()
            .map(|s| Vote {
                height: w.height,
                round: w.round,
                step: Step::Precommit,
                block_hash: Some(w.block_hash),
                signature: s.signature,
                voter: s.validator,
            })
            .collect();
        Self {
            height: w.height,
            round: w.round,
            block_hash: w.block_hash,
            precommits,
        }
    }
}

impl From<CommitCertificate> for CommitWire {
    fn from(c: CommitCertificate) -> Self {
        Self {
            height: c.height,
            round: c.round,
            block_hash: c.block_hash,
            signers: c
                .precommits
                .into_iter()
                .map(|v| CommitSig {
                    validator: voter_address(&v.voter).to_vec(),
                    signature: v.signature,
                })
                .collect(),
        }
    }
}

impl CommitCertificate {
    /// Canonical hash of the certificate, as committed to by the next block's
    /// `header.last_commit_hash`. Covers every vote, signature included.
    ///
    /// Defined over the wire form (validator addresses), so a certificate
    /// hashes the same whether its votes carry keys or addresses.
    pub fn hash(&self) -> Hash {
        let mut bytes = Vec::with_capacity(64 + self.precommits.len() * 3400);
        bytes.extend_from_slice(COMMIT_DOMAIN);
        bytes.extend_from_slice(&self.height.to_le_bytes());
        bytes.extend_from_slice(&self.round.to_le_bytes());
        bytes.extend_from_slice(&self.block_hash);
        bytes.extend_from_slice(&(self.precommits.len() as u64).to_le_bytes());
        for vote in &self.precommits {
            bytes.extend_from_slice(&voter_address(&vote.voter));
            bytes.extend_from_slice(&(vote.signature.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&vote.signature);
        }
        crate::crypto::hash(&bytes)
    }

    /// Check the certificate against `validators` (the set at `height`).
    /// Returns the public keys of the validators whose precommits counted.
    pub fn verify(
        &self,
        block_hash: &Hash,
        height: u64,
        validators: &[ValidatorInfo],
    ) -> Result<Vec<Vec<u8>>, String> {
        if self.height != height || &self.block_hash != block_hash {
            return Err("Commit certificate is for a different block".into());
        }
        let total: u128 = validators
            .iter()
            .filter(|v| !v.slashed)
            .fold(0u128, |acc, v| acc.saturating_add(v.stake));
        let mut seen = HashSet::new();
        let mut signed_stake = 0u128;
        let mut signers = Vec::new();
        let addresses: Vec<[u8; 20]> = validators
            .iter()
            .map(|v| crate::crypto::derive_address_from_public_key(&v.public_key))
            .collect();
        for vote in &self.precommits {
            if vote.height != height
                || vote.round != self.round
                || vote.step != Step::Precommit
                || vote.block_hash.as_ref() != Some(block_hash)
            {
                return Err("Commit certificate contains a mismatched vote".into());
            }
            let address = voter_address(&vote.voter);
            let Some(validator) = validators
                .iter()
                .zip(&addresses)
                .find(|(v, a)| **a == address && !v.slashed)
                .map(|(v, _)| v)
            else {
                continue; // not in this validator set: carries no weight
            };
            if !seen.insert(address) {
                return Err("Commit certificate counts a validator twice".into());
            }
            // The vote was signed with the full key as `voter`.
            let full = Vote {
                voter: validator.public_key.clone(),
                ..vote.clone()
            };
            if !full.verify_signature() {
                return Err("Commit certificate has an invalid signature".into());
            }
            signed_stake = signed_stake.saturating_add(validator.stake);
            signers.push(validator.public_key.clone());
        }
        if !is_quorum(signed_stake, total) {
            return Err(format!(
                "Commit certificate lacks a 2/3+ quorum ({} of {} stake)",
                signed_stake, total
            ));
        }
        Ok(signers)
    }
}

/// Two conflicting signed votes from one validator for the same
/// height/round/step: proof of equivocation, usable for slashing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoubleSignEvidence {
    pub first: Vote,
    pub second: Vote,
}

impl DoubleSignEvidence {
    /// Both votes are validly signed by the same voter, for the same
    /// height/round/step, and for different blocks.
    pub fn is_valid(&self) -> bool {
        let (a, b) = (&self.first, &self.second);
        a.voter == b.voter
            && a.height == b.height
            && a.round == b.round
            && a.step == b.step
            && a.block_hash != b.block_hash
            && a.verify_signature()
            && b.verify_signature()
    }
}

// Proposals carry a full block; boxing would only move the allocation.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConsensusMessage {
    Vote(Vote),
    Proposal(Proposal),
}

/// Information about a participating validator
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ValidatorInfo {
    /// ML-DSA-65 public key (1,952 bytes)
    #[serde(with = "serde_bytes")]
    pub public_key: Vec<u8>,
    /// Staked amount (higher stake = more voting power)
    pub stake: u128,
    /// Whether this validator has been slashed
    pub slashed: bool,
}

/// Canonical hash of a validator set: the voting validators (not slashed),
/// sorted by public key, each as length-prefixed key plus stake. Headers
/// commit to the next block's set with it, which lets a light client accept
/// a set change by checking a supplied set against the header.
pub fn validator_set_hash(validators: &[ValidatorInfo]) -> Hash {
    use sha2::{Digest, Sha256};
    let mut voting: Vec<&ValidatorInfo> = validators.iter().filter(|v| !v.slashed).collect();
    voting.sort_by(|a, b| a.public_key.cmp(&b.public_key));
    let mut hasher = Sha256::new();
    hasher.update(VALIDATOR_SET_DOMAIN);
    hasher.update((voting.len() as u64).to_le_bytes());
    for v in voting {
        hasher.update((v.public_key.len() as u64).to_le_bytes());
        hasher.update(&v.public_key);
        hasher.update(v.stake.to_le_bytes());
    }
    hasher.finalize().into()
}

#[cfg(test)]
mod validator_set_hash_tests {
    use super::*;

    fn v(k: u8, stake: u128) -> ValidatorInfo {
        ValidatorInfo {
            public_key: vec![k; 32],
            stake,
            slashed: false,
        }
    }

    #[test]
    fn order_independent_and_stake_sensitive() {
        let a = validator_set_hash(&[v(1, 10), v(2, 20)]);
        assert_eq!(a, validator_set_hash(&[v(2, 20), v(1, 10)]));
        assert_ne!(a, validator_set_hash(&[v(1, 10), v(2, 21)]));
        assert_ne!(a, validator_set_hash(&[v(1, 10)]));
        let mut slashed = v(3, 5);
        slashed.slashed = true;
        assert_eq!(a, validator_set_hash(&[v(1, 10), v(2, 20), slashed]));
    }
}

#[cfg(test)]
mod proposer_tests {
    use super::select_proposer;

    #[test]
    fn proposer_frequency_tracks_stake() {
        let keys: Vec<Vec<u8>> = (0u8..4).map(|i| vec![i; 32]).collect();
        // 1 : 1 : 1 : 97 — the heavy validator should propose ~97% of rounds.
        let stakes = [1u128, 1, 1, 97];
        let mut counts = [0usize; 4];
        for h in 0..10_000u64 {
            let set = keys.iter().zip(stakes).map(|(k, s)| (k.as_slice(), s));
            let pk = select_proposer(set, &[0; 32], h, 0).unwrap();
            counts[keys.iter().position(|k| *k == pk).unwrap()] += 1;
        }
        assert!(counts[3] > 9_500, "heavy validator proposed {counts:?}");
        assert!(counts[..3].iter().all(|c| *c < 300), "{counts:?}");
    }

    #[test]
    fn proposer_is_order_independent_and_skips_zero_stake() {
        let a = vec![1u8; 32];
        let b = vec![2u8; 32];
        let c = vec![3u8; 32];
        for h in 0..200u64 {
            let fwd = select_proposer(
                [(a.as_slice(), 5u128), (b.as_slice(), 0), (c.as_slice(), 7)],
                &[0; 32],
                h,
                1,
            );
            let rev = select_proposer(
                [(c.as_slice(), 7u128), (b.as_slice(), 0), (a.as_slice(), 5)],
                &[0; 32],
                h,
                1,
            );
            assert_eq!(fwd, rev);
            assert_ne!(fwd.as_deref(), Some(b.as_slice()));
        }
        assert_eq!(
            select_proposer([(a.as_slice(), 0u128)], &[0; 32], 1, 0),
            None
        );
    }

    /// The parent hash reshuffles the schedule: without it, every future
    /// proposer was known in advance.
    #[test]
    fn schedule_depends_on_parent_hash() {
        let keys: Vec<Vec<u8>> = (0u8..8).map(|i| vec![i; 32]).collect();
        let pick = |parent: [u8; 32], h: u64| {
            select_proposer(keys.iter().map(|k| (k.as_slice(), 1u128)), &parent, h, 0)
        };
        let differs = (0..200u64)
            .filter(|h| pick([1; 32], *h) != pick([2; 32], *h))
            .count();
        // 8 equal validators: a different parent changes the pick ~7/8 of the time.
        assert!(differs > 140, "only {differs}/200 picks changed");
        assert_eq!(pick([1; 32], 5), pick([1; 32], 5), "deterministic");
    }
}

#[cfg(test)]
mod commit_wire_tests {
    use super::*;
    use crate::crypto::SigningKey;

    fn precommit(key: &SigningKey, hash: Hash) -> Vote {
        let mut v = Vote {
            height: 9,
            round: 1,
            step: Step::Precommit,
            block_hash: Some(hash),
            signature: vec![],
            voter: key.public_key(),
        };
        v.signature = key.sign(&v.signing_bytes());
        v
    }

    #[test]
    fn compact_certificates_verify_and_hash_the_same() {
        // Process-wide; other tests set it too.
        let _ = set_consensus_chain_id(1);
        let keys: Vec<SigningKey> = (1..=4u8).map(|i| SigningKey::from_seed([i; 32])).collect();
        let set: Vec<ValidatorInfo> = keys
            .iter()
            .map(|k| ValidatorInfo {
                public_key: k.public_key(),
                stake: 10,
                slashed: false,
            })
            .collect();
        let hash = [3u8; 32];
        let cert = CommitCertificate {
            height: 9,
            round: 1,
            block_hash: hash,
            precommits: keys[..3].iter().map(|k| precommit(k, hash)).collect(),
        };
        let bytes = crate::wire::encode(&cert).unwrap();
        let full_votes: usize = cert.precommits.iter().map(crate::wire::encoded_len).sum();
        assert!(
            bytes.len() * 10 < full_votes * 7,
            "{} vs {}",
            bytes.len(),
            full_votes
        );

        let decoded: CommitCertificate = crate::wire::decode(&bytes).unwrap();
        assert!(decoded.precommits.iter().all(|v| v.voter.len() == 20));
        assert_eq!(decoded.hash(), cert.hash());
        let signers = decoded.verify(&hash, 9, &set).unwrap();
        assert_eq!(signers, cert.verify(&hash, 9, &set).unwrap());
        assert_eq!(signers[0], keys[0].public_key());

        // A signature moved to another validator's address fails.
        let mut swapped = decoded.clone();
        swapped.precommits[0].voter = swapped.precommits[1].voter.clone();
        swapped.precommits[1].voter = voter_address(&keys[0].public_key()).to_vec();
        assert!(swapped.verify(&hash, 9, &set).is_err());
        // Counting one validator twice (once by key, once by address) fails.
        let mut twice = decoded;
        twice.precommits.push(cert.precommits[0].clone());
        assert!(twice.verify(&hash, 9, &set).is_err());
    }
}
