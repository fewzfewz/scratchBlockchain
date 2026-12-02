#!/usr/bin/env node
/**
 * Nebula → Ethereum relayer: reads the unlock requests Nebula consensus
 * recorded for `bridge_burn` transactions (GET /bridge/burns) and confirms
 * each on Bridge.sol with this relayer's key (`confirmUnlock`). The
 * confirmation that reaches the contract's threshold pays out, so relayers
 * run independently and never exchange signatures.
 *
 * Point each relayer at a Nebula node it trusts (ideally its own): the
 * burns it confirms are only as good as that node's view of the chain.
 *
 * Env:
 *   NEBULA_RPC_URL      — default http://localhost:8545
 *   ETH_RPC_URL         — Ethereum JSON-RPC
 *   ETH_BRIDGE_ADDRESS  — deployed Bridge.sol
 *   RELAYER_PRIVATE_KEY — this relayer's Ethereum key (RELAYER_PRIVATE_KEYS,
 *                         comma-separated, runs several relayers: dev only)
 *   RELAYER_STATE_FILE  — where the next burn id is saved
 *   BRIDGE_DEPLOY_OUT   — optional path to bridge-deployment.json
 */
const fs = require('fs');
const path = require('path');
const { ethers } = require('ethers');
const { buildMessageFromBurn, hashBridgeMessage } = require('./lib/bridge-message');

const NEBULA_RPC = process.env.NEBULA_RPC_URL || 'http://localhost:8545';
const POLL_MS = Number(process.env.RELAYER_POLL_MS || 5000);
const STATE_FILE =
  process.env.RELAYER_STATE_FILE || path.join(__dirname, '../.eth-relayer-state.json');

function loadConfig() {
  const deployPath =
    process.env.BRIDGE_DEPLOY_OUT ||
    path.join(__dirname, '../../deployment/local/configs/bridge-deployment.json');
  if (fs.existsSync(deployPath)) {
    return JSON.parse(fs.readFileSync(deployPath, 'utf8'));
  }
  return {};
}

function loadState() {
  try {
    return JSON.parse(fs.readFileSync(STATE_FILE, 'utf8'));
  } catch {
    return { nextBurnId: 1 };
  }
}

function saveState(state) {
  const tmp = `${STATE_FILE}.tmp`;
  fs.writeFileSync(tmp, JSON.stringify(state));
  fs.renameSync(tmp, STATE_FILE);
}

async function fetchJson(url, opts) {
  const res = await fetch(url, opts);
  const text = await res.text();
  try {
    return JSON.parse(text);
  } catch {
    throw new Error(text);
  }
}

/** Confirm every recorded burn from state.nextBurnId on. */
async function processBurns(ctx, state) {
  const data = await fetchJson(`${NEBULA_RPC}/bridge/burns?from=${state.nextBurnId}&limit=100`);
  for (const burn of data.burns || []) {
    const msg = buildMessageFromBurn(burn, ctx.nebulaChainId, ctx.ethChainId);
    if (await ctx.bridge.isProcessed(msg.id)) {
      state.nextBurnId = burn.id + 1;
      continue;
    }
    const hash = hashBridgeMessage(msg, ctx.bridgeAddr, ctx.ethChainId);
    let pending = false;
    for (const wallet of ctx.wallets) {
      if (await ctx.bridge.confirmedBy(hash, wallet.address)) continue;
      try {
        const tx = await ctx.bridge.connect(wallet).confirmUnlock(msg);
        const receipt = await tx.wait();
        console.log(
          `[relayer] ${wallet.address.slice(0, 10)} confirmed burn #${burn.id} ` +
            `(${burn.amount} wei → ${burn.eth_recipient}) in ${receipt.hash}`,
        );
      } catch (e) {
        // Paused, rate-limited or not yet funded: retry on the next poll.
        console.error(`[relayer] burn #${burn.id}:`, e.shortMessage || e.message || e);
        pending = true;
      }
    }
    if (pending) break;
    state.nextBurnId = burn.id + 1;
  }
  saveState(state);
}

async function main() {
  const cfg = loadConfig();
  const ethRpc = process.env.ETH_RPC_URL || cfg.ethRpcUrl;
  const bridgeAddr = process.env.ETH_BRIDGE_ADDRESS || cfg.bridge;
  if (!ethRpc || !bridgeAddr) {
    console.error('Set ETH_RPC_URL and ETH_BRIDGE_ADDRESS (or bridge-deployment.json)');
    process.exit(1);
  }

  const keys = (process.env.RELAYER_PRIVATE_KEY || process.env.RELAYER_PRIVATE_KEYS || '')
    .split(',')
    .map((k) => k.trim())
    .filter(Boolean);
  if (keys.length === 0) {
    console.error('Set RELAYER_PRIVATE_KEY');
    process.exit(1);
  }

  const ethProvider = new ethers.JsonRpcProvider(ethRpc);
  const wallets = keys.map((k) => new ethers.Wallet(k, ethProvider));
  const artifact = JSON.parse(
    fs.readFileSync(
      path.join(__dirname, '../artifacts/contracts/Bridge.sol/Bridge.json'),
      'utf8',
    ),
  );
  const bridge = new ethers.Contract(bridgeAddr, artifact.abi, wallets[0]);
  const ethChainId = Number((await ethProvider.getNetwork()).chainId);
  const status = await fetchJson(`${NEBULA_RPC}/status`);
  const nebulaChainId = Number(status.chain_id);
  if (Number(await bridge.destChainId()) !== nebulaChainId) {
    console.error(
      `Bridge.sol expects Nebula chain ${await bridge.destChainId()}, node reports ${nebulaChainId}`,
    );
    process.exit(1);
  }
  const ctx = { bridge, bridgeAddr, ethChainId, nebulaChainId, wallets };
  const state = loadState();

  console.log(
    `[relayer] Nebula ${NEBULA_RPC} (chain ${nebulaChainId}) → ETH ${bridgeAddr} ` +
      `(chain ${ethChainId}), ${wallets.length} key(s), from burn #${state.nextBurnId}`,
  );

  for (;;) {
    try {
      await processBurns(ctx, state);
    } catch (e) {
      console.error('[relayer] poll error:', e.message || e);
    }
    await new Promise((r) => setTimeout(r, POLL_MS));
  }
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
