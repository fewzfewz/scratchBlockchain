# Nebula vs the Major Blockchains (December 2026)

This compares Nebula as it exists in the code on `feat/production-readiness` (December 2026, after the economics, block-time and load-test work) with Bitcoin, Ethereum, Solana and the Cosmos Hub. The Nebula figures come from the code and configuration. Figures for the other chains are approximate public values as of 2026; they move with upgrades, so check them before you quote them anywhere.

It replaces the older `BLOCKCHAIN_COMPARISON.md`, which overstates parts of the system.

---

## 1. Summary

Nebula is a **monolithic proof-of-stake Layer 1** built from scratch in Rust: a Tendermint-style BFT engine, EVM execution through revm, RocksDB storage, libp2p networking, and a lock-and-mint bridge to Ethereum.

- **Architecture:** closest to the **Cosmos Hub / CometBFT**, with Ethereum-compatible smart contracts, much like Evmos, Sei or BNB Chain.
- **Strength:** it is engineered seriously for its size. Post-quantum signatures (ML-DSA-65) and P2P encryption (ML-KEM-768), deterministic finality, hash-chain proposer randomness, state sync, a timelocked bridge, peer scoring and per-validator rate limits are all implemented and tested.
- **Gap:** the gap is not features but **proof under real conditions**. Nebula has 4 validators on one hosting provider, no external audit, throughput measured only on one machine, no long-running public testnet, and no users, liquidity or ecosystem. The major chains have years of adversarial mainnet operation.

**Status: pre-mainnet devnet.** Not ready for real value until the items in section 9 are done.

---

## 2. At a glance

| | **Nebula** | **Bitcoin** | **Ethereum** | **Solana** | **Cosmos Hub** |
|---|---|---|---|---|---|
| Status | Devnet (Render) | Mainnet since 2009 | Mainnet since 2015 (PoS since 2022) | Mainnet since 2020 | Mainnet since 2019 |
| Consensus | Custom Tendermint-style BFT (Algorithm 1 with `valid_round`/POL) | Proof of Work (Nakamoto) | PoS, Gasper (LMD-GHOST + Casper FFG) | PoS, Proof of History + Tower BFT (Alpenglow upgrade in progress) | PoS, CometBFT |
| Finality | Deterministic, at commit (one block) | Probabilistic, ~60 min for 6 confirmations | ~13 min (2 epochs) | ~1–2 s optimistic confirmation, ~13 s full | Deterministic, ~6 s |
| Block time | 3 s target, enforced; measured 3.2 s idle, 3.65 s under full load | ~10 min | 12 s | ~0.4 s | ~6 s |
| Active validators | 4 (cap 100) | Miners/pools, permissionless | ~1M validator entries | ~1,000+ | 180–200 |
| Execution | EVM (revm, Cancun) + native transfers | Bitcoin Script | EVM | SVM (eBPF), parallel | Cosmos SDK modules + CosmWasm |
| Account model | Accounts | UTXO | Accounts | Accounts | Accounts |
| Fee market | EIP-1559 style (integer base fee, burned) | Fee per byte | EIP-1559 + blob fees | Base + priority fee per signature/CU | Gas price, minimum fees |
| Light clients | Commit-certificate verification | SPV | Sync committees | Limited | IBC light clients |
| Interop | Custom multisig bridge to Ethereum | — | Rollups, bridges | Wormhole and others | IBC (native) |
| External audits | **None yet** | Decades of review | Many, multiple clients | Many | Many |

---

## 3. Consensus and finality

| | **Nebula** | **Ethereum** | **Solana** | **Cosmos Hub** |
|---|---|---|---|---|
| Algorithm | Tendermint Algorithm 1 (lock, POL, `valid_round`) | Gasper | Tower BFT on PoH (moving to Alpenglow) | CometBFT |
| Fault tolerance | < 1/3 Byzantine stake | < 1/3 for finality | < 1/3 | < 1/3 |
| Proposer choice | Stake-weighted, seeded by a **hash-chain reveal** (committed at registration, SHA-256 only) over the parent seed; known one block ahead | RANDAO, known about one epoch ahead | Leader schedule known about an epoch ahead | Weighted round robin, fully predictable |
| Safety-state persistence | Signing watermark fsynced before each broadcast; refuses to start on a corrupt file | Client slashing-protection DB | Tower file | `priv_validator_state.json` |
| Slashing | Double sign (votes and proposals), downtime jailing | Double vote, surround vote | Not enforced automatically | Double sign, downtime |
| Unbonding | 201,600 blocks (~7 days at 3 s) | Exit queue + ~27 h withdrawal delay | ~1 epoch (~2 days) | 21 days |
| Formal verification | Quint model of the engine's rules (`consensus/spec`): a scripted lock attack passes (and fails with locks removed); exhaustive checking still open | Extensive specs and research | Partial | CometBFT specs in Quint/TLA+ |

