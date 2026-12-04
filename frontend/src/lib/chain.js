import { ml_dsa65 } from '@noble/post-quantum/ml-dsa'
import { sha256 as nobleSha256 } from '@noble/hashes/sha256'

/**
 * Keys are ML-DSA-65 (NIST FIPS 204, post-quantum). A private key is stored
 * as its 32-byte seed (64 hex chars); the 1,952-byte public key and the
 * signing key are derived from it. A legacy 64-byte Ed25519 secret key is
 * read through its first 32 bytes (its seed), which gives a new ML-DSA key
 * and so a new address.
 */
export function keyPairFromPriv(privHex) {
  let seed = fromHex(privHex)
  if (seed.length === 64) seed = seed.slice(0, 32)
  if (seed.length !== 32) throw new Error('a private key is 32 bytes (64 hex characters)')
  const { publicKey, secretKey } = ml_dsa65.keygen(seed)
  return { seed, publicKey, secretKey }
}

export function generateKeyPair() {
  const seed = crypto.getRandomValues(new Uint8Array(32))
  const { publicKey, secretKey } = ml_dsa65.keygen(seed)
  return { seed, publicKey, secretKey }
}

/** The 20-byte address of a public key: last 20 bytes of SHA-256(key), 0x-hex. */
export function addressOfPublicKey(publicKey) {
  return '0x' + toHex(nobleSha256(publicKey).slice(-20))
}

/** Key pair, public key hex and address of a stored private key (seed). */
export function accountFromPriv(privHex) {
  const keyPair = keyPairFromPriv(privHex)
  return { keyPair, pub: toHex(keyPair.publicKey), addr: addressOfPublicKey(keyPair.publicKey) }
}

const SEED_SECRET_DOMAIN = new TextEncoder().encode('NEBULA_REVEAL_SECRET_V1')
const SEED_STEP_DOMAIN = new TextEncoder().encode('NEBULA_REVEAL_STEP_V1')
export const DEFAULT_SEED_CHAIN_LEN = 1 << 22

/**
 * Anchor of a validator's proposer-seed hash chain, as the node's
 * `key-info` prints it. Hashes `length` times (a few seconds by default).
 */
export function seedCommitment(keySeed, length = DEFAULT_SEED_CHAIN_LEN) {
  const start = new Uint8Array(SEED_SECRET_DOMAIN.length + 40)
  start.set(SEED_SECRET_DOMAIN)
  start.set(keySeed, SEED_SECRET_DOMAIN.length)
  let x = nobleSha256(start)
  const buf = new Uint8Array(SEED_STEP_DOMAIN.length + 32)
  buf.set(SEED_STEP_DOMAIN)
  for (let i = 0; i < length; i++) {
    buf.set(x, SEED_STEP_DOMAIN.length)
    x = nobleSha256(buf)
  }
  return toHex(x)
}

/** ML-DSA-65 signature, empty context, deterministic: identical to the node's signer. */
export function signBytes(msg, keyPair) {
  const prefixed = new Uint8Array(2 + msg.length)
  prefixed.set(msg, 2)
  return ml_dsa65.internal.sign(keyPair.secretKey, prefixed, new Uint8Array(32))
}

export const getApiUrl = () =>
  localStorage.getItem('nebula_rpc_url') || import.meta.env.VITE_NEBULA_RPC || 'http://localhost:8545'

export const toHex = (buf) =>
  Array.from(new Uint8Array(buf)).map((b) => b.toString(16).padStart(2, '0')).join('')

export const fromHex = (hex) => {
  const clean = (hex || '').replace(/^0x/, '')
  const b = new Uint8Array(clean.length / 2)
  for (let i = 0; i < clean.length; i += 2) b[i / 2] = parseInt(clean.substr(i, 2), 16)
  return b
}

export const padAddr = (addr) => (addr || '').replace(/^0x/, '').toLowerCase().padStart(64, '0')

export const weiToNbl = (wei) => {
  const n = String(wei ?? '0')
  if (n === '0') return '0.0000'
  const p = n.padStart(19, '0')
  return (p.slice(0, -18) || '0') + '.' + p.slice(-18, -14)
}

export const nblToWei = (nbl) => {
  const parts = String(nbl).split('.')
  const whole = parts[0] || '0'
  const frac = (parts[1] || '').padEnd(18, '0').slice(0, 18)
  return BigInt(whole) * 10n ** 18n + BigInt(frac || '0')
}

