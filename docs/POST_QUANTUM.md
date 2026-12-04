# Post-quantum cryptography in Nebula

Nebula's own protocol uses no RSA, no elliptic-curve signatures and no
elliptic-curve key exchange. Signatures are ML-DSA-65 (NIST FIPS 204). Peer
connections are encrypted with keys agreed by ML-KEM-768 (NIST FIPS 203).
Hashing is SHA-256 and symmetric encryption is ChaCha20-Poly1305. A large
quantum computer weakens these by at most a square-root factor (Grover),
which leaves 128-bit security.

The two places that still use classical cryptography, and why, are listed
under [What is still classical](#what-is-still-classical).

## What uses what

| Part | Before | Now |
|---|---|---|
| Transaction signatures | Ed25519 | **ML-DSA-65** |
| Votes, proposals, block headers, double-sign evidence | Ed25519 | **ML-DSA-65** |
| Bridge relayer attestations (Ethereum → Nebula mints) | Ed25519 | **ML-DSA-65** |
| Remote signer (`nebula-signer`) | Ed25519 | **ML-DSA-65** |
| Proposer-schedule randomness | ECVRF on Ed25519 keys (RFC 9381) | **Hash-chain reveal** (SHA-256) |
| Peer-to-peer encryption | Noise XX (X25519) | **ML-KEM-768** + ChaCha20-Poly1305 (`/nebula/pq/1.0.0`) |
| Gossip message signing | libp2p Ed25519 per message | **None:** every gossiped item carries its own ML-DSA signature |

## Signatures: ML-DSA-65

- **Sizes:** public key 1,952 bytes, signature 3,309 bytes (Ed25519: 32
  and 64).
- **Private key:** stored as its 32-byte seed, so key files keep their shape
  (`{"secret_key": "<64 hex>"}`). The full key is expanded from the seed
  (FIPS 204 `ML-DSA.KeyGen_internal`).
- **Deterministic signing:** signing uses an empty context and no added
  randomness. The same key and message always give the same signature, and
  the Rust node, the JS SDK, the Python SDK and the web app produce
  byte-identical signatures. The test vectors in `common/src/crypto.rs`,
  `sdk/javascript/tests` and `sdk/python/tests` lock this in.
- **Addresses:** still the first 20 bytes of `SHA-256(public key)`, so they
  stay 20 bytes. Every address changed with the new keys.
- **Speed:** on the test machine, signing takes about 1.7 ms and verifying
  about 0.27 ms. Blocks verify their transactions in parallel, and a
  signature checked once (on gossip) is cached by transaction hash.

### Transaction hash (`NEBULA_TX_V3`)

The signed message is

```
SHA-256(
  "NEBULA_TX_V3"
  ‖ sender (20)
  ‖ nonce (u64 LE)
  ‖ len(public_key) (u64 LE) ‖ public_key
  ‖ len(payload) (u64 LE) ‖ payload
  ‖ gas_limit (u64 LE) ‖ max_fee_per_gas (u64 LE) ‖ max_priority_fee_per_gas (u64 LE)
  ‖ chain_id: 0x01 ‖ u64 LE, or 0x00
  ‖ to: 0x01 ‖ 20 bytes, or 0x00
  ‖ value (u128 LE)
)
```

The public key is part of the transaction (and of the hash). `sender` must
equal the address derived from it.

**Public key once per account.** The first transaction an account sends
with its key registers the key on-chain (flat state, `acct_pk:<address>`,
part of the state root). Later transactions may leave `public_key` empty
(length 0 in the hash). The node then checks the signature against the
registered key. That makes a transfer about 3.4 KB instead of 5.4 KB.
Keys are resolved from committed state: a key-less transaction is refused
until the block that registered its key is committed, including in the same
block. `/balance/<address>` reports `public_key_registered`. The JS SDK's
`ConnectedWallet`, the Python SDK's `send_nbl`/`submit_governance_action`
and the web wallet leave the key out once it is registered.

**Compact commit certificates.** A block's commit certificate names each
signer by its 20-byte address, not its 1,952-byte key, and states height,
round and block hash once (`CommitWire`). The verifier looks the key up in
the validator set. A 4-validator certificate drops from about 21 KB to
about 13 KB. The certificate hash (`NEBULA_COMMIT_V2`) covers addresses
and signatures.

## Proposer-schedule randomness: hash-chain reveal

The VRF this replaced was elliptic-curve based. A hash chain gives the same
property, an unpredictable value that only the proposer can produce and
that everyone can check, using only SHA-256.

1. **Commit.** When a validator registers (in genesis, or with
   `register_validator`), it publishes the end of a hash chain:
   `anchor = step^N(secret)`, where `step(x) = SHA-256("NEBULA_REVEAL_STEP_V1" ‖ x)`
   and `secret` is derived from the validator key's seed. The default length
   is N = 2²² (4,194,304).
2. **Reveal.** Each block the validator proposes carries the next value
   back along the chain, `seed_reveal`. Any node checks that
   `step(seed_reveal)` equals the stored commitment. The commitment then
   becomes `seed_reveal`, and the remaining count drops by one.
3. **Seed.** The block's schedule seed is
   `SHA-256("NEBULA_REVEAL_SEED_V1" ‖ chain_id ‖ parent seed ‖ seed_reveal)`,
   and it picks the next proposer by stake.

A proposer cannot grind the seed, because each reveal is fixed in advance by
the commitment. Its only choice is to skip proposing, which costs it the
block reward and still lets the round move on. The schedule is known one
block ahead, as with the VRF.

**Operating it**

- `node key-info --key <key file> [--chain-length N]` prints the address,
  public key, `seed_commitment` and `seed_chain_length` for genesis or
  `register_validator`.
- The node (or `nebula-signer`) rebuilds the chain from the key seed at
  start, keeping a checkpoint every 4,096 steps. Each reveal is then a few
  thousand hashes.
- The node warns when fewer than 10,000 reveals remain and stops proposing
  at zero. It still votes.
- **Rotation.** 2²² reveals last about two years for a validator that
  proposes a quarter of all blocks at a 3 s block time. Once 100,000 or
  fewer are left (`ROTATE_WINDOW`), the validator may replace its chain with
  the next *generation*:
  `{"action":"rotate_seed_commitment","seed_commitment":…,"seed_chain_length":…}`
  sent from the validator key. Each generation's secret is
  `SHA-256("NEBULA_REVEAL_SECRET_V1" ‖ key seed ‖ u64 LE generation)`, so
  nothing revealed from one chain says anything about the next. Rotation
  is not allowed earlier, because a validator that could rotate at will
  could choose among chains, and so among the seeds it reveals. A node with
  a local key submits the rotation itself when the window opens. With a
  remote signer the node logs the command:
  `node key-info --key <file> --generation <n>` prints the values.
- `nebula-signer` refuses to reveal a value earlier in the chain than one it
  has already revealed, and to go back to an older generation. The
  `seed_reveal` op takes `remaining` (u64 LE) for generation 0, or
  `generation ‖ remaining` (two u64 LE).

## Peer-to-peer: ML-KEM-768 (`network/src/pq_secure.rs`)

Every libp2p connection (TCP and WebSocket) is secured by
`/nebula/pq/1.0.0` in place of Noise.

1. Each side generates an ephemeral ML-KEM-768 key pair. The initiator
   sends its encapsulation key. The responder answers with its own key and
   an encapsulation to the initiator's. The initiator then sends an
   encapsulation to the responder's key.
2. The session keys are
   `HKDF-SHA256(salt = transcript hash, ikm = both shared secrets)`, one
   ChaCha20-Poly1305 key per direction. They stay secret while either
   side's ephemeral key does. They exist only for the connection (forward
   secrecy).
