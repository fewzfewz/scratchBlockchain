const nacl = require('tweetnacl');
const { API_URL, fetchJson } = require('./helpers');
const { signTx, addressFromPublicKey } = require('./tx-sign');

const fromHex = (hex) => {
  const clean = hex.replace(/^0x/, '');
  const b = Buffer.alloc(clean.length / 2);
  for (let i = 0; i < clean.length; i += 2) b[i / 2] = parseInt(clean.slice(i, i + 2), 16);
  return b;
};

/**
 * Intrinsic gas the node charges every transaction (21000 + 16 per non-zero
 * and 4 per zero payload byte). A gas limit below it is rejected.
 */
function intrinsicGas(payload) {
  let gas = 21000;
  for (const b of payload) gas += b === 0 ? 4 : 16;
  return gas;
}

function buildGovTx(wallet, payloadObj, nonceVal) {
  const payload = Array.from(Buffer.from(JSON.stringify(payloadObj)));
  return {
    sender: Array.from(fromHex(wallet.address.replace('0x', ''))),
    nonce: nonceVal,
    value: 0,
    gas_limit: intrinsicGas(payload),
    max_fee_per_gas: 1e9,
    max_priority_fee_per_gas: 1e9,
    payload,
    chain_id: 1,
    to: null,
    signature: [],
  };
}

async function submitGovTx(wallet, payloadObj) {
  const bal = await fetchJson(`${API_URL}/balance/${wallet.address}`);
  const nonce = bal.nonce || 0;
  const tx = signTx(buildGovTx(wallet, payloadObj, nonce), wallet);
  const res = await fetch(`${API_URL}/submit_tx`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(tx),
  });
  const text = await res.text();
  if (!res.ok) throw new Error(text);
  let data;
  try {
    data = JSON.parse(text);
  } catch {
    return text.replace(/^"|"$/g, '');
  }
  if (String(data.status || '').startsWith('error')) throw new Error(data.status);
  return data.hash;
}

/** Poll GET /tx/<hash> until the receipt exists. */
async function waitForReceipt(hash, attempts = 15) {
  for (let i = 0; i < attempts; i++) {
    await new Promise((r) => setTimeout(r, 2000));
    try {
      const d = await fetchJson(`${API_URL}/tx/${hash.replace(/^0x/, '')}`);
      if (d.receipt) return d.receipt;
    } catch {
      /* not yet */
    }
  }
  throw new Error(`No receipt for ${hash}`);
}

function generateWallet() {
  const kp = nacl.sign.keyPair();
  return { publicKey: kp.publicKey, secretKey: kp.secretKey, address: addressFromPublicKey(kp.publicKey) };
}

module.exports = { submitGovTx, waitForReceipt, generateWallet, buildGovTx };
