# Joining the Nebula network

How a new node joins: as a **full node** (follows the chain, serves RPC) or as
a **validator** (also votes and proposes). Applies to the Render-hosted
testnet (`numeric_chain_id = 1`).

## How the network is reachable

| Where the new node runs | How it connects |
|---|---|
| Outside Render (VPS, home server, other cloud) | Through the public **seed node** `nebula-seed`: libp2p over secure WebSocket, `/dns4/nebula-seed.onrender.com/tcp/443/wss` |
| Inside the same Render account | Directly over Render's private network (`/dns4/nebula-validator-1/tcp/26656`, …). Use the commented `nebula-node-5` template in `render.yaml` |

The validators are Render *private services*: nothing outside Render can dial
them. Render exposes only HTTP(S) publicly, so the seed accepts P2P over
WebSocket on its public HTTPS port and relays gossip and block sync between
outside nodes and the validators. The post-quantum transport (`pq_secure`) still encrypts and authenticates every peer end to
end; the TLS proxy cannot read or forge messages.

If the seed's hostname differs (Render appends a suffix when a name is taken),
use the URL shown on the service's dashboard page.

## 1. Requirements

- Docker (or `cargo build -p node --release` with Rust 1.90).
- Testnet sizing: 2+ cores, 4 GB RAM, 20 GB SSD. Always on, for validators.
- No inbound ports are required: the node dials the seed. Opening TCP 26656
  lets other nodes dial you as well.

## 2. Key

Validators: on the frontend, **Validators → Onboard**, download
`validator_key.json`. It is your wallet key; when you register, its public key
becomes your consensus key. Keep it secret and backed up.

Full nodes: skip this; a key is generated on first start.

## 3. Config (`validator.toml`)

Download it from the same page, or write:

```toml
[network]
chain_id = "modular-testnet-1"
numeric_chain_id = 1          # must match the network
p2p_port = 26656
rpc_port = 26657
bootstrap_nodes = ["/dns4/nebula-seed.onrender.com/tcp/443/wss"]

[consensus]
block_time_ms = 3000

[validator]
enabled = true                # false for a full node

[storage]
data_dir = "/data"

[api]
enabled = true
address = "0.0.0.0:8545"
dev_mode = false

[metrics]
enabled = true
address = "0.0.0.0:9090"
```

## 4. Start and sync

```bash
docker run -d --name nebula-node --restart unless-stopped \
  -p 26656:26656 -p 8545:8545 \
  -v nebula-data:/data \
  -v "$PWD/validator_key.json:/data/validator_key.json:ro" \
  -v "$PWD/validator.toml:/etc/nebula/node.toml:ro" \
  ghcr.io/fewzfewz/nebula-node:main \
  start --config /etc/nebula/node.toml --genesis /etc/nebula/multi-genesis.json
```

- `--genesis /etc/nebula/multi-genesis.json` is required: the image's default
  genesis is a single-validator demo chain, not the network.
- The image tag `:main` is built by CI from the `main` branch; it must match
  the network's version. (Any node too old for the chain's active runtime
  spec stops with an "upgrade required" message.)
- The node syncs every block from genesis, checking each block's commit
  certificate. Follow it with `docker logs -f nebula-node` ("Processed block")
  or `curl localhost:8545/status`.
- On mainnet, also set a trusted checkpoint from a source you trust:
  `-e NODE_NETWORK_TRUSTED_CHECKPOINTS="<height>:0x<block hash>"`.

A full node is done here.

### Faster: start from a snapshot (state sync)

Replaying from genesis gets slower as the chain grows. Instead, a new node
can download a snapshot of the state from a node that serves them (the
public RPC node takes one every 1000 blocks) and sync only the blocks after
it. Add to the `docker run` command:

```bash
  -e NODE_STATE_SYNC_ENABLED=true \
  -e NODE_STATE_SYNC_RPC_SERVERS=https://nebula-rpc.onrender.com \
  -e NODE_NETWORK_TRUSTED_CHECKPOINTS="<height>:0x<block hash>" \
```

- The checkpoint is required. Take the **latest** block's height and hash
  from a source you trust (the explorer, or `curl <your trusted RPC>/block/latest`).
  The node uses the newest snapshot below it.
- The snapshot server is not trusted. The node checks the snapshot's trie and
  validator set, then checks that the next block's header commits to exactly
  that state, and does not leave sync until it has reached the checkpoint's
  trusted hash. A tampered snapshot stops the node with "the state-sync
  snapshot at height … is not the chain's state": wipe the volume and use
  another server.
- Only an empty data volume is restored; later restarts continue normally.
- The node holds no blocks older than the snapshot, so it cannot serve them
  to others (it is like a pruned node).

To serve snapshots from your own node, set
`NODE_STATE_SYNC_SNAPSHOT_INTERVAL=1000` (better on a non-validator node: the
snapshot is read between blocks).

## 5. Become a validator

1. Wait until the node has synced to the current height (compare with the
   explorer).
2. Fund the key's address: at least **1 NBL** of stake plus fees (testnet:
   the faucet page).
3. On **Validators → Onboard**, choose a commission and **Register**. This
   sends a signed `register_validator` transaction. It includes the seed
   commitment for the proposer-schedule hash chain, derived from the same
   key (`node key-info --key <file>` prints it; see
   [POST_QUANTUM.md](POST_QUANTUM.md)). The page computes it in the
   browser, which takes a few seconds.
4. The validator set changes at epoch boundaries (every 20 blocks, about a
   minute). Then your node starts voting and proposing.

Production validators should not be reachable from the internet: run them behind sentry nodes ([SENTRY_NODES.md](SENTRY_NODES.md)).

Stay online: a validator that misses its proposer turns for a sustained
period is jailed (it can `unjail` itself after the jail period). Signing two
conflicting votes, e.g. by running the same key on two machines, is slashed.
Unbonded stake is returned after 7 days.

## Troubleshooting

| Symptom | Cause |
|---|---|
| `network.chain_id "…" is not numeric and network.numeric_chain_id is not set` | Add `numeric_chain_id = 1` |
| No `Connection established` | Seed hostname wrong, or outbound HTTPS blocked |
| `cannot be used: data is for genesis …` | Wrong `--genesis`, or an old data volume: remove the volume (`docker volume rm nebula-data`) |
| `upgrade required at height …` | Pull the image for the network's current version |
| `state sync needs a trusted checkpoint …` | Set `NODE_NETWORK_TRUSTED_CHECKPOINTS` to a recent `height:0xhash` |
| `no snapshot below the trusted checkpoint` | The server has no snapshot yet (first one at block 1000), or the checkpoint is older than all of them |
| Registered but never proposes | Node not running with the registered key, or not synced |
