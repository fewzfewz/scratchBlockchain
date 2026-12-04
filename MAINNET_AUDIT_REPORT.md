# Nebula — Pre-Mainnet Protocol & Security Audit

## Context

You asked for a hostile, mainnet-grade review. Your template's placeholders were empty, so I worked out the real architecture by reading the code (about 30k lines of Rust plus `Bridge.sol`) on branch `feat/production-readiness`:

| Layer | What the code actually is |
|---|---|
| Language | Rust (tokio, libp2p, revm 3.5, wasmtime 21, RocksDB) |
| Execution | Native Ed25519 transfers + revm EVM + wasmtime WASM, all in one flat state |
| Consensus | Custom Tendermint-style BFT (`consensus/src/bft.rs`), stake-weighted proposer |
| DA | **None.** Every node stores every block. The `da` crate is not used by `node`; its "KZG" is a SHA-256 Merkle root |
| Settlement | **None.** A sovereign L1 plus a multisig lock/mint bridge to Ethereum |
| Proofs | **None.** `ZkProver::prove(data) = sha256(data)`. The `rollup` crate is not in the workspace |
| Target TPS/latency | Not stated. Timeouts are 3s propose / 3s prevote / 2s precommit |

So this is a **monolithic BFT L1**, not a modular chain. Dimension 1 of your brief (DA stalls, fraud/validity proofs) mostly doesn't apply yet. The real risk is in execution economics, consensus edge cases, P2P, and the bridge.

Several parts are already solid and should not be broken: atomic block staging (`storage/src/staged.rs`), the domain-separated extrinsics root, commit-certificate verification on sync, the persisted signing watermark written before each broadcast, and the deny-`unwrap` lint.

---

## 1. Executive Summary

**Verdict: NOT READY.** This is devnet quality. Several bugs let anyone halt the chain for free or replay transactions across networks.

**Top 3 risks**
1. **Free chain halt and spam (C2, C3).** One transaction with an oversized `gas_limit` stops every block from including transactions. Separately, the mempool never checks balance, and governance, WASM and failed transactions pay no fees.
2. **Chain identity collapse (C1, H5).** Every network silently runs as `chain_id = 1`. Transactions, bridge attestations and EVM `CHAINID` can be replayed across testnet, mainnet and even Ethereum mainnet. Votes have no chain binding, so honest validators who reuse keys can be slashed.
3. **Bridge custody is centralized (H9).** One Ethereum owner key can take all locked funds. The Nebula→ETH path is an admin-token queue held in node memory.

---

## 2. Critical & High-Severity Issues

### C1 — Every network has chain_id 1 · `node/src/main.rs:473`
`config.network.chain_id.parse().unwrap_or(1)`. All configs use `"modular-testnet-1"`, which does not parse as a number, so the result is always 1. Mainnet would be 1 too.
- **Exploit:** a transaction signed on testnet or devnet is valid on mainnet (same keys, same nonces). Bridge attestations (`attestation_message(chain_id, …)`) are bound to 1 as well. revm's `env.cfg.chain_id` is never set either, so `CHAINID` returns 1, which is Ethereum mainnet's ID. EIP-712 permits and meta-transactions signed for Ethereum contracts can be replayed against Nebula contracts deployed at the same address.
- **Fix:** add a required numeric `chain_id: u64` to genesis and fail startup if it is missing or invalid. Persist it and check it on boot (`ChainStore::set_chain_id` already exists). Set `evm.env.cfg.chain_id`. Bind both the genesis hash and chain_id into the TX, HEADER, VOTE and PROPOSAL domains.

### C2 — One free transaction halts block production · `node/src/block_producer.rs:657`
The block-building loop hits `break` on the first transaction whose `gas_limit` exceeds the remaining block gas. Neither the mempool (`mempool/src/lib.rs:190`) nor gossip validation (`network/src/validate.rs:14`) caps `gas_limit`.
- **Exploit:** submit one transaction with `gas_limit = 30_000_001` and the highest priority fee. It is always first in line and is never included, so it never pays. Every block from then on is empty: chain liveness is lost at zero cost. `total_gas_used + tx.gas_limit` is also unchecked u64 addition. With `gas_limit ≈ u64::MAX` it wraps in release builds, and the proposer then builds blocks that `validate_block` rejects.
- **Fix:** reject `gas_limit > max_gas_per_block` (and below intrinsic gas) at RPC, mempool and gossip. Change `break` to `continue`, and use `checked_add`.

### C3 — Spam that costs nothing
- `mempool::add_transaction` never checks the sender's balance or on-chain nonce. With fresh keypairs × 100 txs each you can fill the 10k pool and evict honest transactions using a declared fee that is never paid.
- Governance, staking, bridge-mint, `WASM:` and `WASMDEPLOY:` transactions only consume a nonce (`block_producer.rs:387-395`). They pay no fee. `WASMDEPLOY` stores a module of up to about 900 KB in state permanently, for free. That is a state-bloat attack.
- A transaction that fails (bad nonce or insufficient balance) is charged nothing and its nonce is not consumed. Its signature stays valid forever, so anyone can rebroadcast it later once the account is funded. That is a delayed replay.
- **Fix:** at admission, require `balance ≥ value + gas_limit·max_fee` and `nonce ≥ state_nonce` (cap how far ahead a nonce can be). Charge intrinsic gas plus per-byte calldata gas for **every** included transaction. Once a transaction is included, always bump its nonce and charge its fee, even if it fails (Ethereum semantics).