export const shorten = (s, a = 8, b = 6) =>
  s && s.length > a + b ? `${s.slice(0, a)}…${s.slice(-b)}` : s || '--'

export const decodeUint256 = (hex) => {
  if (!hex || hex === '0x') return 0n
  const clean = hex.replace(/^0x/, '')
  if (!clean) return 0n
  return BigInt('0x' + clean.slice(-64))
}

const sha256 = async (data) => new Uint8Array(await crypto.subtle.digest('SHA-256', data))

export async function deriveAddress(pubBytes) {
  const hash = await sha256(pubBytes)
  return toHex(hash.slice(-20))
}

export async function hashAddress(label) {
  const hash = await sha256(new TextEncoder().encode(label))
  return '0x' + toHex(hash.slice(0, 20))
}

export const DEFI_POOL = () => hashAddress('nebula-defi-pool-v1')

export const BRIDGE_TOKENS = [
  { symbol: 'USDC', decimals: 6, eth: '0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48' },
  { symbol: 'USDT', decimals: 6, eth: '0xdAC17F958D2ee523a2206206994597C13D831ec7' },
  { symbol: 'ETH', decimals: 18, eth: '0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2' },
]

export async function mappedBridgeToken(ethAddress) {
  const hash = await sha256(new TextEncoder().encode('nebula-bridge-token-v1:' + ethAddress.toLowerCase()))
  return '0x' + toHex(hash.slice(0, 20))
}

export const CONTRACTS_KEY = 'nebula_deployed_contracts'

export function loadSavedContracts() {
  try {
    return JSON.parse(localStorage.getItem(CONTRACTS_KEY) || '[]')
  } catch {
    return []
  }
}

export function saveContract(entry) {
  const list = loadSavedContracts().filter((c) => c.address !== entry.address)
  list.unshift({ ...entry, savedAt: Date.now() })
  localStorage.setItem(CONTRACTS_KEY, JSON.stringify(list.slice(0, 50)))
}

/**
 * Headers for dev-mode admin routes (validator register, bridge mint, …).
 * Nodes started with NODE_API_ADMIN_TOKEN require it; set it in the browser via
 * localStorage.setItem('nebula_admin_token', '<token>').
 */
export function adminHeaders() {
  const token = localStorage.getItem('nebula_admin_token')
  return {
    'Content-Type': 'application/json',
    ...(token ? { Authorization: `Bearer ${token}` } : {}),
  }
}

export async function fetchJson(path, opts) {
  const r = await window.fetch(`${getApiUrl()}${path}`, opts)
  if (!r.ok) throw new Error(await r.text())
  const ct = r.headers.get('content-type') || ''
  if (ct.includes('json')) return r.json()
  return r.text()
}

export async function fetchBalance(address) {
  const d = await fetchJson(`/balance/${address.replace(/^0x/, '')}`)
  return { balance: d.balance, nonce: d.nonce ?? 0, publicKeyRegistered: d.public_key_registered === true }
}

export async function fetchStatus() {
  return fetchJson('/status')
}

export async function fetchGasPrice() {
  return fetchJson('/gas_price')
}

export async function fetchTxHistory(address, limit = 50) {
  return fetchJson(`/txs/${address.replace(/^0x/, '')}?limit=${limit}`)
}

export async function callContract(from, to, data, value = '0') {
  return fetchJson('/call_contract', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ from, to, data, value }),
  })
}

export async function estimateGas(from, to, data, value = '0') {
  return fetchJson('/estimate_gas', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ from, to, data, value }),
  })
}

export function loadWalletKeyPair() {
  const priv = localStorage.getItem('nebula_wallet_priv')
  if (!priv) return null
  try {
    return keyPairFromPriv(priv)
  } catch {
    return null
  }
}

export function walletAddress() {
  const a = localStorage.getItem('nebula_wallet_addr') || ''
  return a ? (a.startsWith('0x') ? a : '0x' + a) : ''
}

const u64le = (v) => {
  const b = new Uint8Array(8)
  new DataView(b.buffer).setBigUint64(0, BigInt(v), true)
  return b
}

/** 16-byte little-endian u128 (tx `value`, in wei). */
const u128le = (v) => {
  const n = BigInt(v)
  const b = new Uint8Array(16)
  const view = new DataView(b.buffer)
  view.setBigUint64(0, n & 0xffffffffffffffffn, true)
  view.setBigUint64(8, n >> 64n, true)
  return b
}

