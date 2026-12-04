use crate::ValidatorInfo;
use common::consensus_types::{
    is_one_third_plus, is_quorum, CommitCertificate, DoubleSignEvidence, Proposal,
    ProposalEquivocationEvidence, Step, Vote,
};
use common::types::{Block, Hash};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

/// Votes for rounds further ahead than this are dropped, so a validator cannot
/// make us store votes for an unbounded number of future rounds.
const MAX_FUTURE_ROUNDS: u64 = 100;

/// Proposals kept per round: the first, and one conflicting one (proof of
/// equivocation, and its block in case the network locked on it). More are
/// ignored, so an equivocating proposer cannot flood or evict anything.
const MAX_PROPOSALS_PER_ROUND: usize = 2;

#[derive(Debug, Clone)]
pub struct TimeoutConfig {
    pub propose_timeout_ms: u64,
    pub prevote_timeout_ms: u64,
    pub precommit_timeout_ms: u64,
    /// Added per round (Tendermint's linear increase). An exponential
    /// increase made a node recovering from a long stall wait minutes per
    /// step.
    pub timeout_delta_ms: u64,
    pub max_timeout_ms: u64,
    /// Time between a commit and the next height's proposal (the target
    /// block time, CometBFT's `timeout_commit`): the proposer waits this long
    /// before proposing at round 0, so the next height's propose timeout is
    /// extended by it.
    pub commit_delay_ms: u64,
}

impl Default for TimeoutConfig {
    fn default() -> Self {
        Self {
            propose_timeout_ms: 3000,
            // Long enough for a full block (~1,400 txs, ~500 KB) to reach
            // every validator and be checked under load (measured at 1-2.5 s
            // on the devnet); at 1 s such rounds failed and were retried.
            prevote_timeout_ms: 3000,
            precommit_timeout_ms: 2000,
            timeout_delta_ms: 500,
            max_timeout_ms: 30_000,
            commit_delay_ms: 0,
        }
    }
}

#[derive(Debug)]
pub enum BftEvent {
    /// A vote we just signed: persist the safety state, then broadcast.
    BroadcastVote(Vote),
    /// Someone's already-signed vote to send again (a proof of lock); no
    /// state to persist.
    RelayVote(Vote),
    BroadcastProposal(Proposal),
    /// Block finalized by BFT quorum, plus the proposer's ed25519 public key.
    /// `block.commit` carries the +2/3 precommits (commit certificate).
    FinalizeBlock(Block, Vec<u8>),
    NewRound(u64, u64),
    /// A step timed out. Carries the height and round it was scheduled for,
    /// so a timeout that is only handled after the engine moved on is
    /// ignored (see `handle_timeout`).
    Timeout {
        step: Step,
        height: u64,
        round: u64,
    },
    /// A peer is voting/proposing at a height higher than ours: we are behind
    /// and should fetch the contiguous chain from a peer before continuing.
    BehindSync(u64),
    /// We have a 2/3 precommit quorum for a block we don't hold locally; the
    /// node must fetch that block (and the contiguous chain) from a peer.
    NeedBlock(Hash, u64),
    /// A validator signed two different votes for the same height/round/step.
    Equivocation(DoubleSignEvidence),
    /// The proposer of a round signed two different proposals for it.
    ProposalEquivocation(ProposalEquivocationEvidence),
}

/// Outcome of storing a proposal.
enum Recorded {
    New,
    Known,
    Equivocation(Box<ProposalEquivocationEvidence>),
    Ignored,
}

/// The part of the engine that must survive a restart for safety: the lock
/// (Tendermint locking rule) and the last height/round/step we signed at
/// (so we never sign two different messages for the same slot).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BftSafetyState {
    pub height: u64,
    pub round: u64,
    pub locked: Option<(Block, u64)>,
    pub valid: Option<(Block, u64)>,
    pub last_signed: Option<(u64, u64, Step)>,
}

pub struct BftEngine {
    pub public_key: Vec<u8>,
    /// Local key or remote signer (`common::remote_signer`).
    pub signing_key: common::remote_signer::ValidatorSigner,

    pub height: u64,
    pub round: u64,
    pub step: Step,

    validators: HashMap<Vec<u8>, ValidatorInfo>,
    total_stake: u128,
    /// Proposer-schedule seed of the chain tip this height builds on
    /// (`Header::schedule_seed`, from the tip's VRF output). Advanced by
    /// `decide`, and set by the node at startup and after sync
    /// (`set_schedule_seed`).
    schedule_seed: Hash,

    proposal: Option<Proposal>,

    /// The most recent proposal this node created itself (for re-broadcasting
    /// so peers that enter a height/round late still receive the proposal).
    own_proposal: Option<Proposal>,

    votes: HashMap<(u64, Step), HashMap<Vec<u8>, Vote>>,
    /// A second, conflicting vote per (round, step, voter), from validators
    /// that double-signed. It counts toward its own block's tally, as in
    /// Tendermint: an equivocator may have shown different votes to
    /// different nodes, and a node must still be able to verify a proof of
    /// lock (or commit) that includes the vote it did not see first. Safe
    /// with less than 1/3 Byzantine stake; bounded to one per voter.
    conflicting_votes: HashMap<(u64, Step), HashMap<Vec<u8>, Vote>>,
    max_votes_per_round: usize,

    /// Authentic proposals of this height, by block hash: where the block of
    /// a prevote or precommit quorum is found, in any round.
    proposals_by_hash: HashMap<Hash, Proposal>,

    /// Authentic proposals of this height per round (at most
    /// `MAX_PROPOSALS_PER_ROUND`; the first one is the round's proposal).
    /// Includes past rounds (a late proposal can still be decided, paper
    /// line 49) and future ones (replayed when we enter the round).
    round_proposals: HashMap<u64, Vec<Proposal>>,

    /// Round in which the prevote-quorum rule (paper line 36) already ran.
    polka_round: Option<u64>,

    locked_block: Option<(Block, u64)>,
    valid_block: Option<(Block, u64)>,

    /// Highest (height, round, step) we have signed a vote or proposal for.
    /// Never signs at or below it, so a restart cannot double-sign.
    last_signed: Option<(u64, u64, Step)>,

    timeout_config: TimeoutConfig,
    current_timeout: Option<Instant>,
    timeout_step: Option<Step>,
}

impl BftEngine {
    pub fn new(
        public_key: Vec<u8>,
        validators: Vec<ValidatorInfo>,
        start_height: u64,
        signing_key: impl Into<common::remote_signer::ValidatorSigner>,
    ) -> Self {
        let mut engine = Self {
            schedule_seed: [0; 32],
            public_key,
            signing_key: signing_key.into(),
            height: start_height,
            round: 0,
            step: Step::Propose,
            validators: HashMap::new(),
            total_stake: 0,
            proposal: None,
            own_proposal: None,
            votes: HashMap::new(),
            conflicting_votes: HashMap::new(),
            max_votes_per_round: 1000,
            proposals_by_hash: HashMap::new(),
            round_proposals: HashMap::new(),
            polka_round: None,
            locked_block: None,
            valid_block: None,
            last_signed: None,
            timeout_config: TimeoutConfig::default(),
            current_timeout: None,
            timeout_step: None,
        };
        engine.update_validator_set(validators);
        engine
    }

    /// Canonical vote signing bytes (kept for callers outside the engine).
    pub fn serialize_vote(&self, vote: &Vote) -> Vec<u8> {
        vote.signing_bytes()
    }

    /// Snapshot of the state that must be persisted before any signed message
    /// leaves the node.
    pub fn safety_state(&self) -> BftSafetyState {
        BftSafetyState {
            height: self.height,
            round: self.round,
            locked: self.locked_block.clone(),
            valid: self.valid_block.clone(),
            last_signed: self.last_signed,
        }
    }