3. Inside the encrypted channel, each side signs
   `"nebula-pq-auth-v1" ‖ role ‖ transcript hash` with its libp2p identity
   key. The peer ID comes from that key, as before.
4. Records are a 4-byte length followed by ChaCha20-Poly1305 ciphertext,
   with at most 16 KiB of plaintext per record and a counter nonce. A
   tampered, replayed or reordered record closes the connection.

Recorded traffic therefore cannot be decrypted later by a quantum computer
("harvest now, decrypt later").

**Measured:** a handshake takes about 90 ms on the test machine (including
two ML-KEM encapsulations each way), and one stream moves about 490 MB/s.

Gossip messages are no longer signed per message with the libp2p Ed25519
key. Votes, proposals, blocks and transactions already carry ML-DSA
signatures, which the gossip validator checks before relaying. Messages are
identified by `SHA-256(topic ‖ data)`.

## What is still classical

1. **libp2p peer IDs (Ed25519).** libp2p derives peer IDs from Ed25519
   identity keys, and these sign the handshake transcript (step 3 above).
   Breaking them would let a quantum attacker impersonate a peer *while the
   connection is being made*. It would not expose recorded traffic, and it
   would not let them forge anything the chain accepts: every vote,
   proposal, block and transaction has its own ML-DSA signature. Replacing
   peer IDs needs post-quantum key support upstream in libp2p.