const concatBytes = (parts) => {
  const out = new Uint8Array(parts.reduce((n, p) => n + p.length, 0))
  let off = 0
  for (const p of parts) {
    out.set(p, off)
    off += p.length
  }
  return out
}

const TX_DOMAIN = new TextEncoder().encode('NEBULA_TX_V3')

/**
 * Canonical tx hash — must match Rust `Transaction::hash` (common/src/types.rs):
 * domain tag, length-prefixed payload, and presence tags on chain_id / to.
 */
export async function txHash(tx) {
  const payload = new Uint8Array(tx.payload || [])
  const hasTo = Array.isArray(tx.to) ? tx.to.length > 0 : !!tx.to
  return sha256(
    concatBytes([
      TX_DOMAIN,
      new Uint8Array(tx.sender.slice(0, 20)),
      u64le(tx.nonce),
      u64le((tx.public_key || []).length),
      new Uint8Array(tx.public_key),
      u64le(payload.length),
      payload,
      u64le(tx.gas_limit),
      u64le(tx.max_fee_per_gas),
      u64le(tx.max_priority_fee_per_gas),
      tx.chain_id != null ? concatBytes([Uint8Array.of(1), u64le(tx.chain_id)]) : Uint8Array.of(0),
      hasTo ? concatBytes([Uint8Array.of(1), new Uint8Array(tx.to.slice(0, 20))]) : Uint8Array.of(0),
      u128le(tx.value),
    ]),
  )
}

/**
 * Attach the signer's public key and an ML-DSA-65 signature over `txHash(tx)`.
 * With `omitPublicKey` the 1,952-byte key is left out: only once an earlier
 * transaction put it on-chain (`fetchBalance(...).publicKeyRegistered`).
 */
export async function signTx(tx, keyPair, omitPublicKey = false) {
  tx.public_key = omitPublicKey ? [] : Array.from(keyPair.publicKey)
  const msg = await txHash(tx)
  tx.signature = Array.from(signBytes(msg, keyPair))
  return tx
}

export async function buildSignedDeployTx({ keyPair, from, bytecodeHex, nonce, gasLimit = 500000, chainId = 1 }) {
  const tx = {
    sender: Array.from(fromHex(from.replace(/^0x/, ''))),
    to: null,
    nonce,
    value: 0,
    gas_limit: gasLimit,
    max_fee_per_gas: 1e9,
    max_priority_fee_per_gas: 1e9,
    payload: Array.from(fromHex(String(bytecodeHex).replace(/^0x/, ''))),
    chain_id: chainId,
    signature: [],
  }
  return signTx(tx, keyPair)
}

export async function submitDeployTx(tx) {
  const r = await window.fetch(`${getApiUrl()}/submit_tx`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(tx),
  })
  const text = await r.text()
  return parseSubmitTxResponse(text, r.ok)
}

/**
 * Intrinsic gas the node charges every transaction (21000 + 16 per non-zero
 * and 4 per zero payload byte). A gas limit below it is rejected.
 */
/**
 * Exact token amount (decimal string, 18 decimals) to wei, as a decimal
 * string. Floats lose precision past ~9e15 wei, so never use parseFloat.
 */
export function toWei(amount) {
  const s = String(amount).trim()
  if (!/^\d*\.?\d*$/.test(s) || s === '' || s === '.') throw new Error(`Invalid amount: ${amount}`)
  const [whole, frac = ''] = s.split('.')
  if (frac.length > 18) throw new Error('At most 18 decimal places')
  return (BigInt(whole || '0') * 10n ** 18n + BigInt((frac + '0'.repeat(18)).slice(0, 18))).toString()
}

export function intrinsicGas(payload) {
  let gas = 21000;
  for (const b of payload) gas += b === 0 ? 4 : 16;
  return gas;
}

export async function buildSignedTx({ from, to, valueWei, payload = [], gasLimit, chainId = 1 }) {
  const kp = loadWalletKeyPair()
  if (!kp) throw new Error('No wallet — create one on /wallet')
  const { nonce, publicKeyRegistered } = await fetchBalance(from)
  const bytes = Array.isArray(payload) ? payload : Array.from(fromHex(String(payload).replace(/^0x/, '')))
  const tx = {
    sender: Array.from(fromHex(from.replace(/^0x/, ''))),
    to: to ? Array.from(fromHex(to.replace(/^0x/, ''))) : null,
    nonce,
    // Decimal string: exact for any u128 amount (JS numbers are not).
    value: BigInt(valueWei).toString(),
    gas_limit: gasLimit ?? intrinsicGas(bytes),
    max_fee_per_gas: 1e9,
    max_priority_fee_per_gas: 1e9,
    payload: bytes,
    chain_id: chainId,
    signature: [],
  }
  return signTx(tx, kp, publicKeyRegistered)
}