    /// Restore persisted safety state after a restart. The signing watermark
    /// is always restored; the lock only if we resume at the same height.
    pub fn restore_safety_state(&mut self, state: BftSafetyState) {
        if state.last_signed > self.last_signed {
            self.last_signed = state.last_signed;
        }
        if state.height == self.height {
            self.round = self.round.max(state.round);
            self.locked_block = state.locked;
            self.valid_block = state.valid;
        }
    }

    /// Whether signing at (height, round, step) would not conflict with
    /// anything we already signed.
    fn may_sign(&self, step: Step) -> bool {
        match self.last_signed {
            Some(last) => (self.height, self.round, step) > last,
            None => true,
        }
    }

    /// Sign a vote for the current height/round, respecting the watermark.
    fn sign_vote(&mut self, step: Step, block_hash: Option<Hash>) -> Option<Vote> {
        if !self.may_sign(step) {
            tracing::warn!(
                "Refusing to sign {:?} at height={} round={}: already signed at or past {:?}",
                step,
                self.height,
                self.round,
                self.last_signed
            );
            return None;
        }
        let mut vote = Vote {
            height: self.height,
            round: self.round,
            step,
            block_hash,
            signature: vec![],
            voter: self.public_key.clone(),
        };
        vote.signature = match self.signing_key.sign_consensus(&vote.signing_bytes()) {
            Ok(signature) => signature,
            Err(e) => {
                // Not signed: the watermark stays, and the round goes on
                // without our vote.
                tracing::error!(
                    "Could not sign {:?} at height={} round={}: {}",
                    step,
                    self.height,
                    self.round,
                    e
                );
                return None;
            }
        };
        self.last_signed = Some((self.height, self.round, step));
        Some(vote)
    }

    /// StartRound (paper lines 11-21). The proposer's side is driven by the
    /// node calling `create_proposal`.
    pub fn start_round(&mut self, round: u64) -> Vec<BftEvent> {
        self.round = round;
        self.step = Step::Propose;
        self.proposal = None;
        self.own_proposal = None;
        self.start_timeout(Step::Propose);
        let mut events = vec![BftEvent::NewRound(self.height, self.round)];
        // A proposal for this round may already be here, and votes for it
        // (they are what made us skip to it): act on them now.
        events.extend(self.check_quorum());
        events
    }

    /// A proposal is acceptable only from the round's proposer, with a valid
    /// signature. Checked before it may influence any state.
    fn proposal_is_authentic(&self, proposal: &Proposal) -> bool {
        if proposal.proposer != self.select_proposer(proposal.height, proposal.round) {
            tracing::warn!("Proposal from wrong proposer");
            return false;
        }
        if !proposal.verify_signature() {
            tracing::warn!("Invalid proposal signature");
            return false;
        }
        true
    }

    pub fn handle_proposal(&mut self, proposal: Proposal) -> Vec<BftEvent> {
        if proposal.height > self.height {
            return vec![BftEvent::BehindSync(proposal.height)];
        }
        if proposal.height != self.height || proposal.round > self.round + MAX_FUTURE_ROUNDS {
            return vec![];
        }
        if !self.proposal_is_authentic(&proposal) {
            return vec![];
        }
        // A proof-of-lock round must be earlier than the proposal's round
        // (paper line 28: 0 <= vr < r).
        if matches!(proposal.valid_round, Some(vr) if vr >= proposal.round) {
            tracing::warn!("Proposal with valid_round not before its round");
            return vec![];
        }

        let round = proposal.round;
        let mut events = Vec::new();
        match self.record_proposal(&proposal) {
            Recorded::New => {}
            Recorded::Known | Recorded::Ignored => return events,
            Recorded::Equivocation(evidence) => {
                tracing::warn!(
                    "Proposer {} equivocated at height={} round={}",
                    hex::encode(&proposal.proposer[..proposal.proposer.len().min(6)]),
                    proposal.height,
                    round
                );
                // The block is kept (the network may lock on it), but we act
                // on the first proposal of the round only.
                events.push(BftEvent::ProposalEquivocation(*evidence));
            }
        }

        // A proposal alone never moves us to a higher round (anyone could
        // replay an old signed one); it waits until we enter that round.
        if round > self.round {
            return events;
        }
        events.extend(self.check_quorum());
        events
    }

    /// Store an authentic proposal of this height (bounded per round).
    fn record_proposal(&mut self, proposal: &Proposal) -> Recorded {
        let header = proposal.signed_header();
        let stored = self.round_proposals.entry(proposal.round).or_default();
        if stored.iter().any(|p| p.signed_header() == header) {
            return Recorded::Known;
        }
        if stored.len() >= MAX_PROPOSALS_PER_ROUND {
            return Recorded::Ignored;
        }
        let evidence = stored.first().map(|first| ProposalEquivocationEvidence {
            first: first.signed_header(),
            second: header,
        });
        stored.push(proposal.clone());
        self.proposals_by_hash
            .entry(proposal.block.hash())
            .or_insert_with(|| proposal.clone());
        match evidence {
            Some(evidence) => Recorded::Equivocation(Box::new(evidence)),
            None => Recorded::New,
        }
    }

    /// The proposal we are voting on in the current round, if any.
    pub fn current_proposal(&self) -> Option<&Proposal> {
        self.proposal.as_ref()
    }

    /// The round's proposal: the first authentic one we received.
    fn round_proposal(&self, round: u64) -> Option<&Proposal> {
        self.round_proposals.get(&round).and_then(|ps| ps.first())
    }

    /// A block we hold with this hash (from any proposal of this height).
    fn block_for(&self, hash: &Hash) -> Option<Block> {
        self.proposals_by_hash.get(hash).map(|p| p.block.clone())
    }

    /// Prevote on the current round's proposal (paper lines 22-33), once it
    /// is here and, for a re-proposal, once its proof of lock is here too.
    ///
    /// - Fresh block (`valid_round` = None, line 22): prevote it unless we
    ///   are locked on a different block.
    /// - Re-proposal from round `vr` (line 28): wait for +2/3 prevotes for it
    ///   in `vr`, then prevote it unless we are locked on a different block
    ///   in a round after `vr`. This is what lets a validator locked in an
    ///   earlier round move to a value the network has since locked on;
    ///   without it, locked validators could stall the height (the old rule
    ///   only accepted a quorum from the current round).
    fn try_prevote_on_proposal(&mut self) -> Vec<BftEvent> {
        if self.step != Step::Propose {
            return vec![];
        }
        let Some(proposal) = self.round_proposal(self.round).cloned() else {
            return vec![];
        };
        let hash = proposal.block.hash();
        let locked_elsewhere = |after: Option<u64>| match &self.locked_block {
            Some((block, lock_round)) => {
                block.hash() != hash && !matches!(after, Some(vr) if *lock_round <= vr)
            }
            None => false,
        };
        let vote_hash = match proposal.valid_round {
            None => (!locked_elsewhere(None)).then_some(hash),
            Some(vr) => {
                if self.has_quorum(vr, Step::Prevote) != Some(Some(hash)) {
                    // Wait for the proof of lock, or the propose timeout.
                    return vec![];
                }
                (!locked_elsewhere(Some(vr))).then_some(hash)
            }
        };
        if vote_hash.is_none() {
            tracing::info!("Locked on a different block — prevoting nil");
        }

        self.proposal = Some(proposal);
        self.step = Step::Prevote;
        self.start_timeout(Step::Prevote);
        let mut events = Vec::new();
        if let Some(vote) = self.sign_vote(Step::Prevote, vote_hash) {
            self.add_vote(vote.clone());
            events.push(BftEvent::BroadcastVote(vote));
        }
        events
    }