2. **The Ethereum bridge contract (`Bridge.sol`, ECDSA secp256k1).**
   Ethereum can only verify ECDSA, so relayer attestations that release
   funds on Ethereum, and the multisig that owns the contract, stay ECDSA.
   The Nebula side of the bridge (minting) uses ML-DSA.
3. **TLS to public RPC endpoints and `wss://` peers.** These depend on the
   hosting platform's TLS (for example Render's). The node-to-node layer
   inside them is still `pq_secure`.

## Tuning for the larger sizes

A transfer is now about 5.4 KB on the wire, against about 200 bytes before.
The measurements (4 validators on one machine, `tools/loadgen`) led to these
settings:

| Setting | Value | Why |
|---|---|---|
| `MAX_BLOCK_BYTES` | **4 MiB** (was 1 MiB) | About 750 transfers per block. With compact blocks, 8 MiB reached 224 tx/s at 400 offered, but intervals swung up to 14 s and the cluster broke down at 600 offered on the test laptop. Retry on real hardware. |
| **Compact blocks** | Proposals and finalized blocks are gossiped as header + transaction hashes (`network/src/compact.rs`) | Transactions are already gossiped once. A 4 MiB proposal becomes about 30 KB. Receivers rebuild it from their mempool and a 48 MiB cache of recent transactions, and fetch anything missing from the relaying peer (`/nebula/txs/1.0.0`) before accepting and forwarding it. |
| Gossip `max_transmit_size` | 2 × `MAX_BLOCK_BYTES` | Headroom only, now that blocks are gossiped compact. |
| Yamux receive window | 2 × `MAX_BLOCK_BYTES` | Under the default 256 KiB window, each block needed dozens of window-update round trips, and votes queued behind them. |
| Base fee | Follows **gas or bytes**, whichever is fuller | Blocks fill up by bytes at about 53% of the gas limit. On gas alone the base fee kept falling while every block was full. Now it rises about 12% per full block. |
| BFT safety state | Block files written once, plus a 250-byte state file per vote | Every vote fsynced the locked block as JSON (29 MB per write with ML-DSA blocks). That saturated the disk and stalled consensus. |
| Committed-block gossip | Only the proposer publishes, compact | The other validators already have the block from the proposal. |
| Transaction gossip | Batches of up to 64 transactions, 512 KB or 20 ms (`TransactionBatch`, `/blockchain/tx/2.0.0`) | One gossip message, message ID and IHAVE/IWANT round per batch instead of per transaction; signatures in a batch are checked in parallel. |
| Public keys | Sent once per account, then omitted | About 3.4 KB per transfer instead of 5.4 KB, so a 4 MiB block holds about 1,200 transfers instead of 750. |
| Network → node channel | 4,096 events, 1,024 kept free for consensus | A burst of transactions can no longer push out votes. |

**Measured throughput:** with compact blocks, about 206 transfers per
second at saturation (400 tx/s offered), with a steady 3.9 s block interval,
and every transaction included at 200 tx/s offered (187 tx/s). Without
compact blocks it was 150–175 tx/s with 4–5.5 s intervals. This is limited by block bytes. The test ran on a single
loaded laptop (97% full disk, heavy swap), so expect more headroom on
dedicated hardware. With Ed25519 the same setup reached about 380/s, limited
by gas. See `tools/loadgen/README.md`.

## Upgrading an existing node

This is a hard reset: `STORAGE_FORMAT` is 7 (6 introduced ML-DSA; 7 added
compact certificates, the key registry and seed generations). Keys, addresses, the
transaction and header formats and the wire encoding all changed.

1. Stop the node and clear the data directory (or start with a fresh one).
2. Keep your key file. The same 32-byte seed now makes an ML-DSA key, with
   a new address. Run `node key-info --key <file>` to see it.
3. Use the new genesis. Validators need `public_key`, `seed_commitment` and
   `seed_chain_length` from `key-info`.
4. Wallets: the web app, `@nebula/sdk` and the Python SDK derive the new
   key from the same 32-byte private key. Re-fund the new addresses from
   the faucet.
