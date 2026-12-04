// -*- mode: Bluespec; -*-
/**
 * Model of one height of Nebula's BFT engine (`consensus/src/bft.rs`), for
 * checking safety: no two correct validators decide different blocks.
 *
 * Each rule mirrors a function of the engine, which follows Algorithm 1 of
 * Buchman, Kwon, Milosevic, "The latest gossip on BFT consensus" (2018):
 *
 *   propose          create_proposal           (paper lines 14-19)
 *   prevoteFresh     try_prevote_on_proposal   (line 22)
 *   prevoteRepropose try_prevote_on_proposal   (line 28)
 *   lockOnPolka      check_quorum              (line 36)
 *   precommitNil     check_quorum              (line 44)
 *   decide           check_quorum              (line 49)
 *   roundSkip        handle_vote               (line 55)
 *   timeouts         handle_timeout_*          (lines 57, 61, 65)
 *
 * Four validators with equal stake, one Byzantine (`f`): it can send any
 * votes (including two different ones for the same round and step) and, in
 * rounds where it is the proposer, any number of different proposals. The
 * proposer of each round is chosen arbitrarily at the start, so every
 * assignment (Byzantine or correct proposers, repeated proposers) is
 * explored. Messages are delivered in any order, any number of times late,
 * or never; timeouts fire at any moment of their step. Safety must hold
 * under all of that.
 *
 * Votes are tallied as the engine does: each validator counts once per
 * value (a double-signer counts in both tallies), and a quorum is more than
 * 2/3 of the stake (3 of 4).
 *
 * IGNORE_LOCKS = true removes the lock check (a mutant): the checker must
 * then find an agreement violation, which shows the model can catch one.
 *
 * Run (from this directory):
 *   quint run nebula_bft.qnt --main=safe   --invariant=agreement --max-samples=100000 --max-steps=40
 *   quint run nebula_bft.qnt --main=mutant --invariant=agreement --max-samples=100000 --max-steps=40
 *   quint verify nebula_bft.qnt --main=safe --invariant=agreement --max-steps=12   (Apalache, needs Java)
 */
module nebula_bft {
  const IGNORE_LOCKS: bool

  type Proc = str
  type Proposal = { src: Proc, round: int, value: str, validRound: int }
  type Vote = { src: Proc, round: int, value: str }
  type Msgs = { proposals: Set[Proposal], prevotes: Set[Vote], precommits: Set[Vote] }
  type PState = {
    round: int,
    step: str,          // "propose" | "prevote" | "precommit" | "decided"
    lockedValue: str,
    lockedRound: int,   // -1: not locked
    validValue: str,
    validRound: int,    // -1: none
    polkaRound: int,    // round of the last polka acted on (-1: none)
    decision: str,      // NONE until decided
  }

  pure val Correct: Set[Proc] = Set("p1", "p2", "p3")
  pure val Faulty: Set[Proc] = Set("f")
  pure val Procs: Set[Proc] = Correct.union(Faulty)
  pure val Values: Set[str] = Set("A", "B")
  pure val NIL = "nil"
  pure val NONE = "none"
  pure val MAX_ROUND = 2
  pure val Rounds: Set[int] = 0.to(MAX_ROUND)
  /// More than 2/3 of 4 equal stakes.
  pure val QUORUM = 3
  /// More than 1/3 (at least one correct validator).
  pure val ONE_THIRD_PLUS = 2

  var proposer: int -> Proc
  var ps: Proc -> PState
  var sent: Msgs
  var rcvd: Proc -> Msgs

  pure val EMPTY: Msgs = { proposals: Set(), prevotes: Set(), precommits: Set() }

  /// Distinct validators with a vote for `v` in round `r` (engine `has_quorum`).
  pure def tally(votes: Set[Vote], r: int, v: str): int =
    votes.filter(m => m.round == r and m.value == v).map(m => m.src).size()

  pure def hasQuorum(votes: Set[Vote], r: int, v: str): bool = tally(votes, r, v) >= QUORUM

