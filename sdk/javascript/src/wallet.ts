import { ml_dsa65 } from "@noble/post-quantum/ml-dsa";
import { sha256 } from "@noble/hashes/sha256";
import { bytesToHex, hexToBytes } from "@noble/hashes/utils";
import { generateMnemonic, mnemonicToSeedSync } from "bip39";
import { Provider } from "./types/provider";
import { TransactionRequest, Transaction } from "./types/client";
import { ModularClient } from "./client";

function uint64LE(value: number | bigint): Uint8Array {
  const buf = new ArrayBuffer(8);
  const view = new DataView(buf);
  view.setBigUint64(0, BigInt(value), true);
  return new Uint8Array(buf);
}

/** 16-byte little-endian u128 (tx `value`, in wei). */
function uint128LE(value: number | bigint | string): Uint8Array {
  const n = BigInt(value);
  const buf = new ArrayBuffer(16);
  const view = new DataView(buf);
  view.setBigUint64(0, n & 0xffffffffffffffffn, true);
  view.setBigUint64(8, n >> 64n, true);
  return new Uint8Array(buf);
}

function concatBytes(parts: Uint8Array[]): Uint8Array {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0));
  let offset = 0;
  for (const p of parts) {
    out.set(p, offset);
    offset += p.length;
  }
  return out;
}

const TX_DOMAIN = new TextEncoder().encode("NEBULA_TX_V3");

/** ML-DSA-65 (FIPS 204) sizes. */
export const PUBLIC_KEY_LEN = 1952;
export const SIGNATURE_LEN = 3309;

/** The ML-DSA-65 key pair of a 32-byte seed (FIPS 204 `KeyGen_internal(ξ)`). */
export function keyPairFromSeed(seed: Uint8Array): { publicKey: Uint8Array; secretKey: Uint8Array } {
  if (seed.length !== 32) throw new Error("an ML-DSA key seed is 32 bytes");
  return ml_dsa65.keygen(seed);
}

/**
 * ML-DSA-65 signature with an empty context, deterministic variant: the same
 * bytes the node's Rust signer produces (`M' = 0 ‖ 0 ‖ msg`, rnd = 0).
 */
export function mlDsaSign(secretKey: Uint8Array, msg: Uint8Array): Uint8Array {
  const prefixed = new Uint8Array(2 + msg.length);
  prefixed.set(msg, 2);
  return ml_dsa65.internal.sign(secretKey, prefixed, new Uint8Array(32));
}

const SEED_SECRET_DOMAIN = new TextEncoder().encode("NEBULA_REVEAL_SECRET_V1");
const SEED_STEP_DOMAIN = new TextEncoder().encode("NEBULA_REVEAL_STEP_V1");
/** Default seed-chain length (as `node key-info`). */
export const DEFAULT_SEED_CHAIN_LEN = 1 << 22;

/**
 * Anchor of a validator's proposer-seed hash chain (Rust
 * `common::seed_reveal::RevealChain::for_key(seed, length).anchor()`):
 * `step^length(sha256(SECRET_DOMAIN ‖ seed ‖ 0u64))`. Hashes `length` times
 * (a few seconds for the default).
 */
export function seedCommitment(keySeed: Uint8Array, length: number = DEFAULT_SEED_CHAIN_LEN): string {
  let x = sha256(concatBytes([SEED_SECRET_DOMAIN, keySeed, uint64LE(0)]));
  const buf = new Uint8Array(SEED_STEP_DOMAIN.length + 32);
  buf.set(SEED_STEP_DOMAIN);
  for (let i = 0; i < length; i++) {
    buf.set(x, SEED_STEP_DOMAIN.length);
    x = sha256(buf);
  }
  return bytesToHex(x);
}

export function mlDsaVerify(publicKey: Uint8Array, msg: Uint8Array, sig: Uint8Array): boolean {
  return ml_dsa65.verify(publicKey, msg, sig);
}

/**
 * Bytes whose SHA-256 is signed — must match Rust `Transaction::hash`
 * (common/src/types.rs): a domain tag, a length-prefixed payload, and
 * presence tags on `chainId` / `to` so no two transactions share an encoding.
 */
/**
 * Intrinsic gas the node charges every transaction (21000 + 16 per non-zero
 * and 4 per zero payload byte). A gas limit below it is rejected.
 */
export function intrinsicGas(payload: Uint8Array): number {
  let gas = 21000;
  for (const b of payload) gas += b === 0 ? 4 : 16;
  return gas;
}