export function receiptStatus(receipt) {
  if (!receipt) return 'pending'
  if (receipt.success === true) return 'confirmed'
  if (receipt.success === false) return 'failed'
  return 'failed'
}

export function parseSubmitTxResponse(text, ok = true) {
  let data
  try {
    data = JSON.parse(text)
  } catch {
    if (!ok) throw new Error(text)
    const hash = text.replace(/^"|"$/g, '')
    if (!hash) throw new Error('Empty response from submit_tx')
    return { status: 'success', hash }
  }
  if (data.status?.includes('already in mempool')) {
    return { status: data.status, hash: data.hash || '', alreadyPending: true }
  }
  if (data.status?.startsWith('error')) throw new Error(data.status)
  if (!ok) throw new Error(data.status || text)
  if (!data.hash) throw new Error(data.status || 'No transaction hash returned')
  return data
}

export async function submitTx(tx) {
  const r = await window.fetch(`${getApiUrl()}/submit_tx`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(tx),
  })
  const text = await r.text()
  const data = parseSubmitTxResponse(text, r.ok)
  return data.hash
}

export async function signAndSubmit(opts) {
  const tx = await buildSignedTx(opts)
  const hash = await submitTx(tx)
  return { hash, tx }
}

export async function waitForReceipt(hash, attempts = 12, delayMs = 2500) {
  for (let i = 0; i < attempts; i++) {
    try {
      const d = await fetchJson(`/tx/${hash.replace(/^0x/, '')}`)
      if (d.receipt) return d.receipt
    } catch {
      /* retry */
    }
    await new Promise((r) => setTimeout(r, delayMs))
  }
  return null
}

// ERC20 / ERC721 calldata helpers
export const SELECTORS = {
  balanceOf: '0x70a08231',
  totalSupply: '0x18160ddd',
  transfer: '0xa9059cbb',
  approve: '0x095ea7b3',
  mint: '0x40c10f19',
  ownerOf: '0x6352211e',
  transferFrom: '0x23b872dd',
}

export function encodeBalanceOf(holder) {
  return SELECTORS.balanceOf + padAddr(holder)
}

export function encodeTransfer(to, amountWei) {
  return SELECTORS.transfer + padAddr(to) + amountWei.toString(16).padStart(64, '0')
}

export function encodeApprove(spender, amountWei) {
  return SELECTORS.approve + padAddr(spender) + amountWei.toString(16).padStart(64, '0')
}

export function encodeMint(to, tokenId) {
  return SELECTORS.mint + padAddr(to) + BigInt(tokenId).toString(16).padStart(64, '0')
}

export function encodeOwnerOf(tokenId) {
  return SELECTORS.ownerOf + BigInt(tokenId).toString(16).padStart(64, '0')
}

export function encodeTransferFrom(from, to, tokenId) {
  return SELECTORS.transferFrom + padAddr(from) + padAddr(to) + BigInt(tokenId).toString(16).padStart(64, '0')
}

/**
 * `bridge_burn` payload: burns the transaction's value on Nebula and records
 * an unlock to `ethRecipient` that the relayers confirm on Bridge.sol.
 */
export function encodeBridgeBurnPayload(ethRecipient) {
  const text = JSON.stringify({ action: 'bridge_burn', eth_recipient: ethRecipient })
  return Array.from(new TextEncoder().encode(text))
}

export async function scanDeployedContracts() {
  const saved = loadSavedContracts()
  const byAddr = new Map(saved.map((c) => [c.address.toLowerCase(), c]))
  const viewer = walletAddress()
  if (!viewer) return Array.from(byAddr.values())
  try {
    const hist = await fetchTxHistory(viewer, 50)
    for (const tx of hist.transactions || []) {
      if (!tx.is_contract_creation) continue
      try {
        const rec = await fetchJson(`/tx/${tx.hash.replace(/^0x/, '')}`)
        const raw = rec.receipt?.contract_address || rec.receipt?.created_address
        if (!raw) continue
        const full = String(raw).startsWith('0x') ? String(raw) : `0x${raw}`
        if (!byAddr.has(full.toLowerCase())) {
          byAddr.set(full.toLowerCase(), {
            address: full,
            type: 'unknown',
            name: `Contract block ${tx.block_height}`,
            blockHeight: tx.block_height,
            txHash: tx.hash,
          })
        }
      } catch {
        /* receipt pending */
      }
    }
  } catch {
    /* offline */
  }
  return Array.from(byAddr.values())
}

