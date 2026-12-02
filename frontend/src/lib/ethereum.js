import {
  createPublicClient,
  createWalletClient,
  custom,
  http,
  parseEther,
  encodeFunctionData,
  padHex,
  toHex,
} from 'viem'
import { privateKeyToAccount } from 'viem/accounts'
import { mainnet, sepolia, hardhat } from 'viem/chains'
import { adminHeaders, getApiUrl } from './chain.js'

export const BRIDGE_ABI = [
  {
    name: 'lockTokens',
    type: 'function',
    stateMutability: 'payable',
    inputs: [
      { name: 'token', type: 'address' },
      { name: 'amount', type: 'uint256' },
      { name: 'recipient', type: 'bytes32' },
    ],
    outputs: [{ name: 'messageId', type: 'uint64' }],
  },
  {
    name: 'nextMessageId',
    type: 'function',
    stateMutability: 'view',
    inputs: [],
    outputs: [{ type: 'uint64' }],
  },
]

const STORAGE = {
  ethRpc: 'nebula_eth_rpc_url',
  bridge: 'nebula_eth_bridge_address',
}

export function getEthRpcUrl() {
  return localStorage.getItem(STORAGE.ethRpc) || import.meta.env.VITE_ETH_RPC_URL || 'http://127.0.0.1:9545'
}

export function setEthRpcUrl(url) {
  localStorage.setItem(STORAGE.ethRpc, url)
}

export function getBridgeAddress() {
  return localStorage.getItem(STORAGE.bridge) || import.meta.env.VITE_BRIDGE_ADDRESS || ''
}

export function setBridgeAddress(addr) {
  localStorage.setItem(STORAGE.bridge, addr)
}

/** Load auto-generated config from /bridge-config.json (written by deploy-bridge.sh) */
export async function loadBridgeConfig() {
  try {
    const r = await window.fetch('/bridge-config.json')
    if (!r.ok) return null
    const cfg = await r.json()
    if (cfg.ethRpcUrl) setEthRpcUrl(cfg.ethRpcUrl)
    if (cfg.bridge) setBridgeAddress(cfg.bridge)
    return cfg
  } catch {
    return null
  }
}

function chainForRpc(rpcUrl, chainId) {
  if (chainId === 31337 || chainId === 1337) {
    return {
      ...hardhat,
      id: chainId || 31337,
      rpcUrls: { default: { http: [rpcUrl] } },
    }
  }
  if (chainId === 11155111) return sepolia
  return { ...mainnet, rpcUrls: { default: { http: [rpcUrl] } } }
}

export function createEthPublicClient(rpcUrl = getEthRpcUrl(), chainId) {
  const chain = chainForRpc(rpcUrl, chainId)
  return createPublicClient({ chain, transport: http(rpcUrl) })
}

export async function connectMetaMask() {
  if (!window.ethereum) throw new Error('MetaMask not installed')
  const accounts = await window.ethereum.request({ method: 'eth_requestAccounts' })
  const chainIdHex = await window.ethereum.request({ method: 'eth_chainId' })
  const chainId = parseInt(chainIdHex, 16)
  const rpcUrl = getEthRpcUrl()
  const chain = chainForRpc(rpcUrl, chainId)
  const walletClient = createWalletClient({
    chain,
    transport: custom(window.ethereum),
    account: accounts[0],
  })
  return { address: accounts[0], chainId, walletClient, account: accounts[0] }
}

// Hardhat's first default account. Its key is published in Hardhat's docs and
// funds only local test chains; it is offered only for a localhost ETH RPC.
const HARDHAT_DEV_KEY = '0xac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80'

export function isLocalEthRpc(rpcUrl = getEthRpcUrl()) {
  return /^https?:\/\/(localhost|127\.0\.0\.1)(:\d+)?(\/|$)/.test(rpcUrl || '')
}

/** Sign with Hardhat's dev account (no browser wallet needed on a local chain). */
export async function connectLocalDevAccount() {
  const rpcUrl = getEthRpcUrl()
  if (!isLocalEthRpc(rpcUrl)) throw new Error('The dev account is only for a local Ethereum RPC')
  const chainId = await createPublicClient({ transport: http(rpcUrl) }).getChainId()
  const account = privateKeyToAccount(HARDHAT_DEV_KEY)
  const walletClient = createWalletClient({ account, chain: chainForRpc(rpcUrl, chainId), transport: http(rpcUrl) })
  return { address: account.address, chainId, walletClient, account }
}