### C4 — The EVM block environment is never set · `execution/src/evm.rs:400-425`
`execute_transaction` builds `EVM::new()` and sets only `env.tx`. So `block.number = 0`, `timestamp = 1`, `coinbase = 0x0`, `basefee = 0`, block gas limit = MAX, and the spec is revm's default (unpinned). Headers have no timestamp field at all.
- **Impact:** `sdk/javascript/contracts/DAO.sol` can never execute a proposal because `block.number > endBlock` is never true. Every deadline, timelock or TWAP contract breaks. EVM fees go to address 0x0. Bumping the revm version silently changes the opcode set, which means a consensus fork.
- **Fix:** add `timestamp` to `Header`, validated as monotonic and within a drift bound of the median of last-commit times, CometBFT-style. Set `env.block.{number, timestamp, coinbase = proposer address, basefee, gas_limit}` and pin `SpecId` explicitly, gated by fork height.

### H1 — Duplicate or replayed transactions overwrite receipts · `block_producer.rs:491`
Receipts are keyed only by the transaction hash. `validate_block` does not reject duplicate hashes within a block or hashes already included in earlier blocks.
- **Exploit:** a malicious proposer re-includes an already-executed transaction. It fails with a nonce error, and its failed receipt overwrites the original success receipt. That breaks exchanges and the bridge's `verify_nebula_lock_tx`, which reads receipt status.
- **Fix:** reject blocks that contain duplicate hashes. Keep a consensus index `tx_hash → (height, idx)` and reject hashes already included. Store receipts by `(height, idx)` with a hash pointer.

### H2 — WASM VM is a DoS and nondeterminism vector · `execution/src/lib.rs:64-126`
- There is no `ResourceLimiter`, so one call can grow linear memory to 4 GB and OOM every validator.
- The config is missing `cranelift_nan_canonicalization(true)` and leaves SIMD/relaxed-SIMD at defaults. NaN bit patterns can then differ between x86 and ARM validators, which splits consensus.
- Fuel is a fixed constant unrelated to `gas_limit` and is never charged. Each transaction builds a new `Engine` and Cranelift-compiles a module of up to 1 MB, and that compile time is uncharged.
- **Fix:** use a deterministic `Config` (NaN canonicalization on; SIMD, relaxed-SIMD and threads off), `StoreLimits` for memory and tables, fuel derived from `gas_limit`, a cached compiled module per code hash, a module size cap, and per-byte deploy gas. Alternatively, drop WASM before mainnet.

### H3 — Gossip amplification and weak P2P sybil resistance · `network/src/validate.rs:59`, `network/src/lib.rs:282-347`
- `consensus_message` accepts **any** vote with a valid signature, even from a key outside the validator set. Such votes are relayed across the whole mesh and dropped only later at the node, costing an Ed25519 verify at every hop. Per-peer rate limits do nothing against sybils.
- Gossipsub runs without peer scoring. The libp2p identity is regenerated on every start, so bootstrap `/p2p/<id>` addresses break and bans don't persist. Kademlia uses defaults. There are no per-IP or subnet caps.
- **Fix:** give the gossip validator a snapshot of the validator set and `Reject` non-validator votes and proposals from non-proposers. Enable `peer_score_params` with topic scores. Persist the node key. Add per-IP and subnet connection limits. Document a sentry-node topology for validators.

**H3 status (done; tests pass):**
- Done:
  - The libp2p key is persisted at `<data_dir>/node_key` (0600). A corrupt file is a startup error.
  - Gossipsub peer scoring is on: each invalid message costs -50·n², positive credit is capped at 50, and more than 4 peers behind one IP are penalized. The node's reputation is fed in as the application score.
  - Gossip, publish and graylist thresholds are -20, -60 and -90.
  - Inbound connections are capped at 4 per IP and 16 per /24 (or /48). Loopback is exempt.
  - Banned peers are disconnected and refused on connect.
  - Kademlia uses its own protocol, `/nebula/kad/1.0.0`, not the public IPFS DHT.
  - Votes signed by keys outside the validator set were already rejected (Phase A).
- Done since: gossip relays a proposal only from the scheduled proposer of its (height, round), computed from the proposal's own parent and the stake table (`Ignore`, not `Reject`, so set-change races do not penalize relays). Consensus messages are rate-limited per validator key.
- Sentry-node guide: `docs/SENTRY_NODES.md` (the Render deployment already has this shape).

### H4 — Block sync is served on the consensus event loop · `node/src/main.rs:1553`
`handle_block_request` reads and JSON-decodes up to 16 MB of blocks synchronously inside the same `select!` loop that drives BFT timeouts. Inbound requests are not rate-limited. `start_height + limit - 1` underflows when `limit = 0`. A peer that spams requests makes the validator miss rounds.
- **Fix:** serve sync from a separate task using a read-only snapshot. Rate-limit per peer, clamp `limit` to `1..=SYNC_BATCH_SIZE`, and return the stored raw bytes without re-decoding.

**H4 status (done; tests pass):**
- Done:
  - Sync is served from a spawned task with a blocking read (Phase A), and `limit` is clamped.
  - Inbound block requests are rate-limited per peer (5/s, burst 10). Excess requests are dropped and lightly penalized.
  - At most 4 requests are served at once; the rest get an empty response.
- Still open: serving stored bytes without re-decoding (needs a wire-format change).