  // ------------------------------------------------------------------------
  // Initial state
  // ------------------------------------------------------------------------

  /// Start with a given proposer schedule.
  action initWith(schedule: int -> Proc): bool = all {
    proposer' = schedule,
    ps' = Correct.mapBy(_ => {
      round: 0, step: "propose", lockedValue: NONE, lockedRound: -1,
      validValue: NONE, validRound: -1, polkaRound: -1, decision: NONE,
    }),
    sent' = EMPTY,
    rcvd' = Correct.mapBy(_ => EMPTY),
  }

  /// Any proposer schedule (Byzantine or correct proposers, repeats).
  action init = {
    nondet schedule = Rounds.setOfMaps(Procs).oneOf()
    initWith(schedule)
  }

  // ------------------------------------------------------------------------
  // Helpers for a correct validator's actions
  // ------------------------------------------------------------------------

  /// Broadcast a vote: it is sent, and counted by its sender at once
  /// (the engine's `add_vote` on its own vote).
  action castPrevote(p: Proc, st: PState, v: str): bool = {
    val vote = { src: p, round: st.round, value: v }
    all {
      ps' = ps.set(p, { ...st, step: "prevote" }),
      sent' = { ...sent, prevotes: sent.prevotes.union(Set(vote)) },
      rcvd' = rcvd.setBy(p, r => { ...r, prevotes: r.prevotes.union(Set(vote)) }),
      proposer' = proposer,
    }
  }

  action castPrecommit(p: Proc, st: PState, v: str): bool = {
    val vote = { src: p, round: st.round, value: v }
    all {
      ps' = ps.set(p, st),
      sent' = { ...sent, precommits: sent.precommits.union(Set(vote)) },
      rcvd' = rcvd.setBy(p, r => { ...r, precommits: r.precommits.union(Set(vote)) }),
      proposer' = proposer,
    }
  }

  action keepAllBut_ps(p: Proc, st: PState): bool = all {
    ps' = ps.set(p, st),
    sent' = sent, rcvd' = rcvd, proposer' = proposer,
  }

  /// The engine holds a block if any authentic proposal of the height
  /// carried it (`proposals_by_hash`).
  def holds(p: Proc, v: str): bool = rcvd.get(p).proposals.exists(m => m.value == v)

  // ------------------------------------------------------------------------
  // Correct validators
  // ------------------------------------------------------------------------

  /// Lines 14-19: the round's proposer re-proposes its valid value with
  /// its round, or proposes `fresh`. Only in the propose step (the signing
  /// watermark puts the proposal before its prevote).
  action propose(p: Proc, fresh: str): bool = {
    val st = ps.get(p)
    val m = if (st.validRound >= 0)
        { src: p, round: st.round, value: st.validValue, validRound: st.validRound }
      else
        { src: p, round: st.round, value: fresh, validRound: -1 }
    all {
      st.step == "propose",
      proposer.get(st.round) == p,
      not(sent.proposals.exists(q => q.src == p and q.round == st.round)),
      sent' = { ...sent, proposals: sent.proposals.union(Set(m)) },
      rcvd' = rcvd.setBy(p, r => { ...r, proposals: r.proposals.union(Set(m)) }),
      ps' = ps,
      proposer' = proposer,
    }
  }

  /// Lines 22 and 28: prevote on proposal `m` of the current round.
  action prevoteOnProposal(p: Proc, m: Proposal): bool = {
    val st = ps.get(p)
    all {
      st.step == "propose",
      rcvd.get(p).proposals.contains(m),
      m.round == st.round,
      m.src == proposer.get(st.round),
      if (m.validRound < 0) {
        // Line 22: a fresh value; refuse it only if locked on another.
        val ok = IGNORE_LOCKS or st.lockedRound < 0 or st.lockedValue == m.value
        castPrevote(p, st, if (ok) m.value else NIL)
      } else all {
        // Line 28: a re-proposal waits for its proof of lock in validRound.
        m.validRound < st.round,
        hasQuorum(rcvd.get(p).prevotes, m.validRound, m.value),
        val ok = IGNORE_LOCKS or st.lockedRound <= m.validRound or st.lockedValue == m.value
        castPrevote(p, st, if (ok) m.value else NIL),
      },
    }
  }

  /// Line 57: no usable proposal in time.
  action timeoutPropose(p: Proc): bool = {
    val st = ps.get(p)
    all { st.step == "propose", castPrevote(p, st, NIL) }
  }

  /// Line 36: +2/3 prevotes for `v` (a value we hold) in our round, for the
  /// first time. In the prevote step: lock and precommit it. In a later
  /// step: only update the valid value.
  action lockOnPolka(p: Proc, v: str): bool = {
    val st = ps.get(p)
    all {
      st.step == "prevote" or st.step == "precommit",
      st.polkaRound != st.round,
      Values.contains(v),
      hasQuorum(rcvd.get(p).prevotes, st.round, v),
      holds(p, v),
      if (st.step == "prevote")
        castPrecommit(p, { ...st,
          step: "precommit", polkaRound: st.round,
          lockedValue: v, lockedRound: st.round,
          validValue: v, validRound: st.round,
        }, v)
      else
        keepAllBut_ps(p, { ...st, polkaRound: st.round, validValue: v, validRound: st.round }),
    }
  }

  /// Line 44: +2/3 prevotes for nil.
  action precommitNil(p: Proc): bool = {
    val st = ps.get(p)
    all {
      st.step == "prevote",
      hasQuorum(rcvd.get(p).prevotes, st.round, NIL),
      castPrecommit(p, { ...st, step: "precommit" }, NIL),
    }
  }

  /// Line 61: prevote timeout.
  action timeoutPrevote(p: Proc): bool = {
    val st = ps.get(p)
    all { st.step == "prevote", castPrecommit(p, { ...st, step: "precommit" }, NIL) }
  }

  /// Line 65: precommit timeout moves to the next round.
  action timeoutPrecommit(p: Proc): bool = {
    val st = ps.get(p)
    all {
      st.step == "precommit",
      st.round < MAX_ROUND,
      keepAllBut_ps(p, { ...st, round: st.round + 1, step: "propose" }),
    }
  }

  /// Line 55: votes from more than 1/3 of the stake in later round `r`.
  action roundSkip(p: Proc, r: int): bool = {
    val st = ps.get(p)
    val votes = rcvd.get(p).prevotes.union(rcvd.get(p).precommits)
    all {
      st.step != "decided",
      r > st.round,
      r <= MAX_ROUND,
      votes.filter(m => m.round == r).map(m => m.src).size() >= ONE_THIRD_PLUS,
      keepAllBut_ps(p, { ...st, round: r, step: "propose" }),
    }
  }

  /// Line 49: +2/3 precommits for a held value `v` in any round `r`.
  action decide(p: Proc, r: int, v: str): bool = {
    val st = ps.get(p)
    all {
      st.step != "decided",
      Values.contains(v),
      hasQuorum(rcvd.get(p).precommits, r, v),
      holds(p, v),
      keepAllBut_ps(p, { ...st, step: "decided", decision: v }),
    }
  }

  // ------------------------------------------------------------------------
  // Network and the Byzantine validator
  // ------------------------------------------------------------------------

  action deliverProposal(p: Proc, m: Proposal): bool = all {
    sent.proposals.contains(m),
    not(rcvd.get(p).proposals.contains(m)),
    rcvd' = rcvd.setBy(p, r => { ...r, proposals: r.proposals.union(Set(m)) }),
    sent' = sent, ps' = ps, proposer' = proposer,
  }

  action deliverPrevote(p: Proc, m: Vote): bool = all {
    sent.prevotes.contains(m),
    not(rcvd.get(p).prevotes.contains(m)),
    rcvd' = rcvd.setBy(p, r => { ...r, prevotes: r.prevotes.union(Set(m)) }),
    sent' = sent, ps' = ps, proposer' = proposer,
  }

  action deliverPrecommit(p: Proc, m: Vote): bool = all {
    sent.precommits.contains(m),
    not(rcvd.get(p).precommits.contains(m)),
    rcvd' = rcvd.setBy(p, r => { ...r, precommits: r.precommits.union(Set(m)) }),
    sent' = sent, ps' = ps, proposer' = proposer,
  }

  /// Deliver everything sent so far to one correct validator (keeps traces
  /// short; the single-message deliveries cover partial delivery).
  action deliverAll(p: Proc): bool = all {
    rcvd.get(p) != sent,
    rcvd' = rcvd.set(p, sent),
    sent' = sent, ps' = ps, proposer' = proposer,
  }

  /// The Byzantine validator signs anything: votes for any round and value
  /// (equivocating freely), and proposals in rounds where it proposes.
  action byzPrevote(f: Proc, r: int, v: str): bool = all {
    Faulty.contains(f),
    sent' = { ...sent, prevotes: sent.prevotes.union(Set({ src: f, round: r, value: v })) },
    ps' = ps, rcvd' = rcvd, proposer' = proposer,
  }

  action byzPrecommit(f: Proc, r: int, v: str): bool = all {
    Faulty.contains(f),
    sent' = { ...sent, precommits: sent.precommits.union(Set({ src: f, round: r, value: v })) },
    ps' = ps, rcvd' = rcvd, proposer' = proposer,
  }

  action byzPropose(f: Proc, r: int, value: str, vr: int): bool = all {
    Faulty.contains(f),
    proposer.get(r) == f,
    vr < r,
    sent' = { ...sent, proposals: sent.proposals.union(Set({ src: f, round: r, value: value, validRound: vr })) },
    ps' = ps, rcvd' = rcvd, proposer' = proposer,
  }

  action step = {
    nondet p = Correct.oneOf()
    nondet f = Faulty.oneOf()
    nondet r = Rounds.oneOf()
    nondet v = Values.oneOf()
    nondet vote = Values.union(Set(NIL)).oneOf()
    nondet vr = (-1).to(MAX_ROUND).oneOf()
    any {
      byzPrevote(f, r, vote),
      byzPrecommit(f, r, vote),
      byzPropose(f, r, v, vr),
      deliverAll(p),
      all { sent.proposals != Set(), nondet m = sent.proposals.oneOf() deliverProposal(p, m) },
      all { sent.prevotes != Set(), nondet m = sent.prevotes.oneOf() deliverPrevote(p, m) },
      all { sent.precommits != Set(), nondet m = sent.precommits.oneOf() deliverPrecommit(p, m) },
      propose(p, v),
      // Parameters are drawn from the values that enable each rule, so
      // random runs reach locks and decisions often.
      val current = rcvd.get(p).proposals.filter(m =>
        m.round == ps.get(p).round and m.src == proposer.get(m.round))
      all { current != Set(), nondet m = current.oneOf() prevoteOnProposal(p, m) },
      timeoutPropose(p),
      val polkas = Values.filter(x =>
        hasQuorum(rcvd.get(p).prevotes, ps.get(p).round, x) and holds(p, x))
      all { polkas != Set(), nondet x = polkas.oneOf() lockOnPolka(p, x) },
      precommitNil(p),
      timeoutPrevote(p),
      timeoutPrecommit(p),
      val votes = rcvd.get(p).prevotes.union(rcvd.get(p).precommits)
      val later = Rounds.filter(x => x > ps.get(p).round
        and votes.filter(m => m.round == x).map(m => m.src).size() >= ONE_THIRD_PLUS)
      all { later != Set(), nondet x = later.oneOf() roundSkip(p, x) },
      val commits = tuples(Rounds, Values).filter(((x, y)) =>
        hasQuorum(rcvd.get(p).precommits, x, y) and holds(p, y))
      all { commits != Set(), nondet c = commits.oneOf() decide(p, c._1, c._2) },
    }
  }

  // ------------------------------------------------------------------------
  // The classic lock attack, scripted (see the `safe` and `mutant` tests)
  // ------------------------------------------------------------------------

  pure val ATTACK_SCHEDULE: int -> Proc = Map(0 -> "p1", 1 -> "f", 2 -> "p3")
  pure val PROPOSAL_A0: Proposal = { src: "p1", round: 0, value: "A", validRound: -1 }
  pure val PROPOSAL_B1: Proposal = { src: "f", round: 1, value: "B", validRound: -1 }

  /// Round 0: p1 proposes A; p1, p2 and f prevote and precommit A; p1
  /// decides A. p3 saw nothing and times out. Round 1: the Byzantine
  /// proposer offers a fresh B to p2 (locked on A) and p3.
  run lockAttackSetup =
    initWith(ATTACK_SCHEDULE)
      .then(propose("p1", "A"))
      .then(deliverAll("p2"))
      .then(prevoteOnProposal("p1", PROPOSAL_A0))
      .then(prevoteOnProposal("p2", PROPOSAL_A0))
      .then(byzPrevote("f", 0, "A"))
      .then(byzPrecommit("f", 0, "A"))
      .then(deliverAll("p1"))
      .then(deliverAll("p2"))
      .then(lockOnPolka("p1", "A"))
      .then(lockOnPolka("p2", "A"))
      .then(deliverAll("p1"))
      .then(decide("p1", 0, "A"))
      .then(timeoutPropose("p3"))
      .then(timeoutPrevote("p3"))
      .then(timeoutPrecommit("p3"))
      .then(timeoutPrecommit("p2"))
      .then(byzPropose("f", 1, "B", -1))
      .then(deliverAll("p2"))
      .then(deliverAll("p3"))
      .then(prevoteOnProposal("p2", PROPOSAL_B1))
      .then(prevoteOnProposal("p3", PROPOSAL_B1))
      .then(byzPrevote("f", 1, "B"))
      .then(byzPrecommit("f", 1, "B"))

  // ------------------------------------------------------------------------
  // Properties
  // ------------------------------------------------------------------------

  /// No two correct validators decide different values.
  val agreement: bool = tuples(Correct, Correct).forall(((p, q)) =>
    val a = ps.get(p).decision
    val b = ps.get(q).decision
    a == NONE or b == NONE or a == b
  )

  /// A correct validator never signs two different votes for one round and
  /// step (what the signing watermark guarantees).
  val noEquivocation: bool = Correct.forall(p =>
    Rounds.forall(r =>
      sent.prevotes.filter(m => m.src == p and m.round == r).size() <= 1
      and sent.precommits.filter(m => m.src == p and m.round == r).size() <= 1
    )
  )

  /// A decided value was proposed by some proposer.
  val validity: bool = Correct.forall(p =>
    ps.get(p).decision == NONE or sent.proposals.exists(m => m.value == ps.get(p).decision)
  )

  val safety: bool = agreement and noEquivocation and validity

  /// Witness (expected to be violated): some correct validator decides.
  /// Shows the model reaches decisions at all.
  val noDecision: bool = Correct.forall(p => ps.get(p).decision == NONE)
}

module safe {
  import nebula_bft(IGNORE_LOCKS = false).*

  /// The lock holds: p2 prevotes nil for B, so B never gets a polka and p3
  /// can never decide it.
  run lockStopsTheAttackTest =
    lockAttackSetup
      .then(deliverAll("p3"))
      .expect(sent.prevotes.contains({ src: "p2", round: 1, value: NIL }))
      .expect(not(hasQuorum(rcvd.get("p3").prevotes, 1, "B")))
      .expect(agreement)
}

module mutant {
  import nebula_bft(IGNORE_LOCKS = true).*

  /// Without the lock check, p2 prevotes B, B gets a polka in round 1 and
  /// p3 decides B after p1 decided A: the model catches the violation.
  run attackBreaksAgreementTest =
    lockAttackSetup
      .then(deliverAll("p3"))
      .then(lockOnPolka("p3", "B"))
      .then(deliverAll("p2"))
      .then(lockOnPolka("p2", "B"))
      .then(deliverAll("p3"))
      .then(decide("p3", 1, "B"))
      .expect(not(agreement))
}
