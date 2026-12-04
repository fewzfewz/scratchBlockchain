# Remote signer (`nebula-signer`)

By default a validator node holds its key in `validator_key.json`. Anyone who gets into the node's machine gets the key. They can then double-sign (and get the stake slashed) or sign as the validator anywhere.

With a remote signer, the key lives in a separate process, ideally on a separate machine with no public network access. The node asks the signer to sign and never sees the key. The approach is the same as Tendermint KMS (tmkms) or Horcrux.

```
  [ validator node ]  ---- private network / tunnel ---->  [ nebula-signer ]
   no validator key        TCP, requests MAC-authenticated      validator_key.json
                                                                signer_state.json (watermark)
```

## What the signer protects against

- **Key theft from the node.** The node has no key to steal.
- **Double-signing.** The signer records the highest (height, round, step) it signed a vote or proposal for, together with the exact bytes, in `signer_state.json`. That file is fsynced before the signature leaves the signer. The signer then:
  - refuses anything below that point;
  - refuses anything at that point that differs;
  - returns the same signature again for identical bytes.

  This holds even if the node restarts from an old backup, its own safety file is lost, or a second node is pointed at the same signer.
- **Signing other things.** The signer only signs:
  - votes and proposals for its own key and its configured chain ID;
  - block headers, which it receives whole and hashes itself, and only if its key is the proposer;
  - hash-chain seed reveals (`seed_reveal`; it never reveals a value earlier in the chain than one already revealed).

  It never signs a bare 32-byte hash, so a compromised node cannot use it to sign a transaction that spends the validator's account.

## Running it

1. **Move the key.** Copy `validator_key.json` from the node's data directory to the signer machine, then delete it from the node.
2. **Create an auth key** (32 random bytes, hex):
   ```bash
   openssl rand -hex 32
   ```
3. **Start the signer** on a private address:
   ```bash
   NEBULA_SIGNER_AUTH_KEY=<hex> nebula-signer \
     --key /secure/validator_key.json \
     --chain-id 1 \
     --listen 10.0.0.5:26659
   ```
   It writes `signer_state.json` next to the key; use `--state` to put it elsewhere. If that file exists but is corrupt, the signer refuses to start. Restore it from a backup rather than deleting it.
4. **Point the node at it** (in `node.toml`, or with environment variables):
   ```toml
   [validator]
   enabled = true
   remote_signer = "10.0.0.5:26659"            # NODE_VALIDATOR_REMOTE_SIGNER
   remote_signer_auth_key = "<hex>"            # NODE_VALIDATOR_REMOTE_SIGNER_AUTH_KEY
   ```
   At startup the node fetches the validator's public key from the signer and logs `🔐 Remote signer … holds validator key …`.
5. **Evidence key.** The node still submits double-sign evidence as transactions. With a remote signer it signs them with a separate `evidence_key.json`, created in its data directory. Send that account a little balance for fees.

Build the signer with `cargo build --release -p signer`; the binary is `target/release/nebula-signer`.

## Network security

Requests carry an HMAC-SHA256 over the request with the shared auth key, so nobody without the key can get anything signed. The connection itself is **not encrypted**. Signatures are public anyway, but the signer's port must still never be exposed:
- run it on a private network, a WireGuard link or an SSH tunnel;
- firewall the port to the node's address only.

## Rules

- Run **exactly one** signer per validator key, and keep its state file with it. Two signers with the same key and separate state files can double-sign.
- For failover, move the signer together with its `signer_state.json`. Never start a second copy.
- If the signer is unreachable, the node keeps following the chain but cannot vote or propose. Alert on missed rounds (`blockchain_block_commit_round`, `LowPeerCount`/`ConsensusStalled` in `monitoring/prometheus/alerts.yml`).
- Each signing call is a blocking request with a 2 s timeout. Put the signer close to the node; signing takes microseconds, so latency is all network.

## Limits

- No HSM or YubiHSM backend: the key is a file on the signer machine. Protect it with disk encryption and access controls.
- One node per signer, with no threshold signing (unlike Horcrux).