### H5 — Consensus signatures replay across networks · `common/src/consensus_types.rs:84,118`
`Vote::signing_bytes` and `Proposal::signing_bytes` include no chain_id or genesis hash. A testnet vote and a mainnet vote at the same (height, round, step) together form valid `DoubleSignEvidence`, so an honest validator who reuses a key gets slashed on mainnet. **Fix:** covered by C1's domain binding.

### H6 — BFT safety-state persistence can silently reset · `node/src/main.rs:188, 1875`
- If the state file exists but cannot be parsed, `load_bft_state` returns `None` and the signing watermark resets. That leads to double-signing after disk corruption or a format change.
- After the rename, the parent directory is not fsynced.
- On every vote, the code serializes and fsyncs the whole locked `Block` (up to 1 MB) with blocking `std::fs` inside the async runtime.
- **Fix:** refuse to start if the file is present but invalid. fsync the directory. Persist only `(h, r, step, lock_hash, lock_round)` and use `spawn_blocking`. Consider a remote signer with its own watermark.

### H7 — The lock/unlock rule deviates from Tendermint · `consensus/src/bft.rs:301-313, 268`
`Proposal` has no `valid_round` (POL round). A locked validator re-prevotes for a new value only if it already sees a polka in the *current* round. That is not Algorithm 1 of Buchman–Kwon–Milošević, lines 28–33. Liveness under a Byzantine proposer plus partial synchrony is therefore unproven.
Proposer equivocation (several signed proposals in one round) is not turned into evidence. `proposals_by_hash.len() >= 512 → clear()` lets an equivocating proposer evict the valid proposal.
- **Fix:** add `valid_round` to proposals and implement the paper's rules exactly. Model-check against Informal Systems' Quint/TLA+ Tendermint spec. Record proposal-equivocation evidence. Or replace the engine with CometBFT (ABCI++) or `malachite`.

### H8 — "Modular" components are stubs (`da/`, `zk/`, `rollup/`)
`KzgCommitment` is SHA-256 Merkle, `ZkProver::verify` compares SHA-256 hashes (anyone can forge it), and DA sampling is not connected. Anything that trusts `verify_state_transition` is trivially bypassed. **Fix:** remove these crates from the mainnet build or put them behind a feature flag, and stop advertising them. Integrating real DA is a separate project.

**H8 status (done):**
- The node binary does not link `da`, `zk` or `rollup`. The test `node/tests/no_placeholder_crates.rs` walks the `Cargo.lock` graph from `node` and fails if any of them appears.
- Each of those crates now opens with a NOT FOR PRODUCTION banner, and the frontend docs no longer claim pluggable data availability.

### H9 — Bridge trust model (`interop/contracts/Bridge.sol`, `node/src/bridge_mint.rs`, `node/src/rpc/bridge.rs`)
- **Owner can drain the bridge:** `addRelayer`/`updateRequiredSignatures` are `onlyOwner` with no timelock. One compromised owner key can add its own relayers and unlock everything.
- `MessageLib.hash` omits `address(this)`, so signatures replay across redeployments that share the same chain pair.
- Fee-on-transfer and rebasing ERC-20s make the bridge insolvent, because the contract credits `amount` rather than the balance delta.
- On the Nebula side, mints are deduplicated by ETH tx hash only. Two `TokensLocked` events in one ETH transaction mint once, and the second deposit is lost. The relayer set is fixed at genesis with no rotation, and there is no per-period mint cap.
- The Nebula→ETH unlock uses an admin-token queue held in node memory, not consensus. `req.eth_recipient` overrides the recipient (`rpc/bridge.rs:422`), and `req.eth_rpc_url` makes the node fetch a URL the caller chooses (admin-only SSRF).
- **Fix:** owner → Gnosis Safe plus a 48h timelock, with a separate pause guardian. Hash `address(this)` and `block.chainid`. Use balance-delta accounting. Dedupe by `(txHash, logIndex)` or `messageId`. Add rate limits and caps on both sides. Allow relayer rotation through governance. Make unlock a consensus-recorded burn whose recipient comes from the signed transaction, with relayer ECDSA attestations, mirroring the mint flow.

**H7 follow-up (found by the multi-node simulations once compiled):**
- **Proof of lock is re-sent.** Gossip delivers each message once, so after a partition, validators that missed a round's prevotes never accepted the re-proposal, while the locked validators accepted nothing else. The heights stalled for good. `re_propose` now also relays the prevotes for its `valid_round` (`BftEvent::RelayVote`, not persisted).
- **A double-signer's second vote now counts.** Only the first vote per validator was counted, so a Byzantine validator that showed different prevotes to different nodes could make a valid proof of lock impossible to verify. Each double-signer's second vote is now kept, one per (round, step, validator), and counts toward its own block's tally, as in Tendermint.

**H9 status (done; Hardhat and Rust tests pass):**
- `Bridge.sol`:
  - Relayer, threshold, token, guardian, limit-raise and ownership changes go through a 48h timelock: schedule the exact calldata, then call. The guardian can cancel a scheduled call, pause, and lower limits. Only the owner (meant to be a Safe) can unpause. `Ownable2Step`; renouncing ownership is disabled.
  - The unlock hash binds `address(this)`, `block.chainid` and a domain tag.
  - Unlocks are capped per token per 24h, and `totalLocked` underflow stops the contract paying out more than it holds.
  - Each relayer confirms independently on chain with `confirmUnlock`, which counts only current relayers. `unlockTokens` with signatures still works.
  - ERC-20 locks need an allowlisted token and are credited by balance delta. Plain ETH transfers to the contract are refused, and the threshold must be a majority.
