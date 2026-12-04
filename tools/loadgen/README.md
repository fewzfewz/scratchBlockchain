# loadgen: measured throughput and latency

`loadgen` sends signed native transfers at a target rate and reports what the chain actually included.

What it does:
- funds `--accounts` fresh keys from a funded account (`--funder-key`);
- spreads submissions over one or more RPC endpoints;
- follows the chain block by block.

What it reports:
- **throughput:** included transactions over the blocks that carried them;
- **latency:** from submission until the block is visible over RPC;
- **block intervals and fill;**
- **rejections**, grouped by reason.

```bash
cargo build --release -p loadgen
LOADGEN_FUNDER_KEY=<64-hex seed of a funded account> target/release/loadgen \
  --rpc http://127.0.0.1:39712,http://127.0.0.1:39722 \
  --accounts 600 --tps 400 --duration 45 --settle 30 [--json]
```

Each node's `api.rate_limit` (requests per minute per IP) must allow the rate, or submissions get HTTP 429. Use `--seed` to pick a different set of sending accounts. Re-using a seed re-uses already funded accounts.

## Results (December 2026)

**Setup:**
- 4 validators on one machine (localhost, release build);
- devnet genesis, 30M block gas limit (1,428 transfers per block at 21,000 gas each);
- 600 sending accounts, 4 RPC endpoints.

**With the 3 s block time** (`consensus.block_time_ms = 3000`, enforced since this change):

| Offered | Included | p50 latency | p95 latency | Mean block interval | Txs/block (mean / max) | Notes |
|---|---|---|---|---|---|---|
| 200 tx/s | 206 tx/s | 2.7 s | 4.3 s | 3.64 s | 692 / 802 | everything included |
| 400 tx/s | 377 tx/s | 3.6 s | 5.3 s | 3.68 s | 1,286 / 1,428 | at the gas limit |
| 600 tx/s | 380 tx/s | 14.1 s | 23.0 s | 3.66 s | 1,314 / 1,428 | saturated; 1,004 refused by the full mempool |

**Sustained capacity is about 380 transfers/s.** That is the gas limit (1,428 per block) divided by the real block interval (~3.65 s: the 3 s block time plus about 0.65 s to propose, vote and execute).

Under overload:
- every block still committed in round 0;
- the mempool pushed back with clear errors ("priority fee must exceed …") rather than the chain stalling.

**Before the block time was enforced** (`block_time_ms` was ignored and blocks came as fast as consensus finished):

| Offered | Included | p50 latency | p95 latency | Mean block interval |
|---|---|---|---|---|
| 100 tx/s | 98 tx/s | 0.6 s | 1.0 s | 0.30 s |
| 400 tx/s | 399 tx/s | 0.3 s | 1.4 s | 0.22 s |
| 1000 tx/s | 726 tx/s | 1.3 s | 12.2 s | 0.57 s (max 8.3 s, rounds timing out) |

So consensus and execution alone handle about 700 transfers/s on one machine.

**Limits of these numbers:**
- localhost has no network latency and one CPU is shared by all four nodes;
- on Render, or across regions, expect a longer interval and less headroom;
- run `loadgen` against the public testnet before quoting a figure.

## Tuning

| To get | Change | Effect |
|---|---|---|
| more throughput | `security.max_gas_per_block` 30M → 60M | ~760 tx/s ceiling at 3 s blocks; blocks of ~1 MB need validators with the bandwidth to receive and check them within the 3 s prevote timeout |
| lower latency | `consensus.block_time_ms` 3000 → 1000 | ~3× throughput ceiling and ~1 s blocks; also shortens every block-counted period (unbonding, epochs, governance voting, upgrade delay), which are calibrated for 3 s and would need scaling |

The defaults (3 s, 30M) are a conservative launch setting.