**Where Nebula is ahead:** the proposer schedule uses an ungrindable hash-chain reveal and is only known one block ahead, which makes it harder to target than CometBFT's fully predictable round robin.

**Where it is behind:** the BFT engine is new code with no external review. CometBFT has years of production use and formal specs. Nebula's engine passes multi-node simulations but has not been model-checked.

---

## 4. Execution and smart contracts

| | **Nebula** | **Ethereum** | **Solana** | **Cosmos Hub** |
|---|---|---|---|---|
| VM | revm, spec pinned to `CANCUN` | EVM (multiple clients) | SVM (eBPF) | No general VM on the Hub; CosmWasm on many zones |
| Solidity / MetaMask tooling | Yes (chain-id bound, EIP-1559 txs) | Native | No (Neon EVM aside) | No (Evmos-style chains aside) |
| Block env (number, timestamp, coinbase, basefee) | Set from the header | Yes | — | — |
| Parallel execution | No (sequential) | No | Yes (Sealevel) | No |
| Block gas limit | 30M | ~45–60M | Compute-unit based | Per-chain config |
| Account abstraction | `/submit_user_operation` endpoint | ERC-4337, EIP-7702 | Native program accounts | Native modules |
| WASM contracts | **Removed** (non-determinism and DoS risk) | No | No | CosmWasm |

Nebula's EVM support makes Ethereum tools and contracts usable as they are. But there is no Uniswap, no stablecoin, no oracle (such as Chainlink) and no indexer (such as The Graph) deployed on it. On Ethereum all of that already exists.

---

## 5. Performance

| | **Nebula** | **Bitcoin** | **Ethereum L1** | **Solana** | **Cosmos Hub** |
|---|---|---|---|---|---|
| Measured TPS | **~200 transfers/s** sustained with ML-DSA-65 transactions and compact blocks (~5.4 KB each; 4 validators on one loaded laptop, `tools/loadgen`); ~380/s before the post-quantum change; not yet measured across a real network | ~5–7 | ~15–30 | ~1,000–4,000 user tx/s in practice | Tens (low demand) |
| Theoretical ceiling | ~753 transfers per 4 MiB block (bytes now bind before gas) at a ~4.2 s real interval | — | ~200–300 transfers/s | Tens of thousands (claimed) | Config dependent |
| Time to finality | ~3–8 s (one block plus vote rounds) | ~60 min | ~13 min | ~1–13 s | ~6 s |
| State growth control | Old blocks pruned (keeps 10,000); flat state; orphaned trie nodes garbage-collected | Pruning optional | History expiry in progress | Ledger offloaded to archivers | Pruning config |

On a local 4-validator cluster with post-quantum transactions: 200 tx/s offered → all included at 177 tx/s, p50 latency 5.8 s; 400 → saturated at about 206 tx/s with compact blocks (steady 3.9 s blocks), with the mempool refusing the excess rather than the chain stalling. Post-quantum signatures cost about half the throughput, because each transfer is 27 times larger. (Before the change: 400 → 377 tx/s, saturating at 380.) Results in `tools/loadgen/README.md`. Expect lower numbers across real network distances.

---

## 6. Security and network hardening