    /// Propose (paper lines 14-19): re-propose our valid block with the
    /// round it got its prevote quorum in, or else the new `block`.
    pub fn create_proposal(&mut self, block: Block) -> Vec<BftEvent> {
        if !self.is_proposer(self.height, self.round) || !self.may_sign(Step::Propose) {
            return vec![];
        }

        let (propose_block, valid_round) = match &self.valid_block {
            Some((valid, valid_round)) => (valid.clone(), Some(*valid_round)),
            None => (block, None),
        };
        let mut proposal = Proposal {
            height: self.height,
            round: self.round,
            block: propose_block,
            signature: vec![],
            proposer: self.public_key.clone(),
            valid_round,
        };
        proposal.signature = match self.signing_key.sign_consensus(&proposal.signing_bytes()) {
            Ok(signature) => signature,
            Err(e) => {
                tracing::error!(
                    "Could not sign the proposal at height={} round={}: {}",
                    self.height,
                    self.round,
                    e
                );
                return vec![];
            }
        };
        self.last_signed = Some((self.height, self.round, Step::Propose));
        // Our own first proposal of the round: always recorded as `New`.
        self.record_proposal(&proposal);
        self.own_proposal = Some(proposal.clone());

        let mut events = vec![BftEvent::BroadcastProposal(proposal)];
        events.extend(self.check_quorum());
        events
    }

    pub fn handle_vote(&mut self, vote: Vote) -> Vec<BftEvent> {
        if vote.height > self.height {
            // A peer is already voting at a future height: we are behind and
            // must sync the contiguous chain before we can participate.
            return vec![BftEvent::BehindSync(vote.height)];
        }
        // Votes from earlier rounds of this height still count: a proof of
        // lock (paper line 28) and a decision (line 49) can come from any
        // round.
        if vote.height != self.height || vote.round > self.round + MAX_FUTURE_ROUNDS {
            return vec![];
        }
        if !self.validators.contains_key(&vote.voter) {
            return vec![];
        }
        // Authenticate before the vote can influence anything (including the
        // round we are in).
        if !vote.verify_signature() {
            tracing::warn!("Invalid vote signature");
            return vec![];
        }

        let vote_round = vote.round;
        let mut events = Vec::new();
        if let Some(evidence) = self.add_vote(vote) {
            events.push(BftEvent::Equivocation(evidence));
        }

        // Round skip (Tendermint): follow a higher round only once validators
        // holding more than 1/3 of the stake are in it — at least one of them
        // is honest, so a single (or a few) Byzantine validators cannot drag
        // the network forward.
        if vote_round > self.round {
            if is_one_third_plus(self.stake_in_round(vote_round), self.total_stake) {
                tracing::info!(
                    "Round-sync: +1/3 stake at round {} (was {}) — skipping ahead",
                    vote_round,
                    self.round
                );
                events.extend(self.start_round(vote_round));
            }
            return events;
        }

        events.extend(self.check_quorum());
        events
    }

    /// Stake of the distinct validators with any vote in `round`.
    fn stake_in_round(&self, round: u64) -> u128 {
        let mut voters = HashSet::new();
        for step in [Step::Prevote, Step::Precommit] {
            if let Some(votes) = self.votes.get(&(round, step)) {
                voters.extend(votes.keys());
            }
        }
        voters
            .into_iter()
            .filter_map(|v| self.validators.get(v))
            .fold(0u128, |acc, v| acc.saturating_add(v.stake))
    }

    pub fn add_vote_public(&mut self, vote: Vote) -> Option<DoubleSignEvidence> {
        self.add_vote(vote)
    }

    pub fn check_quorum_public(&mut self) -> Vec<BftEvent> {
        self.check_quorum()
    }

    /// Record a vote. The first vote per (round, step, voter) is kept; a later
    /// vote for a different block is returned as equivocation evidence instead
    /// of silently replacing it.
    fn add_vote(&mut self, vote: Vote) -> Option<DoubleSignEvidence> {
        let round_votes = self.votes.entry((vote.round, vote.step)).or_default();

        if let Some(existing) = round_votes.get(&vote.voter) {
            if existing.block_hash != vote.block_hash {
                let first = existing.clone();
                self.conflicting_votes
                    .entry((vote.round, vote.step))
                    .or_default()
                    .entry(vote.voter.clone())
                    .or_insert_with(|| vote.clone());
                tracing::warn!(
                    "Equivocation by {} at height={} round={} step={:?}",
                    hex::encode(&vote.voter[..vote.voter.len().min(6)]),
                    vote.height,
                    vote.round,
                    vote.step
                );
                return Some(DoubleSignEvidence {
                    first,
                    second: vote,
                });
            }
            return None;
        }

        if round_votes.len() >= self.max_votes_per_round {
            tracing::warn!(
                "Too many votes for round {}, step {:?}",
                vote.round,
                vote.step
            );
            return None;
        }

        round_votes.insert(vote.voter.clone(), vote);
        None
    }

    /// Apply every rule whose condition now holds (paper lines 28, 36, 44,
    /// 49). Called after any new proposal or vote and on entering a round.
    fn check_quorum(&mut self) -> Vec<BftEvent> {
        let mut events = self.try_prevote_on_proposal();
        let round = self.round;

        match self.has_quorum(round, Step::Prevote) {
            // Line 36: +2/3 prevotes for a block we hold, in our round, once.
            // In the prevote step we lock on it and precommit it; in any later
            // step it still becomes our valid block (what we re-propose).
            Some(Some(hash))
                if matches!(self.step, Step::Prevote | Step::Precommit)
                    && self.polka_round != Some(round) =>
            {
                // Without the block we wait: the prevote timeout precommits nil.
                if let Some(block) = self.block_for(&hash) {
                    self.polka_round = Some(round);
                    if self.step == Step::Prevote {
                        self.locked_block = Some((block.clone(), round));
                        self.step = Step::Precommit;
                        self.start_timeout(Step::Precommit);
                        if let Some(vote) = self.sign_vote(Step::Precommit, Some(hash)) {
                            self.add_vote(vote.clone());
                            events.push(BftEvent::BroadcastVote(vote));
                        }
                    }
                    self.valid_block = Some((block, round));
                }
            }
            // Line 44: +2/3 prevotes for nil.
            Some(None) if self.step == Step::Prevote => {
                self.step = Step::Precommit;
                self.start_timeout(Step::Precommit);
                if let Some(vote) = self.sign_vote(Step::Precommit, None) {
                    self.add_vote(vote.clone());
                    events.push(BftEvent::BroadcastVote(vote));
                }
            }
            _ => {}
        }

        // Line 49: +2/3 precommits for a block in any round of this height
        // decide it, whatever step or round we are in.
        if self.step != Step::Commit {
            if let Some((decided_round, hash)) = self.precommit_quorum_any_round() {
                events.extend(self.decide(decided_round, hash));
            }
        }

        events
    }

    /// A (round, block) with +2/3 precommits at this height, lowest round
    /// first. (With less than 1/3 Byzantine stake there is at most one.)
    fn precommit_quorum_any_round(&self) -> Option<(u64, Hash)> {
        let mut rounds: Vec<u64> = self
            .votes
            .keys()
            .filter(|(_, step)| *step == Step::Precommit)
            .map(|(round, _)| *round)
            .collect();
        rounds.sort_unstable();
        rounds
            .into_iter()
            .find_map(|round| match self.has_quorum(round, Step::Precommit) {
                Some(Some(hash)) => Some((round, hash)),
                _ => None,
            })
    }