- Nebula:
  - Mints are deduplicated by `(bridge, messageId)`, so several locks in one Ethereum transaction each mint once.
  - Attestations (`NEBULA_BRIDGE_MINT_V2`) bind the Ethereum chain id, the contract address and the messageId. Mints are refused until genesis or governance sets `eth_bridge`.
  - Mints are capped per window of blocks (`mint_limit`).
  - The relayer set is replaceable by a passed `parameter_change` proposal with key `bridge_config`.
- Nebula→ETH:
  - The in-memory admin queue, `/bridge/unlock`, `/bridge/pending_unlocks` and `/bridge/unlock/ack` are removed, along with `eth_recipient` and `eth_rpc_url` overrides.
  - A `bridge_burn` transaction burns `tx.value`, bounded by the bridged supply, and consensus records `(id, sender, eth_recipient, amount)`. The ETH relayer daemon confirms these records from `GET /bridge/burns`.
- Still open:
  - an external audit of `Bridge.sol`;
  - relayer liveness and lock/mint parity monitoring.

### H10 — Transfer `value` is `u64` · `common/src/types.rs:111`
With 18 decimals, the maximum transfer is about 18.44 tokens per transaction, while balances are `u128` and the block reward alone is 10 tokens. Changing it later changes the transaction hash format (a hard fork), so it has to be fixed **before genesis**. Use `u128`, or U256 to match EVM.

### H11 — Fee market and monetary accounting are broken
- `header.gas_used` is never set and `validate_block` doesn't check it. `calculate_next_base_fee` therefore always sees 0, and the base fee decays to a floor near 0 for good.
- `base_fee` is never enforced against `max_fee_per_gas`.
- Native transfers charge `gas_limit·max_fee` with no refund. EVM fees go to `0x0`.
- Rewards **mint** "20% of fees" to the proposer and 10% to the treasury from nothing. "Burn 50%" only writes a log line (`main.rs:1396`). Issuance is a fixed 10 tokens per block with no cap.
- The supply invariant is not maintained, and nothing tests it.
- **Fix:** set and validate `gas_used`. Use integer EIP-1559 math (replacing the f64 code in `execution/src/gas.rs:117`). Charge `gas_used·(base_fee + tip)`, burn the base fee, and move the tip to the proposer. Pay rewards out of collected fees plus a defined issuance schedule. Add a `total_supply` invariant check to every block in tests.

### H12 — No weak subjectivity or state sync
New nodes replay from genesis, and sync trusts whatever chain carries valid certificates from keys that may have unbonded long ago. That leaves room for long-range attacks. **Fix:** a trusted checkpoint `(height, hash)` in config, state-sync snapshots, and an unbonding period longer than the trusting period.

**H12 status (done; tests pass):**
- **Trusted checkpoints:** `network.trusted_checkpoints = [{ height, hash }]`, or the env var `NODE_NETWORK_TRUSTED_CHECKPOINTS="h:0xhash,…"`. A malformed value refuses to start.
- **Startup check:** if the stored block at a checkpoint height differs, the node refuses to start.
- **Sync checks:**
  - A peer serving a different block at a checkpoint height is disconnected.
  - If the trusted block doesn't extend the local chain, the local chain is a fork: the node stops with a fatal error (wipe and resync).
  - The node won't leave sync, and so won't vote, while below the highest checkpoint.
- **Unbonding period:** `UNBONDING_BLOCKS` went from 100 blocks (about 5 minutes) to 201,600 (7 days at 3 s), which is also the maximum evidence age. Checkpoints must be newer than this.
- **State sync (done; tested end to end):** a node with `state_sync.snapshot_interval` writes a snapshot every N blocks (flat state, reachable trie nodes, blocks H-1 and H, the certifying set) and serves it at `GET /snapshots`. A new node with `state_sync.enabled` and a trusted checkpoint T downloads the newest snapshot below T from untrusted servers (`node/src/state_sync.rs`). It checks every trie node's hash, the block link H-1 → H, that the certifying set matches H-1's `next_validators_hash` and signed H, and writes everything in one batch. Block H+1's header must then commit to the restored state root, otherwise the node stops with a "bad snapshot" error. Sync must still reach T's trusted hash before the node votes. Tested: restore at 710 and follow the chain; a snapshot with one changed state byte stops the node at block 821; no checkpoint means a refusal to start; restart after restore works. `nebula-rpc` serves snapshots every 1000 blocks.

---

## 3. Medium & Low