| Area | **Nebula** | Typical mature chain |
|---|---|---|
| Replay protection | Numeric chain ID bound into transaction, vote, proposal, header and seed domains | Same (EIP-155, chain IDs) |
| Signature scheme | **ML-DSA-65** (NIST FIPS 204, post-quantum) for transactions, votes, proposals, headers and bridge mints; P2P keys agreed with **ML-KEM-768** (FIPS 203). Only libp2p peer IDs and the Ethereum bridge contract stay classical ([docs/POST_QUANTUM.md](docs/POST_QUANTUM.md)) | ECDSA/BLS (Ethereum), Ed25519 (Solana, Cosmos): none post-quantum yet |
| Mempool | Balance and nonce admission, replace-by-fee (+10%), TTL, O(log n) eviction | Similar (Geth txpool, CometBFT mempool) |
| P2P | Gossipsub peer scoring, persistent node key, IP colocation penalty, per-validator consensus rate limit, `max_peers` | Mature peer scoring, years of DoS hardening |
| Validator protection | Sentry-node topology documented; Render validators are private services | Sentries standard (Cosmos), MEV relays (Ethereum) |
| Weak subjectivity | Trusted checkpoints; state sync verifies snapshots against them | Ethereum checkpoint sync; CometBFT state sync |
| Storage durability | Synced RocksDB batches, atomic flush, versioned on-disk format | Mature |
| Upgrades | Height-gated `x/upgrade`-style plan; old binaries halt at activation | Hard-fork coordination (Ethereum), `x/upgrade` (Cosmos) |
| Audits and bug bounty | **None** | Multiple audits, large bounties |
| Client diversity | One implementation | Ethereum: 5+ clients; Solana: Agave + Firedancer; Bitcoin: Core dominant |

---

## 7. Bridge and interoperability

| | **Nebula** | **Cosmos (IBC)** | **Typical Ethereum bridges** |
|---|---|---|---|
| Trust model | M-of-N relayer multisig (trusted) | Light clients on both sides (trust-minimized) | Multisig, optimistic or ZK |
| Admin controls | Owner (meant to be a Safe) behind a 48 h timelock; guardian can pause, cancel and lower limits | Governance | Varies |
| Limits | Per-period caps on both sides | Rate-limit modules optional | Varies |
| Monitoring | Relayers check `total_minted ≤ totalLocked` and stop attesting if under-collateralized; Prometheus alerts | Relayer tooling | Varies |
| Audit | **None** | Audited | Varies |

Multisig bridges are historically the largest source of losses in crypto (Ronin, Wormhole, Multichain). Nebula's bridge has the right safeguards (timelock, guardian, caps, backing monitor), but it is still a trusted multisig, and it needs an audit before it holds real funds.

---

## 8. Economics

| | **Nebula** | **Ethereum** | **Cosmos Hub** |
|---|---|---|---|
| Issuance | Inflation 7–20%, targets 67% staked (Cosmos `x/mint` model), paid by stake to signing validators and their delegators | Dynamic, based on staked ETH | Inflation 7–20%, targets a bonded ratio |
| Fee burn | Base fee burned (10% to treasury) | Base fee burned | Not burned |
| Tips | To the proposer | To the proposer | To validators and delegators |
| Minimum stake | 1,000 tokens (config) | 32 ETH | No minimum; top 180–200 by stake are active |
| Token decimals | 18 | 18 | 6 |

Details: `docs/ECONOMICS.md`. A mainnet genesis should start with a realistic staked share: with today's devnet genesis (0.34% staked), inflation climbs to 20% and the yield is very high by design.

---

## 9. Where Nebula stands

**Comparable to mature chains (implemented and tested):**
- deterministic BFT finality with the Tendermint lock rules;
- post-quantum signatures and P2P encryption, which none of the chains compared here have yet;
- ungrindable proposer randomness (hash-chain reveal);
- EIP-1559 fee market and EVM compatibility;
- state sync with trusted checkpoints;
- slashing for double signing and downtime;
- coordinated runtime upgrades;
- peer scoring and rate limits;
- Prometheus metrics, alerts, tracing and OpenTelemetry export;
- bonded-ratio inflation with delegator rewards;
- a remote signer with its own double-sign protection.

**Missing before mainnet:**
1. **External audits** of consensus, execution and `Bridge.sol` plus the relayer, then a public bug bounty.
2. **Public testnet soak:** 10+ independent validators, run by different operators in different regions, for 30+ days.
3. **Load and chaos testing across a real network:** the load tool and single-machine numbers exist; partitions, kill -9 during apply and cross-architecture state-root checks are still open.
4. **Exhaustive model checking** (Apalache) of the Quint model; the scripted attack checks pass, random simulation is too weak to count.
5. **Mainnet genesis economics:** the initial staked share and supply (the issuance model is implemented).
6. **Operations:** runbooks and reproducible, signed builds (the remote signer and OpenTelemetry export are implemented).
7. **Ecosystem:** explorer, indexer, wallets, stablecoin, oracles, liquidity. No chain succeeds without these, however good its code.

**Honest positioning:** a well-built, single-team pre-mainnet L1 at the stage where Cosmos Hub was before its Game of Stakes testnet. It is a sound base, but it has not yet been tested by adversaries, load or time.