    /// Finalize `hash` (decided in `round`) and move to the next height, or
    /// ask the node for the block if we never received it.
    fn decide(&mut self, round: u64, hash: Hash) -> Vec<BftEvent> {
        let Some(proposal) = self.proposals_by_hash.get(&hash) else {
            tracing::info!("Precommit quorum for a block not held locally — requesting sync");
            return vec![BftEvent::NeedBlock(hash, self.height)];
        };
        let mut block = proposal.block.clone();
        let proposer = proposal.proposer.clone();
        block.commit = Some(self.commit_certificate(round, hash));
        let next_seed = block.header.schedule_seed();
        self.step = Step::Commit;
        let mut events = vec![BftEvent::FinalizeBlock(block, proposer)];

        // The decided block is the tip the next height builds on.
        self.schedule_seed = next_seed;
        self.height += 1;
        self.round = 0;
        self.step = Step::Propose;
        self.proposal = None;
        self.own_proposal = None;
        self.locked_block = None;
        self.valid_block = None;
        self.polka_round = None;
        self.votes.clear();
        self.conflicting_votes.clear();
        self.proposals_by_hash.clear();
        self.round_proposals.clear();
        // The new height needs its own propose timeout: if its round-0
        // proposer is offline, this is what moves it to round 1. Its
        // proposer first waits out the commit delay (the block time).
        self.start_timeout(Step::Propose);
        if let Some(deadline) = self.current_timeout.as_mut() {
            *deadline += Duration::from_millis(self.timeout_config.commit_delay_ms);
        }
        events.push(BftEvent::NewRound(self.height, 0));
        events
    }

    /// The precommits for `hash` in `round` at the current height.
    fn commit_certificate(&self, round: u64, hash: Hash) -> CommitCertificate {
        let mut precommits: Vec<Vote> = self
            .votes
            .get(&(round, Step::Precommit))
            .into_iter()
            .chain(self.conflicting_votes.get(&(round, Step::Precommit)))
            .flat_map(|votes| votes.values())
            .filter(|v| v.block_hash == Some(hash))
            .cloned()
            .collect();
        precommits.sort_by(|a, b| a.voter.cmp(&b.voter));
        CommitCertificate {
            height: self.height,
            round,
            block_hash: hash,
            precommits,
        }
    }

    pub fn has_quorum_public(&self, round: u64, step: Step) -> Option<Option<Hash>> {
        self.has_quorum(round, step)
    }

    fn has_quorum(&self, round: u64, step: Step) -> Option<Option<Hash>> {
        let votes = self.votes.get(&(round, step))?;
        let conflicting = self.conflicting_votes.get(&(round, step));

        // Each voter counts once per block: a double-signer's two votes are
        // for different blocks, so they land in different tallies.
        let mut counts: HashMap<Option<Hash>, u128> = HashMap::new();
        for vote in votes
            .values()
            .chain(conflicting.into_iter().flat_map(|c| c.values()))
        {
            let stake = self
                .validators
                .get(&vote.voter)
                .map(|v| v.stake)
                .unwrap_or(0);
            let entry = counts.entry(vote.block_hash).or_default();
            *entry = entry.saturating_add(stake);
        }

        counts
            .into_iter()
            .find(|(_, stake)| is_quorum(*stake, self.total_stake))
            .map(|(hash, _)| hash)
    }

    /// Set the schedule seed of the chain tip the current height builds on.
    /// Set the target block time (`TimeoutConfig::commit_delay_ms`).
    pub fn set_commit_delay(&mut self, delay: Duration) {
        self.timeout_config.commit_delay_ms = delay.as_millis() as u64;
    }

    pub fn set_schedule_seed(&mut self, seed: Hash) {
        self.schedule_seed = seed;
    }

    pub fn schedule_seed(&self) -> Hash {
        self.schedule_seed
    }

    fn select_proposer(&self, height: u64, round: u64) -> Vec<u8> {
        let set = self
            .validators
            .values()
            .map(|v| (v.public_key.as_slice(), v.stake));
        match common::consensus_types::select_proposer(set, &self.schedule_seed, height, round) {
            Some(pk) => pk,
            None => {
                tracing::error!("No validators with stake configured!");
                self.public_key.clone()
            }
        }
    }

    pub fn is_proposer(&self, height: u64, round: u64) -> bool {
        self.select_proposer(height, round) == self.public_key
    }

    fn calculate_timeout(&self, step: Step, round: u64) -> Duration {
        let base_timeout_ms = match step {
            Step::Propose => self.timeout_config.propose_timeout_ms,
            Step::Prevote => self.timeout_config.prevote_timeout_ms,
            Step::Precommit => self.timeout_config.precommit_timeout_ms,
            Step::Commit => return Duration::from_secs(0),
        };
        let timeout_ms = base_timeout_ms
            .saturating_add(self.timeout_config.timeout_delta_ms.saturating_mul(round))
            .min(self.timeout_config.max_timeout_ms.max(base_timeout_ms));
        Duration::from_millis(timeout_ms)
    }

    fn start_timeout(&mut self, step: Step) {
        let timeout_duration = self.calculate_timeout(step, self.round);
        self.current_timeout = Some(Instant::now() + timeout_duration);
        self.timeout_step = Some(step);
    }

    /// The pending timeout, if it has expired. Fires once: the node polls
    /// this every millisecond, and a timeout reported on every poll until it
    /// was handled once queued several copies (each advancing a round).
    pub fn check_timeout(&mut self) -> Option<BftEvent> {
        if let (Some(timeout_instant), Some(step)) = (self.current_timeout, self.timeout_step) {
            if Instant::now() >= timeout_instant {
                self.current_timeout = None;
                self.timeout_step = None;
                return Some(BftEvent::Timeout {
                    step,
                    height: self.height,
                    round: self.round,
                });
            }
        }
        None
    }

    /// Handle a timeout reported by `check_timeout`, unless the engine has
    /// left the height, round or step it was scheduled for. A stale timeout
    /// from the previous height used to be applied to the next one, throwing
    /// away its round 0 (the busiest heights lost a whole round each).
    pub fn handle_timeout(&mut self, step: Step, height: u64, round: u64) -> Vec<BftEvent> {
        if height != self.height || round != self.round || step != self.step {
            return vec![];
        }
        match step {
            Step::Propose => self.handle_timeout_propose(),
            Step::Prevote => self.handle_timeout_prevote(),
            Step::Precommit => self.handle_timeout_precommit(),
            Step::Commit => vec![],
        }
    }

    pub fn handle_timeout_propose(&mut self) -> Vec<BftEvent> {
        tracing::info!(
            "Propose timeout at height={} round={} — voting nil",
            self.height,
            self.round
        );
        self.step = Step::Prevote;
        self.start_timeout(Step::Prevote);

        let mut events = Vec::new();
        if let Some(vote) = self.sign_vote(Step::Prevote, None) {
            self.add_vote(vote.clone());
            events.push(BftEvent::BroadcastVote(vote));
        }
        events.extend(self.check_quorum());
        events
    }

    pub fn handle_timeout_prevote(&mut self) -> Vec<BftEvent> {
        tracing::info!(
            "Prevote timeout at height={} round={} — precommitting nil",
            self.height,
            self.round
        );
        self.step = Step::Precommit;
        self.start_timeout(Step::Precommit);

        let mut events = Vec::new();
        if let Some(vote) = self.sign_vote(Step::Precommit, None) {
            self.add_vote(vote.clone());
            events.push(BftEvent::BroadcastVote(vote));
        }
        events.extend(self.check_quorum());
        events
    }

    pub fn handle_timeout_precommit(&mut self) -> Vec<BftEvent> {
        tracing::info!(
            "Precommit timeout at height={} round={} — advancing round",
            self.height,
            self.round
        );
        let new_round = self.round + 1;
        self.start_round(new_round)
    }

    pub fn collect_past_round_votes(&self) -> Vec<&Vote> {
        self.votes
            .iter()
            .filter(|((round, _step), _)| *round < self.round)
            .flat_map(|(_, voter_map)| voter_map.values())
            .collect()
    }