**Medium**
- `node/src/evm_store.rs:100-130`: `let _ =` swallows write errors. `U256 → u128` uses `unwrap_or(u128::MAX)`, which saturates silently instead of failing. Zero storage values are written rather than deleted, which bloats state. Store errors in a cell and fail the block.
- `main.rs:~1360-1400`: errors from governance, runtime upgrades and the treasury are only logged with `warn!`. A non-deterministic failure on one node shows up as a state-root mismatch at the next block. Fail closed.
- Runtime upgrades never change behaviour: `spec_version` is never read by execution. `load_or_init` re-seeds state if parsing fails, inside consensus. Build an upgrade plan modelled on Cosmos `x/upgrade`: halt at the planned height if the binary doesn't know the plan, and gate code by `height >= FORK_N`.
- Mempool: eviction drains and rebuilds the heap on every insert when full (CPU DoS). It dedupes by signature instead of hash, has no TTL, no replace-by-fee, and orders by declared tip rather than the effective tip.
- The proposer schedule is fully predictable (`hash(height‖round)`), so attackers can target upcoming proposers. Use sentries, or mix the last-commit hash into the seed.
- RocksDB `write_batch` uses default WriteOptions (no sync). `set_max_total_wal_size(max_db_size_mb)` is misconfigured. State is never pruned; only blocks and receipts are.
- Blocks and transactions use `serde_json` on the wire and on disk: 2–3× the size, slower to decode, and a canonicalization hazard. Switch to borsh or SSZ before genesis.
- `ed25519_dalek::verify` → use `verify_strict` for consensus (rejects small-order keys). `verify_batch` is a sequential loop despite its name.
- Metrics are gauges only. Add histograms for apply, validate and produce time, rounds per height, vote latency, and proposal rejections by reason. `validator_stake_total` is `u64` and truncates `u128` stake. There are no tracing spans or OpenTelemetry.
- `common/src/merkle.rs` has no leaf/node domain separation and duplicates the last leaf (the CVE-2012-2459 pattern). It isn't used for blocks today; delete it or fix it.
- Consensus messages are rate-limited per *relaying* peer, so honest relays get dropped under load. Rate-limit per validator key instead.

**Medium status, first batch (done; tests pass):**
- **EVM store:** read and write errors are recorded, and the block executor fails the block after any transaction that hit one. The staged writes are discarded, and the node halts on a certified block. Balances above `u128` are an error, no longer saturated. Zero storage slots are deleted. Tests: `zero_storage_is_deleted…` and `oversized_balance_is_an_error…`.
- **Governance, staking stats, runtime upgrades and treasury:** errors fail the block instead of being logged. Corrupt governance or runtime state is an error; it used to be silently reseeded.
- **Signatures:** `crypto::verify_signature`, which covers votes, proposals, certificates and evidence, plus the transaction and legacy consensus checks now use `verify_strict`. Test: `small_order_key_signatures_are_rejected`. `verify_batch` is documented as sequential.
- **Low:** removed 179 lines of commented-out code from `crypto.rs`.

**Medium status, storage (done; tests pass):**
- **Durable block writes:** RocksDB batches, which carry every block commit, are written with `sync=true`. The database also uses `atomic_flush` across column families and `paranoid_checks`. The WAL cap is a real 256 MB `max_wal_size_mb`; the old `max_db_size_mb` was being misused as the WAL size.
- **State pruning:** native state is flat (latest values only), and orphaned trie nodes are already garbage-collected after block pruning. Historical state is not kept, so there is nothing more to prune.
- **Data-directory compatibility** (`node/src/data_dir.rs`):
  - The chain database now lives in `{data_dir}/chaindb`.
  - `chain_manifest.json` records the storage format, chain ID and genesis hash. A mismatch, or the old layout, refuses to start.
  - With `NODE_STORAGE_RESET_ON_INCOMPATIBLE=true`, set on the Render devnet services only, the node instead deletes the chain data and BFT state and starts from the new genesis. Keys are kept.
  - The new CI job `storage-format.yml` fails if files that define the on-disk format change without a `STORAGE_FORMAT` bump.

**Medium status, mempool (done; tests pass):**
- **Indexes:** the pool is indexed by hash, by (sender, nonce), by priority and by age. Adding, evicting and expiring are O(log n); a full pool used to drain and rebuild the heap on every insert.
- **Duplicates:** detected by transaction hash, no longer by signature.
- **Replace-by-fee:** one transaction per (sender, nonce). A replacement must raise both the fee cap and the tip by at least 10%.
- **Full pool:** a new transaction must outbid the cheapest pooled one; it used to always evict, even for a cheaper newcomer. The evicted transaction takes its sender's later nonces with it.
- **Expiry:** transactions leave the pool after `tx_ttl`, 3h by default.
- **Block selection:** blocks take the highest effective tip at the block's base fee, `min(tip, max_fee − base_fee)`. A transaction that cannot pay the base fee stops that sender's queue.

**Medium status, runtime upgrades (done; tests pass):** this follows the Cosmos `x/upgrade` model (`node/src/runtime_upgrade.rs`).
- **Supported spec:** each binary declares `SUPPORTED_SPEC_VERSION`.
- **Activation delay:** a passed software upgrade activates `UPGRADE_DELAY_BLOCKS` (28,800, about 24h) after passing. It used to be 10 blocks.
- **Halting old binaries:** a binary below the chain's active spec stops in three places: at startup, before executing any block (which covers sync), and right after committing the activation block. Every old node therefore halts at the same height.
- **Early installs and warnings:** new binaries can be installed early, because rules are gated on the active spec in state. An upcoming upgrade that the binary can't run is logged on every block, and `/runtime/version` reports `binary_supported_spec_version`.
- **Test:** `old_binary_halts_after_activation_height`.

