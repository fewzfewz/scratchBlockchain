#!/usr/bin/env node
/**
 * Nebula → ETH: a bridge_burn transaction burns NBL and consensus records an
 * unlock request (GET /bridge/burns) for the relayers to confirm on Bridge.sol.
 * A burn may not exceed what the bridge has minted from Ethereum locks.
 */
const { fetchJson, sleep, passBanner, failAndExit } = require('./lib/helpers');
const { fundAddress } = require('./lib/faucet');
const { submitBurnTx, generateWallet } = require('./lib/bridge-tx');

const API = 'http://localhost:8545';

async function waitReceipt(hash) {
  const clean = hash.replace(/^0x/, '');
  for (let i = 0; i < 20; i++) {
    await sleep(2500);
    try {
      const rec = await fetchJson(`${API}/tx/${clean}`);
      if (rec.receipt) return rec.receipt;
    } catch {
      /* pending */
    }
  }
  throw new Error('Burn transaction receipt not found');
}

async function test22_BridgeUnlock() {
  console.log('🧪 Test 6.2: Nebula Burn → ETH Unlock Request\n');
  try {
    const wallet = generateWallet();
    const ethRecipient = '0x742d35Cc6634C0532925a3b844Bc9e7595f2bD18';
    await fundAddress(wallet.address);

    const before = await fetchJson(`${API}/bridge/status`);
    const minted = BigInt(before.total_minted || '0');
    const amount = minted > 0n ? (minted < 10n ** 15n ? minted : 10n ** 15n) : 10n ** 15n;

    console.log(`1. Burning ${amount} wei from ${wallet.address.slice(0, 10)}... (bridged supply ${minted})`);
    const hash = await submitBurnTx(wallet, ethRecipient, amount);
    const receipt = await waitReceipt(hash);

    if (minted === 0n) {
      // Nothing was bridged in, so nothing can be sent back.
      if (receipt.success) throw new Error('burn above the bridged supply succeeded');
      console.log('2. ✅ Burn above the bridged supply refused');
      passBanner('Nebula Burn → ETH Unlock (no bridged supply)');
      return;
    }
    if (!receipt.success) throw new Error(`burn failed: ${receipt.error || JSON.stringify(receipt)}`);
    console.log('2. ✅ Burn finalized');

    const { burns = [] } = await fetchJson(`${API}/bridge/burns?from=${before.burns + 1}`);
    const rec = burns.find((b) => b.eth_recipient.toLowerCase() === ethRecipient.toLowerCase());
    if (!rec) throw new Error('No unlock request recorded for the burn');
    if (BigInt(rec.amount) !== amount) throw new Error(`recorded ${rec.amount}, burned ${amount}`);
    console.log(`3. ✅ Unlock request #${rec.id} recorded for ${rec.eth_recipient.slice(0, 10)}...`);

    passBanner('Nebula Burn → ETH Unlock');
  } catch (e) {
    failAndExit(e);
  }
}

test22_BridgeUnlock();