export function transactionSigningBytes(tx: {
  sender: Uint8Array;
  nonce: number;
  publicKey: Uint8Array;
  payload: Uint8Array;
  gasLimit: number;
  maxFeePerGas: number;
  maxPriorityFeePerGas: number;
  chainId: number | null;
  to: Uint8Array | null;
  value: number | bigint | string;
}): Uint8Array {
  return concatBytes([
    TX_DOMAIN,
    tx.sender,
    uint64LE(tx.nonce),
    uint64LE(tx.publicKey.length),
    tx.publicKey,
    uint64LE(tx.payload.length),
    tx.payload,
    uint64LE(tx.gasLimit),
    uint64LE(tx.maxFeePerGas),
    uint64LE(tx.maxPriorityFeePerGas),
    tx.chainId !== null ? concatBytes([Uint8Array.of(1), uint64LE(tx.chainId)]) : Uint8Array.of(0),
    tx.to !== null ? concatBytes([Uint8Array.of(1), tx.to]) : Uint8Array.of(0),
    uint128LE(tx.value),
  ]);
}

export class Wallet {
  /** The 32-byte ML-DSA key seed (what is stored and exported). */
  private privateKey: Uint8Array;
  private secretKey: Uint8Array;
  public readonly address: string;
  public readonly publicKey: string;

  constructor(privateKey: string | Uint8Array) {
    if (typeof privateKey === "string") {
      const cleanKey = privateKey.startsWith("0x") ? privateKey.slice(2) : privateKey;
      this.privateKey = hexToBytes(cleanKey);
    } else {
      this.privateKey = privateKey;
    }

    const { publicKey: pubKey, secretKey } = keyPairFromSeed(this.privateKey);
    this.secretKey = secretKey;
    this.publicKey = bytesToHex(pubKey);
    // Address = last 20 bytes of SHA-256(public_key), hex with 0x prefix
    const hash = sha256(pubKey);
    this.address = "0x" + bytesToHex(hash.slice(-20));
  }

  static generate(): Wallet {
    const privateKey = crypto.getRandomValues(new Uint8Array(32));
    return new Wallet(privateKey);
  }

  static fromPrivateKey(privateKey: string): Wallet {
    return new Wallet(privateKey);
  }

  static fromMnemonic(mnemonic: string, _index: number = 0): Wallet {
    const seed = mnemonicToSeedSync(mnemonic);
    // Use first 32 bytes as private key (simplified - in production use BIP32)
    const privateKey = seed.slice(0, 32);
    return new Wallet(privateKey);
  }

  static generateMnemonic(): string {
    return generateMnemonic();
  }

  async signMessage(message: string): Promise<string> {
    const msgBytes = new TextEncoder().encode(message);
    const h = sha256(msgBytes);
    return bytesToHex(mlDsaSign(this.secretKey, h));
  }

  async signTransaction(tx: TransactionRequest): Promise<Transaction> {
    const sender = this.address;
    const nonce = tx.nonce ?? 0;
    const rawPayload = tx.data
      ? hexToBytes(tx.data.startsWith("0x") ? tx.data.slice(2) : tx.data)
      : new Uint8Array();
    const gasLimit = Number(tx.gasLimit ?? intrinsicGas(rawPayload));
    const maxFeePerGas = Number(tx.maxFeePerGas ?? 1000000000);
    // Node mempools reject priority fees below 1 gwei.
    const maxPriorityFeePerGas = Number(tx.maxPriorityFeePerGas ?? 1000000000);
    // The node requires a chain ID (replay protection); default to the devnet's.
    const chainId = tx.chainId ?? 1;
    const to = tx.to ?? null;
    // Wei as a decimal string: exact for any u128 amount.
    const value = BigInt(tx.value ?? 0).toString();

    const senderBytes = hexToBytes(sender.startsWith("0x") ? sender.slice(2) : sender);
    const pubKeyBytes = tx.omitPublicKey ? new Uint8Array() : hexToBytes(this.publicKey);
    const toBytes =
      to !== null ? hexToBytes(to.startsWith("0x") ? to.slice(2) : to) : null;
    const message = transactionSigningBytes({
      sender: senderBytes,
      nonce,
      publicKey: pubKeyBytes,
      payload: rawPayload,
      gasLimit,
      maxFeePerGas,
      maxPriorityFeePerGas,
      chainId,
      to: toBytes,
      value,
    });

    const hash = sha256(message);
    const signatureBytes = mlDsaSign(this.secretKey, hash);

    return {
      sender,
      nonce,
      publicKey: tx.omitPublicKey ? "0x" : "0x" + this.publicKey,
      payload: "0x" + bytesToHex(rawPayload),
      signature: "0x" + bytesToHex(signatureBytes),
      gasLimit,
      maxFeePerGas,
      maxPriorityFeePerGas,
      chainId,
      to: to ?? null,
      value,
      hash: "0x" + bytesToHex(hash),
    };
  }