**Medium status, proposer schedule (done; tests pass):**
- **Seed:** `select_proposer` now hashes the chain tip, i.e. the proposed block's `parent_hash`, with height and round (domain `NEBULA_PROPOSER_V2`). The schedule is known only one block ahead; before, every future proposer was public forever.
- **Wiring:** the BFT engine tracks the tip. It advances on decide, and the node sets it at startup and after sync. Miss accounting (`record_turn`) uses the block's own `parent_hash`.
- **Tests:** the multi-node simulations pass, plus `schedule_depends_on_parent_hash`.
- **Superseded (STORAGE_FORMAT 6):** the VRF below was replaced by a SHA-256 hash-chain reveal, because ECVRF is elliptic-curve based. See [docs/POST_QUANTUM.md](docs/POST_QUANTUM.md).
- **VRF seed (done; STORAGE_FORMAT 4):** each header carries the proposer's ECVRF-EDWARDS25519-SHA512-TAI proof (RFC 9381, `common/src/vrf.rs`, on the validators' existing Ed25519 keys) over `seed_alpha(parent seed, slot)`, bound to the chain ID. The schedule of the next height is seeded by its output. A VRF has exactly one valid output per key and input, so the proposer can no longer grind the seed by varying its block. The proof is checked on proposals (`validate_block`) and on every applied block. The implementation matches all three RFC 9381 test vectors (Examples 16-18). Remaining bias is the unavoidable one: a proposer can withhold its block (losing it), letting the next round's proposer set the seed instead.

**Medium status, block encoding (done; tests pass):**
- **Stored blocks:** encoded as MessagePack (`storage::encode_block`/`decode_block`), the same encoding as the P2P wire, which already used it. They take about 38% less space than JSON.
- **Hashes:** block and transaction hashes use fixed byte layouts, so the encoding was never a hashing or canonicalization hazard.
- **RPC:** output is the same JSON as before.
- **Migration:** `STORAGE_FORMAT` is now 3, so nodes running with `NODE_STORAGE_RESET_ON_INCOMPATIBLE` reset automatically on deploy.
- **Receipts:** still stored as JSON (low volume).

**Medium status, final batch (done; tests pass). All Medium items are now closed.**
- **Consensus rate limit per validator key:** each validator key gets 50 messages/s with a burst of 100 (`network::rate_limiter::SignerLimiter`). The budget is charged only after the signature verifies, so forged messages cannot spend a real validator's budget. Validator-set membership is checked before the signature (cheapest first). The per-relaying-peer limit is now just a flood backstop at 1,000/s. Idle rate-limit buckets were never cleaned up; they are now purged every 15 s.
- **`max_peers` takes effect:** `network.max_peers` (validated as 1–10,000) sets the established-connection cap; it used to be hardcoded to 50. The seed node uses 200.
- **Metrics:** added histograms `blockchain_block_apply_seconds`, `blockchain_block_produce_seconds` and `blockchain_block_commit_round` (rounds > 0 mean timeouts). `validator_stake_total` is now u128 and is no longer truncated. Still open: vote latency, rejection reasons by type, and tracing spans/OpenTelemetry.
- **`common/src/merkle.rs`:** fixed rather than deleted (the legacy `StateStore` uses it). It now follows RFC 6962: leaf and node hashes are domain-separated, and an odd last node is promoted instead of duplicated (CVE-2012-2459). Proofs commit to `leaf_count`, and the verifier recomputes sibling sides itself. The unsound `MultiProof` was removed. Tests cover every size up to 17, duplicated-leaf collisions, and internal-node forgery.

**Low status:** the yamux comment is fixed, the commented-out code in `crypto.rs` is gone, and the timeout poll is now 10 ms. `commission_rate` is now rounded to a whole percent, not truncated (`0.29` became 28), and a genesis rate outside [0, 1] is rejected; the file format is unchanged, so existing genesis files give the same state. `lockedTokens` was already fixed (`totalLocked` decrements on unlock). The dead `validator_address` field is removed. The README now states plainly what the chain is (EVM, no DA/rollups/ZK in the node, WASM removed, not audited), and the five feature documents that overclaimed carry an accuracy note at the top pointing here.

**Bridge monitoring (done):** each relayer checks the backing on every poll: Nebula's `total_minted` must not exceed `Bridge.sol`'s `totalLocked(address(0))`, or it logs `BRIDGE UNDER-COLLATERALIZED` and stops attesting. With `RELAYER_METRICS_PORT` it serves Prometheus gauges for last successful poll, backlog age, both totals, and `bridge_backing_ok`. `monitoring/prometheus/alerts.yml` was rewritten: 9 of its 10 rules used metric names nothing exports. It now has node rules (stall, extra rounds, slow apply/produce, peers, mempool) and bridge rules (under-collateralized, relayer down/stuck, lock backlog).

**Metrics (second batch):** `blockchain_proposal_validate_seconds`, `blockchain_block_interval_seconds` and `blockchain_proposals_rejected_total`. Tracing spans on block production, proposal validation, block apply/execute and snapshots; `NODE_LOG_FORMAT=json` emits JSON lines with the span and its fields (height, txs). Still open: an OpenTelemetry (OTLP) exporter; deferred because its dependencies did not fit on the build machine's disk.

**Economics, block time, load tests, remote signer, model check (December 2026):**
- **Issuance (`node/src/economics.rs`, `docs/ECONOMICS.md`):**
  - The fixed 10+1 NBL per block, which had no cap, is replaced by Cosmos-style inflation that targets a staked share: 7–20% a year, moving toward 67% of the supply staked.
  - Supply is tracked exactly in state: genesis + issued − burned + bridged − slashed.
  - Each block's provision goes, by stake, to the validators that signed the last commit. Each validator keeps its commission, then the rest is split pro rata between its own stake and its delegators.
  - Delegator rewards use a per-validator reward index (O(validators) per block). They are paid by a new `claim_rewards` staking action and automatically on `undelegate`.
  - `GET /staking` reports inflation, supply and bonded ratio; `GET /delegations/{addr}` reports unclaimed rewards. STORAGE_FORMAT 5.