    pub fn validator_count(&self) -> usize {
        self.validators.len()
    }

    /// Current validator set as (public key, stake), sorted by key.
    pub fn validator_set(&self) -> Vec<(Vec<u8>, u128)> {
        let mut set: Vec<(Vec<u8>, u128)> = self
            .validators
            .values()
            .map(|v| (v.public_key.clone(), v.stake))
            .collect();
        set.sort();
        set
    }

    /// Replace the validator set. Call only between heights (after a block is
    /// finalized): changing it mid-height changes what counts as a quorum.
    pub fn update_validator_set(&mut self, validators: Vec<ValidatorInfo>) {
        self.validators.clear();
        self.total_stake = 0;
        for v in validators {
            if !v.slashed {
                self.total_stake = self.total_stake.saturating_add(v.stake);
                self.validators.insert(v.public_key.clone(), v);
            }
        }
    }

    /// Reset consensus state to begin voting at a new height after re-syncing
    /// the chain from peers. The lock is kept when staying at the same height
    /// (dropping it there would allow voting against it), and the signing
    /// watermark is never reset.
    pub fn reset_to_height(&mut self, new_height: u64) -> Vec<BftEvent> {
        let new_height = new_height.max(1);
        if new_height != self.height {
            self.locked_block = None;
            self.valid_block = None;
            self.round = 0;
        }
        self.height = new_height;
        self.step = Step::Propose;
        self.proposal = None;
        self.own_proposal = None;
        self.votes.clear();
        self.conflicting_votes.clear();
        self.proposals_by_hash.clear();
        self.round_proposals.clear();
        self.polka_round = None;
        self.current_timeout = None;
        self.timeout_step = None;
        let round = self.round;
        self.start_round(round)
    }

