# Formal model of the BFT engine

`nebula_bft.qnt` is a [Quint](https://github.com/informalsystems/quint) model of one height of the consensus engine in `consensus/src/bft.rs`. Each rule mirrors an engine function, and the comments map each one to its line in Algorithm 1 of Buchman, Kwon and Milosevic, *The latest gossip on BFT consensus* (2018).

## What is modelled

- **Validators:** 4 with equal stake; 3 correct (`p1`–`p3`) and 1 Byzantine (`f`).
- **Values and rounds:** blocks `A` and `B`, rounds 0–2.
- **Byzantine behaviour:** `f` signs any vote for any round and value, including two different votes for the same round and step. In rounds it proposes, it sends any number of different proposals, with any `validRound`.
- **Proposer schedule:** chosen arbitrarily at the start, so Byzantine proposers, correct proposers and repeated proposers are all explored.
- **Network:** delivers any message to any validator, in any order, late or never. Timeouts fire at any point in their step, so the model is fully asynchronous; safety must hold anyway.
- **Vote counting:** a quorum is more than 2/3 of the stake, and each validator counts once per value, exactly as `has_quorum` does. That means a double-signer counts in both tallies.

## Properties

| Name | Meaning |
|---|---|
| `agreement` | No two correct validators decide different values |
| `noEquivocation` | A correct validator signs at most one prevote and one precommit per round |
| `validity` | A decided value was proposed |
| `safety` | All three together |
| `noDecision` | A witness, expected to be violated: shows decisions are reachable |

## Checks

From this directory, with Quint 0.35 (`npm i @informalsystems/quint`), which needs **Node ≥ 22**:

```bash
# Scripted lock attack: passes with the engine's rules...
quint test nebula_bft.qnt --main=safe
# ...and the same attack breaks agreement once the lock check is removed
quint test nebula_bft.qnt --main=mutant

# Random simulation of the full model
quint run nebula_bft.qnt --main=safe --invariant=safety --max-samples=100000 --max-steps=40
quint run nebula_bft.qnt --main=safe --invariant=noDecision --max-steps=40   # must find a decision

# Bounded model checking (Apalache, needs Java 17+)
quint verify nebula_bft.qnt --main=safe --invariant=safety --max-steps=10
```

The `mutant` module is the model with `IGNORE_LOCKS = true`. It exists to show the model can catch a real safety bug, not just pass.

## Results (December 2026)

| Check | Result |
|---|---|
| `quint test --main=safe` (scripted lock attack) | passes: the locked validator prevotes nil, B never reaches a quorum |
| `quint test --main=mutant` (same attack, no locks) | agreement violated, as expected |
| `quint run --main=safe --invariant=safety`, 300,000 runs of 50 steps | no violation |
| `quint run --main=mutant --invariant=agreement`, 300,000 runs of 50 steps | **no violation found either** |

**How to read this:**
- Random simulation does not find the mutant's bug: the attack needs a specific schedule of about 30 steps.
- So "no violation" from random runs is weak evidence. The scripted attack tests are the meaningful checks.
- Exhaustive bounded checking (`quint verify` with Apalache) at the depth the attack needs is still to be done. It is the next step, and may need a machine with more memory or a smaller model, for example 2 rounds.

## Not modelled

- **Several heights, and validator-set changes between heights.**
- **Liveness.** Timeouts here can fire at any time; the engine's real timeouts and round skipping are what give liveness under partial synchrony.
- **Unequal stake.** The quorum rules are the same with stake weights; the engine computes them with `is_quorum`.
- **Proposals for blocks a validator never received.** In the model, holding a block means having received a proposal for it, the same as `proposals_by_hash` in the engine.
