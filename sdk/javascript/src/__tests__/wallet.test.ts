import { Wallet, transactionSigningBytes, keyPairFromSeed, mlDsaSign, mlDsaVerify, seedCommitment } from "../wallet";
import { sha256 } from "@noble/hashes/sha256";
import { hexToBytes, bytesToHex } from "@noble/hashes/utils";

describe("Wallet", () => {
  it("should generate a wallet with valid ML-DSA-65 key", () => {
    const wallet = Wallet.generate();
    expect(wallet.address).toMatch(/^0x[a-f0-9]{40}$/);
    expect(wallet.publicKey).toMatch(/^[a-f0-9]{3904}$/);
    expect(wallet.getPrivateKey()).toMatch(/^[a-f0-9]{64}$/);
  });

  it("should derive correct address from public key", () => {
    const wallet = Wallet.generate();
    const expectedHash = sha256(hexToBytes(wallet.publicKey));
    const expectedAddress = "0x" + bytesToHex(expectedHash.slice(-20));
    expect(wallet.address).toBe(expectedAddress);
  });

  it("should sign and verify messages", async () => {
    const wallet = Wallet.generate();
    const message = "Hello, Blockchain!";
    const signature = await wallet.signMessage(message);
    expect(signature).toMatch(/^[a-f0-9]{6618}$/);
    const isValid = Wallet.verifySignature(message, signature, wallet.publicKey);
    expect(isValid).toBe(true);
  });

  it("should sign transactions", async () => {
    const wallet = Wallet.generate();
    const tx = await wallet.signTransaction({
      to: "0x1234567890abcdef1234567890abcdef12345678",
      value: 1000,
      nonce: 0,
      chainId: 1,
    });

    expect(tx.sender).toBe(wallet.address);
    expect(tx.signature).toMatch(/^0x[a-f0-9]{6618}$/);
    expect(tx.value).toBe("1000");
    expect(tx.nonce).toBe(0);
    expect(tx.payload).toBe("0x");
    expect(tx.to).toBe("0x1234567890abcdef1234567890abcdef12345678");
  });

  it("should create wallet from private key", () => {
    const wallet1 = Wallet.generate();
    const privKey = wallet1.getPrivateKey();
    const wallet2 = Wallet.fromPrivateKey(privKey);
    expect(wallet2.address).toBe(wallet1.address);
    expect(wallet2.publicKey).toBe(wallet1.publicKey);
  });

  it("should handle 0x-prefixed private keys", () => {
    const wallet1 = Wallet.generate();
    const privKey = "0x" + wallet1.getPrivateKey();
    const wallet2 = Wallet.fromPrivateKey(privKey);
    expect(wallet2.address).toBe(wallet1.address);
  });

  it("should sign transaction with data payload", async () => {
    const wallet = Wallet.generate();
    const tx = await wallet.signTransaction({
      data: "0xdeadbeef",
      gasLimit: 50000,
      maxFeePerGas: 2000000000,
      maxPriorityFeePerGas: 500000000,
      chainId: 1,
    });

    expect(tx.payload).toBe("0xdeadbeef");
    expect(tx.gasLimit).toBe(50000);
    expect(tx.maxFeePerGas).toBe(2000000000);
    expect(tx.maxPriorityFeePerGas).toBe(500000000);
    expect(tx.signature).toMatch(/^0x[a-f0-9]{6618}$/);
  });

  it("matches the node's canonical tx hash (shared vector with Rust)", () => {
    const bytes = transactionSigningBytes({
      sender: new Uint8Array(20).fill(0x11),
      nonce: 7,
      publicKey: new Uint8Array(32).fill(0x22),
      payload: Uint8Array.of(1, 2, 3),
      gasLimit: 21000,
      maxFeePerGas: 1000000000,
      maxPriorityFeePerGas: 100000000,
      chainId: 1,
      to: new Uint8Array(20).fill(0x33),
      value: 5,
    });
    expect(bytesToHex(sha256(bytes))).toBe(
      "b136134930785e6d01a1b5a59bd1b812ef7e21d5bcd99eaf5f4eb09d87f9d381",
    );
  });

  it("signs with its public key and the signature verifies over the hash", async () => {
    const wallet = Wallet.generate();
    const tx = await wallet.signTransaction({ to: "0x" + "ab".repeat(20), value: 1, chainId: 1 });
    expect(tx.publicKey).toBe("0x" + wallet.publicKey);
    const ok = mlDsaVerify(
      hexToBytes(wallet.publicKey),
      hexToBytes(tx.hash!.slice(2)),
      hexToBytes(tx.signature.slice(2)),
    );
    expect(ok).toBe(true);
  });

  // Shared with the Rust side (pqprobe / common::crypto): the same seed gives
  // the same key, and signing is byte-identical.
  it("matches the node's ML-DSA keys and signatures", () => {
    const { publicKey, secretKey } = keyPairFromSeed(new Uint8Array(32).fill(7));
    expect(bytesToHex(sha256(publicKey))).toBe(
      "d3a1e51ecf491b79ca7691bd269271f8d8e8d94313a6abcc6c8ae8bc34b5f9aa",
    );
    const sig = mlDsaSign(secretKey, new TextEncoder().encode("nebula"));
    expect(bytesToHex(sha256(sig))).toBe(
      "aca02ddc97c3d3e90f757172637506c848cd8de0d8b3282d36e4600edf793b72",
    );
  });

  it("computes the same seed commitment as the node", () => {
    expect(seedCommitment(new Uint8Array(32).fill(1), 16)).toBe(SEED_VECTOR);
  });
});

const SEED_VECTOR = "a49bea66d17afd1b8cc748e3171d4187dc5a7c85542fef2e30f047431354c1c2";
