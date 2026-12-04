# Sentry nodes: keeping validators off the public internet

A validator that accepts connections from anyone can be found and flooded
(DDoS), and while it is unreachable it misses its proposer turns and votes.
The proposer schedule is only known one block ahead, but a validator's IP
address does not change, so attackers can target it in advance.

The standard defence (as in Cosmos/CometBFT): the validator talks only to a
few **sentry nodes** you run. Sentries are ordinary full nodes
(`validator.enabled = false`) that face the public network and relay blocks,
votes and transactions in both directions.

```
            public peers
          /      |      \
   [sentry A] [sentry B] [sentry C]      public IPs, any peer may connect
          \      |      /
           [ validator ]                 private network / firewall:
                                         accepts only the sentries
```

## What protects the validator

- **Network isolation.** Its P2P port must not be reachable from the
  internet. Run it on a private network, or firewall TCP 26656 to the
  sentries' addresses. This is the actual protection: peer discovery (Kademlia)
  may still learn the validator's address from a sentry, but nobody else can
  connect to it.
- **It dials only the sentries:** `bootstrap_nodes` lists only them.
- **Consensus keeps flowing through sentries.** They relay consensus messages
  only from validator keys, only proposals from the scheduled proposer, and
  within each validator's message budget, so a flood stops at the sentry.
- **No public RPC on the validator.** Bind `api.address` to `127.0.0.1` (or a
  private interface) and put RPC on a sentry or a separate RPC node.

## On Render (this repository's deployment)

`render.yaml` already has this shape:

| Service | Role |
|---|---|
| `nebula-validator-1..4` | Private services: reachable only on Render's private network |
| `nebula-seed` | Public sentry over WebSocket (`/dns4/<seed host>/tcp/443/wss`) |
| `nebula-rpc` | Public RPC node; also serves state-sync snapshots |

Outside nodes connect to `nebula-seed`, which connects to the validators over
the private network. Nothing outside Render can open a connection to a
validator.

## Self-hosted

1. **Sentries** (2–3, in different data centres): full nodes with public IPs.

   ```toml
   [network]
   numeric_chain_id = 1
   p2p_port = 26656
   max_peers = 100
   # Public peers, plus your validator's private address.
   bootstrap_nodes = [
     "/dns4/nebula-seed.onrender.com/tcp/443/wss",
     "/ip4/10.0.0.10/tcp/26656",
   ]

   [validator]
   enabled = false
   ```

2. **Validator**: only the sentries as peers, P2P closed to everyone else.

   ```toml
   [network]
   numeric_chain_id = 1
   p2p_port = 26656
   max_peers = 10
   bootstrap_nodes = [
     "/ip4/10.0.0.21/tcp/26656",   # sentry A (private address)
     "/ip4/10.0.0.22/tcp/26656",   # sentry B
     "/ip4/10.0.0.23/tcp/26656",   # sentry C
   ]

   [validator]
   enabled = true

   [api]
   address = "127.0.0.1:8545"
   ```

   Firewall (example with `ufw`):

   ```bash
   ufw default deny incoming
   ufw allow from 10.0.0.21 to any port 26656 proto tcp
   ufw allow from 10.0.0.22 to any port 26656 proto tcp
   ufw allow from 10.0.0.23 to any port 26656 proto tcp
   ufw allow from <your admin IP> to any port 22 proto tcp
   ```

3. **Monitor the links.** Alert if the validator's `blockchain_peer_count`
   drops below 2 (`LowPeerCount` in `monitoring/prometheus/alerts.yml` fires
   below 3; adjust it for validators) and on `ConsensusStalled`.

## Rules

- Run at least two sentries, on different providers or regions: with a single
  sentry, taking it down isolates the validator.
- Never run the validator key on two machines (for example a sentry and the
  validator, or two validators for failover). Two nodes signing with one key
  double-sign and get slashed. For failover, keep a cold standby with the
  key and the `bft_state.json` file moved over, never both running.
- Sentries hold no keys that matter: losing one costs nothing but a restart.