- **Block time enforced:**
  - `consensus.block_time_ms` was never used: blocks came as fast as consensus finished, about 0.2 s on localhost. Every block-counted period (unbonding "7 days", epochs, governance, upgrade delay) and the issuance rate assume 3 s.
  - The next proposer now waits `block_time_ms` after a commit (CometBFT's `timeout_commit`), and the round-0 propose timeout is extended by the same amount. Measured: 3.19 s blocks when idle, every block in round 0.
- **Load test (`tools/loadgen`):**
  - Measured on 4 validators, localhost: about **380 transfers/s sustained**, the 30M gas limit at a 3.65 s interval. At 200 tx/s the p50 latency is 2.7 s.
  - Overload is handled by mempool backpressure, with no failed rounds.
  - Without the block time, consensus plus execution reach about 700 tx/s.
  - Full results: `tools/loadgen/README.md`.
- **Remote signer (`signer/`, `docs/REMOTE_SIGNER.md`):**
  - `nebula-signer` holds the validator key and signs votes, proposals, headers (sent whole, never a bare hash) and VRF proofs, over MAC-authenticated TCP.
  - It keeps its own fsynced double-sign watermark and refuses lower or conflicting messages.
  - Enable it on the node with `validator.remote_signer`. Tested live: a devnet validator proposed and voted through it.
- **Model check (`consensus/spec/nebula_bft.qnt`):**
  - A Quint model of the engine's rules, one height, with a Byzantine validator that equivocates.
  - A scripted lock attack fails against the engine's rules but breaks agreement once locks are removed, which shows the model catches real bugs.
  - Random simulation (300,000 runs) found no violation, but it does not find the mutant's bug either, so it is weak evidence.
  - Still open: exhaustive bounded checking with Apalache at the depth the attack needs (about 30 steps).
- **OpenTelemetry:** spans export over OTLP/HTTP when built with `--features otlp` and `OTEL_EXPORTER_OTLP_ENDPOINT` is set. The feature is off by default because of its dependency size.

**H4 note:** block-sync requests were already rate-limited per peer (`MessageType::BlockRequest`); the line above saying otherwise is stale. Sync responses are now built from the stored block bytes without decoding and re-encoding them; the message is byte-identical to before, so old and new nodes interoperate.

**Low**
- `GenesisValidator.commission_rate: f64`. The doc comment says the transport is mplex, but it is yamux. 150 lines of commented-out code in `crypto.rs`. The timeout poll runs every 1 ms. `lockedTokens` is never decremented. `BlockProducer.validator_address` is dead code. The docs (`FEATURES*.md`, `CAPABILITIES.md`) claim more than the code delivers.

---

## 4. Pre-Mainnet Checklist

**Protocol and format freeze (hard-fork class, must land before genesis)**
1. Numeric chain_id plus genesis hash bound into every signing domain (C1, H5).
2. `value: u128`, a `timestamp` in `Header`, validated `gas_used`, and a binary canonical encoding (H10, C4, H11, M).
3. Charge fees for every included transaction and consume the nonce on failure. Integer EIP-1559. A total-supply invariant (C3, H11).
4. Admission checks: gas_limit bounds, balance, nonce window; `continue` instead of `break` (C2).
5. Reject duplicate or already-included transaction hashes (H1).
6. Pin the revm `SpecId`, set the block env, add fork-height gating (C4, M).
7. Make the WASM engine deterministic and resource-limited, or remove WASM (H2).
8. Tendermint `valid_round`/POL rules plus proposal-equivocation evidence, or adopt CometBFT/malachite (H7).

**Tests that must exist and pass**
- Property tests: supply invariant; a state root identical across 2 independent executions; receipts never overwritten.
- `cargo fuzz` in CI (nightly, more than 1h per target) on: tx decode/validate, block validate, `apply_state_transition`, the WASM executor, and the gossip decoders. The existing fuzz targets never run in CI.
- Adversarial multi-node sims (extend `consensus/tests/multi_node_sim.rs`): Byzantine proposer equivocation, split votes with locks across rounds, partitions with heal, 1/3 offline, clock skew, and a long-range sync from an attacker's fork.
- Chaos: kill -9 at random points during apply, then verify recovery. Fill the disk. Corrupt the BFT state file and check the node refuses to start.
- Cross-arch determinism: run the same block corpus on x86_64 and aarch64 and compare state roots.
- Load tests at target TPS with mempool flooding from 10k fresh keys and gas_limit edge cases.
- Formal model check of the consensus state machine (Quint/TLA+).

**Operations**
- External audits: consensus plus execution (one firm) and Bridge.sol plus relayer (one firm), then a public bug bounty.
- Bridge: Safe multisig, timelock, pause guardian, rate limits, monitoring of relayer liveness and mint/lock parity.
- Validators: sentry topology, persistent node keys, a remote signer, and runbooks for halt, restart, upgrade and rollback.
- Upgrade dry-run on a public testnet: a scheduled height-gated upgrade with mixed binary versions.
- `cargo audit` and `cargo deny` in CI. Reproducible release builds. Signed binaries.
- Grafana alerts: no finalized block for N seconds, rounds > 2, state-root mismatch, peers < X, mempool saturation.

---

## Proposed remediation order (if you want me to start fixing)

Phase A covers the cheap, isolated, highest-value fixes. **Status: all six are written, compiled, and their unit tests pass** (174 tests in common, execution, mempool, network and node). Not yet exercised on a live multi-node network.

1. **C2 (written):** `mempool::validate_transaction` rejects `gas_limit` outside `[21_000, max_gas_per_tx]` (the new `MempoolConfig::max_gas_per_tx`, set from the block gas limit). `BlockProducer::produce_block` now skips a tx that doesn't fit, along with that sender's later txs, instead of stopping, and uses `checked_add`.
2. **C1/H5 (written):** new `network.numeric_chain_id`. Startup fails if neither it nor a numeric `chain_id` is set (`NetworkConfig::resolve_chain_id`). All node configs and setup scripts set `numeric_chain_id = 1`, which keeps the current devnet ID. revm `cfg.chain_id` is set. Vote and proposal signing bytes are now `NEBULA_VOTE_V2` / `NEBULA_PROPOSAL_V2` plus the chain ID (`common::consensus_types::set_consensus_chain_id`). **Changing the vote format breaks existing devnet data, so wipe node data dirs.**
3. **H1 (written):** `validate_block` rejects a tx that appears twice in a block, and `execute_and_commit` never overwrites an existing receipt.
4. **H6 (written):** `load_bft_state` fails startup if the file exists but is unreadable, and `persist_bft_state` fsyncs the parent directory.
5. **H3 (written, partial):** new `NetworkCommand::SetValidatorSet`. Gossip rejects votes and proposals signed by non-validator keys. It is sent at startup, after each finalized block and after sync. Peer scoring, a persistent node key and IP limits are still open.
6. **H4 (written):** `handle_block_request` runs on `spawn_blocking`, and `limit` is clamped to `1..=SYNC_BATCH_SIZE`. Per-peer request rate limiting is still open.

**C3 + H11 (written, compiled; updated tests not yet re-run):** every included tx pays intrinsic gas (21,000 + 16/4 per payload byte) at `min(max_fee, base_fee + tip)` and always consumes its nonce, even on failure. The base fee is burned (10% to the treasury), and the tip goes to the proposer (revm coinbase for EVM). The "20% of fees" proposer mint and the treasury mint from nothing are removed. `header.gas_used` = sum of gas limits, validated. Integer EIP-1559 base fee. Pool admission checks nonce (≤100 ahead) and `balance ≥ value + gas_limit·max_fee`. Clients compute the gas limit from the payload. **Requires a data wipe and funded bridge relayer accounts.**

**H10 + C4 (written, not compiled):** `Transaction.value` is a `u128` (was `u64`, capping a transfer at ~18.4 tokens), serialized as a decimal string (accepts numbers too); tx hash domain `NEBULA_TX_V2` hashes it as 16 LE bytes; all signers updated (SDK, frontend, Python SDK, test scripts). MEV encryption uses the wire codec instead of bincode. Header gains `timestamp` (`NEBULA_HEADER_V2`): proposer sets wall-clock seconds, never below the parent's, at most 15 s ahead of a validator's clock. The EVM gets number, timestamp, base fee, gas limit, coinbase (proposer) and prevrandao (parent hash: not random), and its spec is pinned to `CANCUN`.

**Decisions:** **WASM removed** (H2 closed): executor, `wasmtime`, registry, `/deploy_wasm`, `/call_wasm`, `/wasm/contracts`, frontend page; the pool rejects `WASM:` payloads. **Consensus: keep the custom BFT engine and fix H7** (`valid_round`/POL rules, proposal-equivocation evidence, multi-node tests) rather than migrate to CometBFT.

**H7 (done; unit tests and multi-node simulations pass):** proposals carry `valid_round` (signed, `NEBULA_PROPOSAL_V3`). The engine follows Algorithm 1: the proposer re-proposes its valid block with its POL round (lines 14-19); a fresh proposal is prevoted unless locked elsewhere (22); a re-proposal waits for +2/3 prevotes in `valid_round` and is prevoted unless locked after it (28); a polka locks and precommits in the prevote step and always updates the valid block (36); a nil polka precommits nil (44); +2/3 precommits in any round of the height decide (49); past-round votes and proposals are kept. Without the polka'd block it precommits nil. At most 2 proposals per round are kept (no more 512-entry `clear()`), and a second one yields `ProposalEquivocationEvidence` (signed headers only), slashed on chain via the `proposal_evidence` staking action. Timeouts are still scheduled on entering a step (not after +2/3 of any vote, as in the paper): a liveness-only difference. Still open: model checking against the Quint/TLA+ spec.

Phase B changes the protocol format: `u128` value, header timestamp, the fee/gas model, the EVM block env. It needs design sign-off.

Phase C is bridge contract hardening and a redesign of the Nebula→ETH unlock flow.

## Verification
- `cargo test --workspace` and `cargo clippy --all-targets -- -D warnings` after each fix.
- A new regression test for each finding, for example:
  - a tx with `gas_limit = max+1` is rejected, and a block still includes other txs;
  - a non-numeric chain_id makes startup fail;
  - a duplicate tx in a block makes `validate_block` return `Err`;
  - a corrupt `bft_state.json` makes startup fail;
  - a vote from a non-validator gets `Reject`.
- Run `consensus/tests/multi_node_sim.rs` and the 4-validator docker devnet (`./start-all.sh`), and confirm blocks keep finalizing while the gas-limit attack tx sits in the mempool.