    /// Re-broadcast our current proposal if we are still at the height/round it
    /// was created for. This lets peers that entered the height/round late (and
    /// therefore missed the original broadcast) still receive it and vote.
    ///
    /// A re-proposal (`valid_round` set) also re-sends its proof of lock: the
    /// prevotes for it in `valid_round`. Gossip delivers each message once, so
    /// a validator that missed them (e.g. across a partition) would otherwise
    /// never prevote the re-proposal, while validators locked on it never
    /// prevote anything else — a permanent split.
    pub fn re_propose(&mut self) -> Vec<BftEvent> {
        let Some(proposal) = self.own_proposal.as_ref() else {
            return vec![];
        };
        if proposal.height != self.height
            || proposal.round != self.round
            || self.step == Step::Commit
        {
            return vec![];
        }
        let mut events = vec![BftEvent::BroadcastProposal(proposal.clone())];
        if let Some(vr) = proposal.valid_round {
            let hash = proposal.block.hash();
            events.extend(
                self.votes
                    .get(&(vr, Step::Prevote))
                    .into_iter()
                    .chain(self.conflicting_votes.get(&(vr, Step::Prevote)))
                    .flat_map(|votes| votes.values())
                    .filter(|v| v.block_hash == Some(hash))
                    .cloned()
                    .map(BftEvent::RelayVote),
            );
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::crypto;
    use common::types::Header;

    fn make_block(slot: u64) -> Block {
        Block {
            header: Header {
                parent_hash: [0u8; 32],
                slot,
                state_root: [0u8; 32],
                extrinsics_root: [0u8; 32],
                epoch: 0,
                validator_set_id: 0,
                signature: vec![],
                gas_used: 0,
                base_fee: 0,
                timestamp: 0,
                last_commit_hash: [0; 32],
                proposer: Vec::new(),
                next_validators_hash: [0; 32],
                seed_reveal: vec![],
                seed: [0; 32],
            },
            extrinsics: vec![],
            commit: None,
            last_commit: None,
        }
    }

    struct Validator {
        sk: crypto::SigningKey,
        pk: Vec<u8>,
    }

    impl Validator {
        fn new() -> Self {
            let sk = crypto::SigningKey::generate();
            let pk = sk.public_key();
            Self { sk, pk }
        }

        fn key(&self) -> crypto::SigningKey {
            crypto::SigningKey::from_bytes(&self.sk.to_bytes()).unwrap()
        }

        fn vote(&self, height: u64, round: u64, step: Step, hash: Option<Hash>) -> Vote {
            let mut vote = Vote {
                height,
                round,
                step,
                block_hash: hash,
                signature: vec![],
                voter: self.pk.clone(),
            };
            vote.signature = self.sk.sign(&vote.signing_bytes());
            vote
        }

        fn proposal(&self, height: u64, round: u64, block: Block) -> Proposal {
            let mut proposal = Proposal {
                height,
                round,
                block,
                signature: vec![],
                proposer: self.pk.clone(),
                valid_round: None,
            };
            proposal.signature = self.sk.sign(&proposal.signing_bytes());
            proposal
        }
    }

    fn validator_set(n: usize, stake: u128) -> (Vec<Validator>, Vec<ValidatorInfo>) {
        let vals: Vec<Validator> = (0..n).map(|_| Validator::new()).collect();
        let infos = vals
            .iter()
            .map(|v| ValidatorInfo {
                public_key: v.pk.clone(),
                stake,
                slashed: false,
            })
            .collect();
        (vals, infos)
    }

    /// Engine run by `vals[me]`.
    fn engine_for(vals: &[Validator], infos: &[ValidatorInfo], me: usize) -> BftEngine {
        BftEngine::new(vals[me].pk.clone(), infos.to_vec(), 1, vals[me].key())
    }

    /// Index of the proposer for (height, round).
    fn proposer_index(
        vals: &[Validator],
        infos: &[ValidatorInfo],
        height: u64,
        round: u64,
    ) -> usize {
        let engine = engine_for(vals, infos, 0);
        let pk = engine.select_proposer(height, round);
        vals.iter().position(|v| v.pk == pk).unwrap()
    }

    #[test]
    fn round_timeouts_grow_linearly_and_are_capped() {
        let (vals, infos) = validator_set(1, 100);
        let engine = engine_for(&vals, &infos, 0);
        let t = |round| engine.calculate_timeout(Step::Propose, round).as_millis();
        assert_eq!(t(0), 3_000);
        assert_eq!(t(4), 5_000);
        assert_eq!(t(29), 17_500);
        assert_eq!(t(10_000), 30_000);
    }

    #[test]
    fn test_bft_single_validator_full_flow() {
        let (vals, infos) = validator_set(1, 100);
        let mut engine = engine_for(&vals, &infos, 0);

        let events = engine.start_round(0);
        assert!(matches!(events[0], BftEvent::NewRound(1, 0)));

        let events = engine.create_proposal(make_block(1));
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::BroadcastProposal(_))));
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::BroadcastVote(v) if v.step == Step::Precommit)));
        let finalized = events.iter().find_map(|e| match e {
            BftEvent::FinalizeBlock(b, _) => Some(b.clone()),
            _ => None,
        });
        let block = finalized.expect("single validator finalizes its own proposal");
        let cert = block
            .commit
            .as_ref()
            .expect("finalized block carries a certificate");
        assert_eq!(
            cert.verify(&block.hash(), 1, &infos).unwrap(),
            vec![vals[0].pk.clone()]
        );

        assert_eq!(engine.height, 2);
        assert_eq!(engine.round, 0);
        assert_eq!(engine.step, Step::Propose);
    }

    #[test]
    fn test_proposal_must_be_signed() {
        let (vals, infos) = validator_set(1, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        let bad_proposal = Proposal {
            height: 1,
            round: 0,
            block: make_block(1),
            signature: vec![],
            proposer: vals[0].pk.clone(),
            valid_round: None,
        };
        assert!(engine.handle_proposal(bad_proposal).is_empty());
    }

    /// After a commit the next height must schedule its own propose timeout,
    /// or an offline round-0 proposer stalls the chain forever.
    #[test]
    fn commit_schedules_the_next_heights_propose_timeout() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        // The block time delays the next height's proposal, so it extends
        // that height's round-0 propose timeout.
        engine.set_commit_delay(Duration::from_secs(60));
        engine.start_round(0);
        let height = engine.height;
        let block = make_block(height - 1);
        let hash = block.hash();
        let proposer = engine.select_proposer(height, 0);
        let signer = vals.iter().find(|v| v.pk == proposer).unwrap();
        engine.handle_proposal(signer.proposal(height, 0, block));
        for v in &vals {
            engine.handle_vote(v.vote(height, 0, Step::Prevote, Some(hash)));
        }
        let events: Vec<_> = vals
            .iter()
            .flat_map(|v| engine.handle_vote(v.vote(height, 0, Step::Precommit, Some(hash))))
            .collect();
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::FinalizeBlock(..))));
        assert_eq!(
            (engine.height, engine.round, engine.step),
            (height + 1, 0, Step::Propose)
        );
        assert_eq!(engine.timeout_step, Some(Step::Propose));
        let deadline = engine.current_timeout.unwrap();
        let base = Duration::from_millis(engine.timeout_config.propose_timeout_ms);
        assert!(deadline >= Instant::now() + base + Duration::from_secs(59));
        // A round started any other way gets no delay.
        engine.start_round(1);
        assert!(engine.current_timeout.unwrap() < Instant::now() + Duration::from_secs(59));
    }

    #[test]
    fn stale_timeouts_are_ignored_and_fire_once() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.timeout_config = TimeoutConfig {
            commit_delay_ms: 0,
            propose_timeout_ms: 0,
            prevote_timeout_ms: 0,
            precommit_timeout_ms: 0,
            timeout_delta_ms: 0,
            max_timeout_ms: 0,
        };
        engine.start_round(0);
        let height = engine.height;

        // Expired: reported exactly once.
        let fired = engine.check_timeout().expect("expired timeout fires");
        assert!(engine.check_timeout().is_none());
        let BftEvent::Timeout {
            step,
            height: h,
            round,
        } = fired
        else {
            panic!("expected a timeout, got {:?}", fired);
        };
        assert_eq!((step, h, round), (Step::Propose, height, 0));

        // The engine moves to the next height before handling it: ignored,
        // round 0 of the new height is kept.
        engine.reset_to_height(height + 1);
        assert!(engine.handle_timeout(step, h, round).is_empty());
        assert_eq!((engine.height, engine.round), (height + 1, 0));
        // A timeout for another step of the current round is stale too.
        assert!(engine
            .handle_timeout(Step::Precommit, height + 1, 0)
            .is_empty());
        assert_eq!(engine.round, 0);
        // The current one is handled.
        assert!(!engine
            .handle_timeout(Step::Propose, height + 1, 0)
            .is_empty());
    }

    #[test]
    fn test_timeout_propose_votes_nil() {
        let (vals, infos) = validator_set(1, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        let events = engine.handle_timeout_propose();
        match &events[0] {
            BftEvent::BroadcastVote(v) => {
                assert_eq!(v.step, Step::Prevote);
                assert!(v.block_hash.is_none());
            }
            other => panic!("Expected BroadcastVote, got {:?}", other),
        }
        assert!(!events
            .iter()
            .any(|e| matches!(e, BftEvent::FinalizeBlock(..))));
    }

    #[test]
    fn test_four_validators_full_flow() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 0);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        engine.start_round(0);

        let block = make_block(1);
        let hash = block.hash();
        let events = engine.handle_proposal(vals[p].proposal(1, 0, block));
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::BroadcastVote(v) if v.step == Step::Prevote)));

        // Our prevote + the proposer's = 2 of 4: not a quorum.
        engine.handle_vote(vals[p].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.step, Step::Prevote);

        // A third prevote is a quorum: we precommit.
        let other = (0..4).find(|i| *i != p && *i != me).unwrap();
        let events = engine.handle_vote(vals[other].vote(1, 0, Step::Prevote, Some(hash)));
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::BroadcastVote(v) if v.step == Step::Precommit)));

        // Precommits: ours + 2 more finalize, with a 3-signer certificate.
        engine.handle_vote(vals[p].vote(1, 0, Step::Precommit, Some(hash)));
        let events = engine.handle_vote(vals[other].vote(1, 0, Step::Precommit, Some(hash)));
        let block = events
            .iter()
            .find_map(|e| match e {
                BftEvent::FinalizeBlock(b, _) => Some(b.clone()),
                _ => None,
            })
            .expect("3 of 4 precommits finalize");
        let cert = block.commit.unwrap();
        assert_eq!(cert.verify(&hash, 1, &infos).unwrap().len(), 3);
    }

    /// Regression: the threshold was `>= floor(2N/3)`, so 2 of 4 equal-stake
    /// validators could finalize — two disjoint pairs could finalize
    /// conflicting blocks.
    #[test]
    fn test_two_of_four_is_not_a_quorum() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        let hash = make_block(1).hash();

        engine.add_vote_public(vals[0].vote(1, 0, Step::Prevote, Some(hash)));
        engine.add_vote_public(vals[1].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), None);

        engine.add_vote_public(vals[2].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), Some(Some(hash)));
    }

    #[test]
    fn test_two_of_three_is_not_a_quorum() {
        // n = 3 tolerates no faults: all three are needed.
        let (vals, infos) = validator_set(3, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        let hash = make_block(1).hash();
        engine.add_vote_public(vals[0].vote(1, 0, Step::Prevote, Some(hash)));
        engine.add_vote_public(vals[1].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), None);
        engine.add_vote_public(vals[2].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), Some(Some(hash)));
    }

    #[test]
    fn test_wei_scale_stakes_require_real_two_thirds() {
        // Stakes live in the wei range; 2/3 of 2.4e24 must be exceeded.
        let vals: Vec<Validator> = (0..3).map(|_| Validator::new()).collect();
        let stakes = [
            1_000_000_000_000_000_000_000_000u128, // 1e24
            800_000_000_000_000_000_000_000u128,   // 8e23
            600_000_000_000_000_000_000_000u128,   // 6e23
        ];
        let infos: Vec<ValidatorInfo> = vals
            .iter()
            .zip(stakes)
            .map(|(v, stake)| ValidatorInfo {
                public_key: v.pk.clone(),
                stake,
                slashed: false,
            })
            .collect();
        let mut engine = engine_for(&vals, &infos, 0);
        let hash = make_block(1).hash();

        engine.add_vote_public(vals[0].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), None);
        // 1e24 + 8e23 = 1.8e24 > 1.6e24.
        engine.add_vote_public(vals[1].vote(1, 0, Step::Prevote, Some(hash)));
        assert_eq!(engine.has_quorum_public(0, Step::Prevote), Some(Some(hash)));
    }

    /// Regression: the round used to jump before the signature was checked,
    /// so one forged vote with a huge round stalled every node.
    #[test]
    fn test_forged_high_round_vote_does_not_move_round() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        let mut forged = vals[1].vote(1, 50, Step::Prevote, None);
        forged.signature = vals[2].sk.sign(&forged.signing_bytes()); // wrong signer
        assert!(engine.handle_vote(forged).is_empty());
        assert_eq!(engine.round, 0);

        let far = vals[1].vote(1, u64::MAX, Step::Prevote, None);
        assert!(engine.handle_vote(far).is_empty());
        assert_eq!(engine.round, 0);
    }

    #[test]
    fn test_round_skip_needs_more_than_one_third_stake() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        // One validator (1/4) at round 3: not enough to follow.
        engine.handle_vote(vals[1].vote(1, 3, Step::Prevote, None));
        assert_eq!(engine.round, 0);

        // A second one (2/4 > 1/3): follow to round 3.
        let events = engine.handle_vote(vals[2].vote(1, 3, Step::Precommit, None));
        assert_eq!(engine.round, 3);
        assert!(events.iter().any(|e| matches!(e, BftEvent::NewRound(1, 3))));

        // Votes from lower rounds are now ignored.
        assert!(engine
            .handle_vote(vals[3].vote(1, 1, Step::Prevote, None))
            .is_empty());
    }

    #[test]
    fn test_future_proposal_waits_for_round() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 2);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        engine.start_round(0);

        let block = make_block(1);
        assert!(engine
            .handle_proposal(vals[p].proposal(1, 2, block.clone()))
            .is_empty());
        assert_eq!(engine.round, 0, "a proposal alone never moves the round");

        // Entering round 2 replays the stored proposal: we prevote it.
        let events = engine.start_round(2);
        assert!(events.iter().any(|e| matches!(
            e,
            BftEvent::BroadcastVote(v) if v.step == Step::Prevote && v.block_hash == Some(block.hash())
        )));
    }

    /// Regression: a second, conflicting vote silently replaced the first.
    #[test]
    fn test_equivocation_produces_evidence() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        let a = make_block(1).hash();
        let b = make_block(2).hash();
        let first = vals[1].vote(1, 0, Step::Prevote, Some(a));
        let second = vals[1].vote(1, 0, Step::Prevote, Some(b));

        assert!(engine.handle_vote(first.clone()).is_empty());
        // Re-delivery of the same vote is not equivocation.
        assert!(engine.handle_vote(first.clone()).is_empty());

        let events = engine.handle_vote(second.clone());
        let evidence = events
            .iter()
            .find_map(|e| match e {
                BftEvent::Equivocation(ev) => Some(ev.clone()),
                _ => None,
            })
            .expect("conflicting vote yields evidence");
        assert!(evidence.is_valid());
        assert_eq!(evidence.first, first);
        assert_eq!(evidence.second, second);

        // The first vote is the one that counts.
        let kept = &engine.votes[&(0, Step::Prevote)][&vals[1].pk];
        assert_eq!(kept.block_hash, Some(a));
    }

    /// Regression: the lock was persisted as `None`, so after a restart a
    /// validator could prevote against its lock; there was also no guard
    /// against signing twice for the same height/round/step.
    #[test]
    fn test_safety_state_survives_restart() {
        let (vals, infos) = validator_set(4, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);
        let locked = make_block(1);
        engine.locked_block = Some((locked.clone(), 0));
        engine.handle_timeout_propose(); // signs a nil prevote at (1, 0)

        let saved = serde_json::to_string(&engine.safety_state()).unwrap();

        // "Restart": a fresh engine at the same height.
        let mut restarted = engine_for(&vals, &infos, 0);
        restarted.restore_safety_state(serde_json::from_str(&saved).unwrap());
        assert_eq!(restarted.locked_block, Some((locked.clone(), 0)));

        // Already prevoted at (1, 0): must not sign another prevote there.
        restarted.start_round(0);
        assert!(restarted.handle_timeout_propose().is_empty());

        // Next round: locked on `locked`, so a different block gets nil.
        restarted.start_round(1);
        let p = proposer_index(&vals, &infos, 1, 1);
        if p != 0 {
            let other = make_block(9);
            let events = restarted.handle_proposal(vals[p].proposal(1, 1, other));
            assert!(events.iter().any(|e| matches!(
                e,
                BftEvent::BroadcastVote(v) if v.step == Step::Prevote && v.block_hash.is_none()
            )));
        }
    }

    fn proposal_with_valid_round(
        v: &Validator,
        height: u64,
        round: u64,
        block: Block,
        valid_round: Option<u64>,
    ) -> Proposal {
        let mut proposal = v.proposal(height, round, block);
        proposal.valid_round = valid_round;
        proposal.signature = v.sk.sign(&proposal.signing_bytes());
        proposal
    }

    fn prevoted(events: &[BftEvent]) -> Option<Option<Hash>> {
        events.iter().find_map(|e| match e {
            BftEvent::BroadcastVote(v) if v.step == Step::Prevote => Some(v.block_hash),
            _ => None,
        })
    }

    /// Three validators other than `me`.
    fn others(me: usize) -> Vec<usize> {
        (0..4).filter(|i| *i != me).take(3).collect()
    }

    /// Paper line 28: a validator locked in round 0 prevotes a block
    /// re-proposed with valid_round 1 once it holds that round's prevote
    /// quorum (the old engine prevoted nil here, which could stall a height).
    #[test]
    fn locked_validator_follows_a_later_proof_of_lock() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 2);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        let (a, b) = (make_block(1), make_block(2));
        engine.locked_block = Some((a, 0));
        engine.start_round(2);
        for i in others(me) {
            engine.handle_vote(vals[i].vote(1, 1, Step::Prevote, Some(b.hash())));
        }
        let events = engine.handle_proposal(proposal_with_valid_round(
            &vals[p],
            1,
            2,
            b.clone(),
            Some(1),
        ));
        assert_eq!(prevoted(&events), Some(Some(b.hash())));
    }

    /// A re-proposal waits for its proof of lock, then prevotes when the
    /// last of those prevotes arrives.
    #[test]
    fn reproposal_waits_for_its_proof_of_lock() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 2);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        let b = make_block(2);
        engine.start_round(2);
        let events = engine.handle_proposal(proposal_with_valid_round(
            &vals[p],
            1,
            2,
            b.clone(),
            Some(1),
        ));
        assert_eq!(prevoted(&events), None, "no proof of lock yet");
        let mut all = Vec::new();
        for i in others(me) {
            all.extend(engine.handle_vote(vals[i].vote(1, 1, Step::Prevote, Some(b.hash()))));
        }
        assert_eq!(prevoted(&all), Some(Some(b.hash())));
    }

    /// Locked after the proof-of-lock round: the lock wins, prevote nil.
    #[test]
    fn lock_newer_than_the_proof_of_lock_prevotes_nil() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 2);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        let (a, b) = (make_block(1), make_block(2));
        engine.locked_block = Some((a, 1));
        engine.start_round(2);
        for i in others(me) {
            engine.handle_vote(vals[i].vote(1, 0, Step::Prevote, Some(b.hash())));
        }
        let events = engine.handle_proposal(proposal_with_valid_round(&vals[p], 1, 2, b, Some(0)));
        assert_eq!(prevoted(&events), Some(None));
    }

    /// Paper lines 14-19: the proposer re-proposes its valid block, naming
    /// the round of its prevote quorum.
    #[test]
    fn proposer_reproposes_its_valid_block() {
        let (vals, infos) = validator_set(4, 100);
        let me = proposer_index(&vals, &infos, 1, 1);
        let mut engine = engine_for(&vals, &infos, me);
        let a = make_block(1);
        engine.valid_block = Some((a.clone(), 0));
        for i in others(me) {
            engine.handle_vote(vals[i].vote(1, 0, Step::Prevote, Some(a.hash())));
        }
        engine.start_round(1);
        let events = engine.create_proposal(make_block(7));
        let proposal = events
            .iter()
            .find_map(|e| match e {
                BftEvent::BroadcastProposal(p) => Some(p.clone()),
                _ => None,
            })
            .expect("proposes");
        assert_eq!(proposal.block.hash(), a.hash());
        assert_eq!(proposal.valid_round, Some(0));
        assert_eq!(prevoted(&events), Some(Some(a.hash())));
    }

    /// Two proposals for one round yield verifiable evidence; more are
    /// ignored instead of evicting the real proposal.
    #[test]
    fn proposal_equivocation_is_reported_and_bounded() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 0);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        engine.start_round(0);
        let (a, b, c) = (make_block(1), make_block(2), make_block(3));
        let events = engine.handle_proposal(vals[p].proposal(1, 0, a.clone()));
        assert_eq!(prevoted(&events), Some(Some(a.hash())));

        let events = engine.handle_proposal(vals[p].proposal(1, 0, b));
        let evidence = events
            .iter()
            .find_map(|e| match e {
                BftEvent::ProposalEquivocation(ev) => Some(ev.clone()),
                _ => None,
            })
            .expect("equivocation reported");
        assert!(evidence.is_valid());
        assert_eq!(evidence.first.proposer, vals[p].pk);

        assert!(engine.handle_proposal(vals[p].proposal(1, 0, c)).is_empty());
        assert_eq!(engine.proposals_by_hash.len(), 2);
        assert!(engine.proposals_by_hash.contains_key(&a.hash()));
    }

    /// Paper line 49: a precommit quorum from an earlier round decides the
    /// height even after the node moved on, using a late proposal.
    #[test]
    fn precommit_quorum_from_an_earlier_round_decides() {
        let (vals, infos) = validator_set(4, 100);
        let p = proposer_index(&vals, &infos, 1, 0);
        let me = (p + 1) % 4;
        let mut engine = engine_for(&vals, &infos, me);
        engine.start_round(3);
        let a = make_block(1);
        engine.handle_proposal(vals[p].proposal(1, 0, a.clone()));
        let mut events = Vec::new();
        for i in others(me) {
            events.extend(engine.handle_vote(vals[i].vote(1, 0, Step::Precommit, Some(a.hash()))));
        }
        let finalized = events.iter().find_map(|e| match e {
            BftEvent::FinalizeBlock(block, _) => Some(block.clone()),
            _ => None,
        });
        let finalized = finalized.expect("decided");
        assert_eq!(finalized.hash(), a.hash());
        assert_eq!(finalized.commit.as_ref().unwrap().round, 0);
        assert_eq!(engine.height, 2);
    }

    #[test]
    fn test_commit_certificate_rejects_tampering() {
        let (vals, infos) = validator_set(4, 100);
        let hash = make_block(1).hash();
        let precommits: Vec<Vote> = vals[..3]
            .iter()
            .map(|v| v.vote(1, 0, Step::Precommit, Some(hash)))
            .collect();
        let cert = CommitCertificate {
            height: 1,
            round: 0,
            block_hash: hash,
            precommits: precommits.clone(),
        };
        assert!(cert.verify(&hash, 1, &infos).is_ok());

        // Wrong block / height.
        assert!(cert.verify(&make_block(2).hash(), 1, &infos).is_err());
        assert!(cert.verify(&hash, 2, &infos).is_err());

        // Only 2 of 4 signers.
        let short = CommitCertificate {
            precommits: precommits[..2].to_vec(),
            ..cert.clone()
        };
        assert!(short.verify(&hash, 1, &infos).is_err());

        // Same signer counted twice.
        let dup = CommitCertificate {
            precommits: vec![
                precommits[0].clone(),
                precommits[0].clone(),
                precommits[1].clone(),
            ],
            ..cert.clone()
        };
        assert!(dup.verify(&hash, 1, &infos).is_err());

        // Bad signature.
        let mut forged = cert.clone();
        forged.precommits[2].signature = vals[3].sk.sign(&forged.precommits[2].signing_bytes());
        assert!(forged.verify(&hash, 1, &infos).is_err());
    }

    #[test]
    fn test_re_propose_rebroadcasts_current_proposal() {
        let (vals, infos) = validator_set(3, 100);
        let p = proposer_index(&vals, &infos, 1, 0);
        let mut engine = engine_for(&vals, &infos, p);
        engine.start_round(0);
        engine.create_proposal(make_block(0));

        let events = engine.re_propose();
        assert_eq!(events.len(), 1);
        assert!(matches!(events[0], BftEvent::BroadcastProposal(_)));

        // After moving to a new round the old proposal must not be re-broadcast.
        engine.start_round(1);
        assert!(engine.re_propose().is_empty());
    }

    #[test]
    fn test_reset_to_height_clears_lock_and_votes() {
        let (vals, infos) = validator_set(1, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);

        engine.locked_block = Some((make_block(5), 0));
        engine.handle_timeout_propose();
        engine.handle_timeout_prevote();

        // Same height: the lock must survive the reset.
        engine.reset_to_height(1);
        assert!(engine.locked_block.is_some());

        let events = engine.reset_to_height(42);
        assert_eq!(engine.height, 42);
        assert_eq!(engine.round, 0);
        assert_eq!(engine.step, Step::Propose);
        assert!(engine.locked_block.is_none());
        assert!(engine.valid_block.is_none());
        assert!(engine.proposal.is_none());
        assert!(engine.votes.is_empty());
        assert!(events
            .iter()
            .any(|e| matches!(e, BftEvent::NewRound(42, 0))));
    }

    #[test]
    fn test_votes_retained_across_rounds() {
        let (vals, infos) = validator_set(1, 100);
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);
        engine.handle_timeout_propose();
        engine.start_round(1);
        assert!(!engine.collect_past_round_votes().is_empty());
    }

    /// Fuzz-style: a stream of random votes and proposals — mostly validly
    /// signed by real validators, with arbitrary heights, rounds, steps and
    /// hashes, plus garbage signatures and unknown voters — must never panic
    /// the engine, and it must never sign twice for the same slot.
    #[test]
    fn test_engine_survives_random_messages() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
            fn below(&mut self, n: u64) -> u64 {
                self.next() % n.max(1)
            }
        }
        let (vals, infos) = validator_set(4, 100);
        let outsider = Validator::new();
        let mut engine = engine_for(&vals, &infos, 0);
        engine.start_round(0);
        let mut rng = Rng(0xDEAD_BEEF_CAFE_F00D);
        let mut signed: HashSet<(u64, u64, Step)> = HashSet::new();

        for _ in 0..5_000 {
            let who = rng.below(5) as usize;
            let signer = if who == 4 { &outsider } else { &vals[who] };
            let height = match rng.below(4) {
                0 => rng.next(),
                _ => engine.height.saturating_add(rng.below(2)),
            };
            let round = match rng.below(4) {
                0 => rng.next(),
                _ => engine.round + rng.below(3),
            };
            let hash = match rng.below(3) {
                0 => None,
                _ => Some(make_block(rng.below(3)).hash()),
            };
            let step = [Step::Propose, Step::Prevote, Step::Precommit, Step::Commit]
                [rng.below(4) as usize];
            let events = if rng.below(4) == 0 {
                let mut p = signer.proposal(height, round, make_block(height.wrapping_sub(1)));
                if rng.below(3) == 0 {
                    p.signature = vec![rng.next() as u8; rng.below(80) as usize];
                }
                engine.handle_proposal(p)
            } else {
                let mut v = signer.vote(height, round, step, hash);
                if rng.below(3) == 0 {
                    v.signature = vec![rng.next() as u8; rng.below(80) as usize];
                }
                engine.handle_vote(v)
            };
            let mut events = events;
            if rng.below(10) == 0 {
                events.extend(match rng.below(3) {
                    0 => engine.handle_timeout_propose(),
                    1 => engine.handle_timeout_prevote(),
                    _ => engine.handle_timeout_precommit(),
                });
            }
            for e in &events {
                if let BftEvent::BroadcastVote(v) = e {
                    assert!(
                        signed.insert((v.height, v.round, v.step)),
                        "signed twice at {:?}",
                        (v.height, v.round, v.step)
                    );
                }
            }
        }
    }
}