  connect(provider: Provider): ConnectedWallet {
    return new ConnectedWallet(this.privateKey, provider);
  }

  getPrivateKey(): string {
    return bytesToHex(this.privateKey);
  }

  getPublicKey(): string {
    return this.publicKey;
  }

  getAddress(): string {
    return this.address;
  }

  static verifySignature(message: string, signature: string, publicKey: string): boolean {
    try {
      const msgBytes = new TextEncoder().encode(message);
      const h = sha256(msgBytes);
      const sigBytes = hexToBytes(signature);
      const pkBytes = hexToBytes(publicKey);
      return mlDsaVerify(pkBytes, h, sigBytes);
    } catch {
      return false;
    }
  }
}

export class ConnectedWallet {
  private wallet: Wallet;
  private client: ModularClient;

  constructor(privateKey: string | Uint8Array, provider: Provider) {
    this.wallet = new Wallet(privateKey);
    this.client = new ModularClient(provider);
  }

  async sendTransaction(tx: TransactionRequest): Promise<any> {
    if (tx.nonce === undefined || tx.omitPublicKey === undefined) {
      const account = await this.client.getAccount(this.address);
      if (tx.nonce === undefined) tx.nonce = account.nonce;
      // Send the key only until the chain has it.
      if (tx.omitPublicKey === undefined) tx.omitPublicKey = account.publicKeyRegistered === true;
    }
    const signedTx = await this.wallet.signTransaction(tx);
    return await this.client.sendTransaction(signedTx);
  }

  async getBalance(): Promise<string> {
    return await this.client.getBalance(this.address);
  }

  get address(): string {
    return this.wallet.address;
  }

  async getNonce(): Promise<number> {
    return await this.client.getNonce(this.address);
  }

  /** Submit a signed governance action (propose / vote) via POST /submit_tx. */
  async submitGovernanceAction(action: Record<string, unknown>): Promise<any> {
    const nonce = await this.getNonce();
    const body = new TextEncoder().encode(JSON.stringify(action));
    return this.sendTransaction({
      data: "0x" + bytesToHex(body),
      gasLimit: intrinsicGas(body),
      chainId: 1,
      nonce,
    });
  }

  async createProposal(req: {
    title: string;
    description?: string;
    proposal_type?: string;
    version?: string;
    hash?: string;
  }): Promise<any> {
    return this.submitGovernanceAction({
      action: "propose",
      title: req.title,
      description: req.description ?? "",
      proposal_type: req.proposal_type,
      version: req.version,
      hash: req.hash,
    });
  }

  /**
   * Register this account as a validator, bonding `stake` wei from its
   * balance. The node that validates must run with this same key: the
   * registration commits to the key's proposer-seed chain.
   */
  async registerValidator(
    stake: string,
    commissionRate: number = 10,
    seedChainLength: number = DEFAULT_SEED_CHAIN_LEN,
  ): Promise<any> {
    return this.submitGovernanceAction({
      action: "register_validator",
      stake,
      commission_rate: commissionRate,
      seed_commitment: seedCommitment(hexToBytes(this.wallet.getPrivateKey()), seedChainLength),
      seed_chain_length: seedChainLength,
    });
  }

  /** Bond `amount` wei from this account to a registered validator. */
  async delegate(validator: string, amount: string): Promise<any> {
    return this.submitGovernanceAction({ action: "delegate", validator, amount });
  }

  /** Start returning `amount` wei delegated to `validator` (pays rewards earned so far). */
  async undelegate(validator: string, amount: string): Promise<any> {
    return this.submitGovernanceAction({ action: "undelegate", validator, amount });
  }

  /** Pay this account's unclaimed delegator rewards (see `GET /delegations/{address}`). */
  async claimRewards(): Promise<any> {
    return this.submitGovernanceAction({ action: "claim_rewards" });
  }

  async vote(proposalId: number, choice: "yes" | "no" | "abstain"): Promise<any> {
    return this.submitGovernanceAction({
      action: "vote",
      proposal_id: proposalId,
      choice,
    });
  }

  async executeProposal(proposalId: number): Promise<any> {
    return this.submitGovernanceAction({
      action: "execute",
      proposal_id: proposalId,
    });
  }

  getClient(): ModularClient {
    return this.client;
  }
}
