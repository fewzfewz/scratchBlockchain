/**
 * Bridge message hashing and signing (matches MessageLib.sol, v2: bound to
 * the bridge contract and its chain).
 */
const { ethers } = require('ethers');

const UNLOCK_DOMAIN = ethers.id('NEBULA_BRIDGE_UNLOCK_V2');

function hashBridgeMessage(msg, bridgeAddress, chainId) {
  return ethers.keccak256(
    ethers.AbiCoder.defaultAbiCoder().encode(
      [
        'bytes32', 'uint256', 'address',
        'uint64', 'uint32', 'uint32', 'bytes32', 'bytes32', 'bytes32', 'uint256', 'uint64',
      ],
      [
        UNLOCK_DOMAIN,
        chainId,
        bridgeAddress,
        msg.id,
        msg.sourceChain,
        msg.destChain,
        msg.sender,
        msg.recipient,
        msg.token,
        msg.amount,
        msg.nonce,
      ],
    ),
  );
}

function addrToBytes32(addr) {
  return ethers.zeroPadValue(ethers.getAddress(addr), 32);
}

/**
 * Unlock message for a burn recorded in Nebula consensus
 * (GET /bridge/burns). The id is the burn id, the recipient the one the
 * user signed in the bridge_burn transaction.
 */
function buildMessageFromBurn(burn, nebulaChainId, ethChainId) {
  return {
    id: BigInt(burn.id),
    sourceChain: Number(nebulaChainId),
    destChain: Number(ethChainId),
    sender: addrToBytes32(burn.sender),
    recipient: addrToBytes32(burn.eth_recipient),
    token: ethers.ZeroHash,
    amount: BigInt(burn.amount),
    nonce: BigInt(burn.nonce),
  };
}

async function signBridgeMessage(msg, wallet, bridgeAddress, chainId) {
  const hash = hashBridgeMessage(msg, bridgeAddress, chainId);
  return wallet.signMessage(ethers.getBytes(hash));
}

module.exports = {
  UNLOCK_DOMAIN,
  hashBridgeMessage,
  addrToBytes32,
  buildMessageFromBurn,
  signBridgeMessage,
};