export async function erc20Balance(contract, holder) {
  const res = await callContract(holder, contract, encodeBalanceOf(holder))
  if (!res.success) return 0n
  return decodeUint256(res.result)
}

export async function nftOwner(contract, tokenId, from) {
  const res = await callContract(from || walletAddress(), contract, encodeOwnerOf(tokenId))
  if (!res.success) return null
  const raw = res.result.replace(/^0x/, '')
  if (raw.length < 40) return null
  return '0x' + raw.slice(-40)
}

export async function loadNftsFromChain(contract, viewer, extraIds = []) {
  if (!contract) return []
  const caller = viewer || walletAddress() || '0x0000000000000000000000000000000000000001'
  let maxId = 50
  try {
    const sup = await callContract(caller, contract, SELECTORS.totalSupply)
    if (sup.success && sup.result) {
      const total = Number(decodeUint256(sup.result))
      if (Number.isFinite(total) && total > 0) {
        maxId = Math.min(Math.max(total + 10, 50), 200)
      }
    }
  } catch {
    /* contract may not implement totalSupply */
  }

  const ids = new Set()
  for (let id = 1; id <= maxId; id++) ids.add(id)
  for (const id of extraIds) {
    const n = Number(id)
    if (Number.isFinite(n) && n >= 0) ids.add(n)
  }

  const allIds = Array.from(ids).sort((a, b) => a - b)
  const nfts = []
  const BATCH = 10
  for (let i = 0; i < allIds.length; i += BATCH) {
    const chunk = allIds.slice(i, i + BATCH)
    const owners = await Promise.all(
      chunk.map((id) => nftOwner(contract, id, caller).catch(() => null)),
    )
    for (let j = 0; j < chunk.length; j++) {
      const owner = owners[j]
      if (owner && owner.toLowerCase() !== '0x' + '0'.repeat(40)) {
        nfts.push({ tokenId: chunk[j], owner, contract, name: `Token #${chunk[j]}` })
      }
    }
  }
  return nfts
}

/** Constant-product AMM quote (x·y=k). Fee in basis points (default 30 = 0.3%). */
export function ammQuoteAmountOut(reserveIn, reserveOut, amountIn, feeBps = 30) {
  const rin = BigInt(reserveIn)
  const rout = BigInt(reserveOut)
  const ain = BigInt(amountIn)
  if (rin <= 0n || rout <= 0n || ain <= 0n) return 0n
  const feeDenom = 10000n - BigInt(feeBps)
  const amountInWithFee = (ain * feeDenom) / 10000n
  return (amountInWithFee * rout) / (rin + amountInWithFee)
}

export async function submitUserOperation(op) {
  const r = await window.fetch(`${getApiUrl()}/submit_user_operation`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(op),
  })
  return r.json()
}

export async function fetchPendingUserOps() {
  const r = await window.fetch(`${getApiUrl()}/user_operations/pending`)
  if (!r.ok) return 0
  const d = await r.json()
  return d.pending ?? 0
}

export async function mevCommit({ txHash, secret, sender, nonce }) {
  const r = await window.fetch(`${getApiUrl()}/mev/commit`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      tx_hash: txHash.startsWith('0x') ? txHash : `0x${txHash}`,
      secret: secret.startsWith('0x') ? secret : `0x${secret}`,
      sender,
      nonce,
    }),
  })
  const d = await r.json()
  if (d.commitment && !d.commitment.startsWith('0x')) d.commitment = `0x${d.commitment}`
  return d
}

export async function mevReveal({ transaction, secret, commitment }) {
  const r = await window.fetch(`${getApiUrl()}/mev/reveal`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      transaction,
      secret: secret.startsWith('0x') ? secret : `0x${secret}`,
      commitment: commitment.startsWith('0x') ? commitment : `0x${commitment}`,
    }),
  })
  return r.json()
}