export function nebulaAddressToBytes32(addr) {
  const clean = addr.replace(/^0x/, '').toLowerCase().padStart(64, '0')
  return padHex(`0x${clean}`, { size: 32 })
}

export async function lockEthOnBridge({ bridgeAddress, amountEth, recipientNebula, walletClient, account }) {
  if (!bridgeAddress) throw new Error('Set Bridge.sol contract address')
  const data = encodeFunctionData({
    abi: BRIDGE_ABI,
    functionName: 'lockTokens',
    args: ['0x0000000000000000000000000000000000000000', parseEther(String(amountEth)), nebulaAddressToBytes32(recipientNebula)],
  })
  const hash = await walletClient.sendTransaction({
    account,
    to: bridgeAddress,
    value: parseEther(String(amountEth)),
    data,
  })
  return hash
}

export async function waitEthReceipt(publicClient, hash) {
  return publicClient.waitForTransactionReceipt({ hash })
}

export async function fetchEthBlockNumber(rpcUrl) {
  const client = createEthPublicClient(rpcUrl)
  return client.getBlockNumber()
}

export async function requestNebulaMint({ recipient, amount, ethTxHash }) {
  const base = getApiUrl()
  const r = await window.fetch(`${base}/bridge/mint`, {
    method: 'POST',
    headers: adminHeaders(),
    body: JSON.stringify({
      recipient,
      amount: amount?.toString(),
      eth_tx_hash: ethTxHash,
    }),
  })
  const d = await r.json()
  if (d.error) throw new Error(d.error)
  return d
}

export async function fetchBridgeStatus() {
  const base = getApiUrl()
  const r = await window.fetch(`${base}/bridge/status`)
  if (!r.ok) throw new Error('Bridge status unavailable')
  return r.json()
}

// keccak256("TokensLocked(uint64,address,address,uint256,bytes32)")
const TOKENS_LOCKED_TOPIC = '0x1b3a88149ad03e75e48758d7d1b76a639a6883d27b6949badde69a6033bd90de'

/** The bridge `messageId`s of the locks in one Ethereum transaction. */
export async function lockMessageIds(ethTxHash, rpcUrl = getEthRpcUrl(), bridge = getBridgeAddress()) {
  const receipt = await createEthPublicClient(rpcUrl).getTransactionReceipt({ hash: ethTxHash })
  return (receipt.logs || [])
    .filter((l) => (!bridge || l.address.toLowerCase() === bridge.toLowerCase())
      && l.topics?.[0]?.toLowerCase() === TOKENS_LOCKED_TOPIC)
    .map((l) => BigInt(l.topics[1]).toString())
}

/** Relayer attestations pooled on the node for the (first) lock of an Ethereum tx. */
export async function fetchLockAttestations(ethTxHash) {
  const [id] = await lockMessageIds(ethTxHash)
  if (id === undefined) throw new Error('No bridge lock in this transaction')
  const base = getApiUrl()
  const r = await window.fetch(`${base}/bridge/attestations/${id}`)
  if (!r.ok) throw new Error('Attestation status unavailable')
  return r.json()
}

/** Unlock requests recorded on Nebula by bridge_burn transactions. */
export async function fetchBridgeBurns(from = 1, limit = 500) {
  const base = getApiUrl()
  const r = await window.fetch(`${base}/bridge/burns?from=${from}&limit=${limit}`)
  if (!r.ok) throw new Error('Bridge burns unavailable')
  return r.json()
}

/** Add or switch MetaMask / EIP-1193 wallet to the Nebula (NBL) network. */
export async function addAndSwitchNebulaChain(chainIdDec = 1) {
  if (!window.ethereum) throw new Error('MetaMask or an EIP-1193 wallet is not installed')
  const chainIdHex = '0x' + Number(chainIdDec).toString(16)
  const rpcUrl = getApiUrl()
  try {
    await window.ethereum.request({
      method: 'wallet_addEthereumChain',
      params: [
        {
          chainId: chainIdHex,
          chainName: 'Nebula Blockchain',
          nativeCurrency: { name: 'Nebula', symbol: 'NBL', decimals: 18 },
          rpcUrls: [rpcUrl],
          blockExplorerUrls: [`${window.location.origin}/explorer`],
        },
      ],
    })
  } catch (err) {
    if (err?.code === 4902 || /already/i.test(err?.message || '')) {
      await window.ethereum.request({
        method: 'wallet_switchEthereumChain',
        params: [{ chainId: chainIdHex }],
      })
    } else {
      throw err
    }
  }
  return { chainId: chainIdDec, rpcUrl }
}
