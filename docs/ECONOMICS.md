# Token economics: issuance and staking rewards

Code: `node/src/economics.rs`. Values below are for the code as of December 2026. Changing any of them changes the state transition: that takes a runtime upgrade, or a new genesis.

## Supply

```
supply = genesis balances + genesis stakes + seed treasury
       + issued (block provisions)
       - burned (base fees, net of the treasury's 10%)
       + bridged in and not yet bridged out
       - slashed stake
```

These are the only ways tokens are created or destroyed. The running totals live in the state trie under `economics/state`, and are served at `GET /staking` → `economics`.

## Inflation: targets a staked share (Cosmos SDK `x/mint` model)

| Parameter | Value |
|---|---|
| Inflation at genesis | 13% a year |
| Minimum / maximum | 7% / 20% |
| Goal: share of supply staked | 67% |
| Fastest change | 13 percentage points a year |
| Blocks per year | 10,512,000 (3 s blocks) |

Every block:

```
bonded_ratio = stake of the validator set / supply
inflation   += (1 - bonded_ratio / 0.67) * 0.13 / blocks_per_year   (clamped to 7%..20%)
provision    = supply * inflation / blocks_per_year
```

In plain terms:
- While less than 67% of the supply is staked, inflation rises toward 20%, so staking pays more and more holders stake.
- Above 67% it falls toward 7%.
- All arithmetic is integer (1e18 fixed point), so every node computes the same amount.

The real block interval is about 3.2–3.7 s (the 3 s block time plus consensus), so actual issuance runs roughly 10–20% below the nominal rate. Cosmos chains have the same gap between their `blocks_per_year` parameter and real block times.

## Who receives it

1. **Validators that signed the previous block.** The provision is split among the validators whose precommits are in this block's last commit, weighted by stake. An offline validator earns nothing.

   Block 1 has no last commit, so every validator earns there.
2. **Commission.** Each validator keeps `commission_rate`% of its share.
3. **Own stake and delegators.** The rest is split pro rata between the validator's own stake and its delegations:
   - The own-stake part and the commission are credited to the validator's account at once.
   - The delegators' part is added to the validator's `reward_index`, which is the reward per staked wei, scaled by 1e18.

     Each delegation remembers the index at which it was made or last paid. It is owed `amount × (index now − its index)`, paid out when:
     - the delegator sends `{"action":"claim_rewards"}` (SDK: `wallet.claimRewards()`);
     - or the delegator undelegates from that validator (paid automatically).

     A block therefore costs O(validators), however many delegations there are. Unclaimed rewards are shown at `GET /delegations/{address}` → `pending_rewards`.

Transaction tips still go to the block's proposer, and base fees are burned (with 10% to the treasury).

## Example (devnet genesis)

- **Starting point:** supply ≈ 1.003 billion NBL, staked 3.4 million (0.34%).
- **Inflation:** starts at 13% and climbs toward 20% while so little is staked.
- **Issuance:** about 130 million NBL a year at first, roughly 12.4 NBL per block, all paid to the 3.4 million staked. That is a very high yield, which is the point: it pulls stake in until the ratio approaches 67%.
- **Before mainnet:** a mainnet genesis should start with a realistic staked share.

## Known limits

- **Censorship by the proposer:** the proposer picks which precommits go in the last commit, so it can leave a validator's signature out and deny it that block's reward. This is the same in CometBFT. It cannot drop enough signatures to fall under quorum.
- **Slashing:** it burns the validator's own stake only; delegations are not slashed.
- **Commission changes:** commission is set at registration, and there is no transaction yet to change it.
