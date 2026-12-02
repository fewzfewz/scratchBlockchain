// SPDX-License-Identifier: MIT
pragma solidity ^0.8.20;

import "@openzeppelin/contracts/token/ERC20/IERC20.sol";
import "@openzeppelin/contracts/token/ERC20/utils/SafeERC20.sol";
import "@openzeppelin/contracts/utils/Pausable.sol";
import "@openzeppelin/contracts/utils/ReentrancyGuard.sol";
import "@openzeppelin/contracts/access/Ownable2Step.sol";
import "./interfaces/IBridge.sol";
import "./libraries/MessageLib.sol";

/**
 * @title Bridge
 * @notice Lock/unlock side of the Ethereum <-> Nebula bridge.
 * @dev Trust model:
 *  - Unlocks need `requiredSignatures` distinct relayers, either as
 *    signatures in one `unlockTokens` call or as separate `confirmUnlock`
 *    calls. Messages are bound to this contract and this chain.
 *  - Unlocks per token are capped per 24h window, so a compromised relayer
 *    majority can only drain so much before the guardian pauses.
 *  - The owner (meant to be a Safe multisig) changes relayers, the threshold,
 *    supported tokens, the guardian, raised limits and ownership only through
 *    a `ADMIN_DELAY` timelock: schedule the exact call, wait, then make it.
 *    The guardian can cancel scheduled calls during the delay.
 *  - The guardian (a separate key, fast to act) can pause and lower limits,
 *    but cannot unpause, move funds or change relayers.
 */
contract Bridge is IBridge, Pausable, ReentrancyGuard, Ownable2Step {
    using SafeERC20 for IERC20;
    using MessageLib for BridgeMessage;

    // ------------------------------------------------------------------
    // State
    // ------------------------------------------------------------------

    /// Tokens currently held for Nebula (token => amount; address(0) is ETH).
    mapping(address => uint256) public totalLocked;
    /// ERC20 tokens Nebula can mint against. Native ETH is always supported.
    mapping(address => bool) public supportedTokens;

    mapping(uint64 => bool) public processedMessages; // Nebula burn id => processed
    mapping(address => bool) public relayers;
    address[] public relayerList;
    uint256 public requiredSignatures;
    uint64 public nextMessageId;
    uint32 public immutable chainId;
    uint32 public immutable destChainId;

    address public guardian;

    /// Per-token unlock cap per window, and what has been unlocked in the
    /// current window.
    mapping(address => uint256) public unlockLimit;
    mapping(address => uint256) public unlockWindowStart;
    mapping(address => uint256) public unlockedInWindow;

    /// Timelocked calls: keccak256(calldata) => earliest execution time.
    mapping(bytes32 => uint256) public scheduledAt;

    /// Relayer confirmations of an unlock message (by message hash).
    mapping(bytes32 => mapping(address => bool)) public confirmedBy;
    mapping(bytes32 => address[]) private confirmers;

    // Constants
    uint256 public constant MIN_SIGNATURES = 2;
    uint256 public constant MAX_RELAYERS = 20;
    uint256 public constant ADMIN_DELAY = 2 days;
    uint256 public constant LIMIT_WINDOW = 1 days;

    // ------------------------------------------------------------------
    // Events
    // ------------------------------------------------------------------

    event TokensLocked(
        uint64 indexed messageId,
        address indexed user,
        address indexed token,
        uint256 amount,
        bytes32 recipient
    );

    event TokensUnlocked(
        uint64 indexed messageId,
        address indexed user,
        address indexed token,
        uint256 amount
    );

    event MessageProcessed(uint64 indexed messageId);
    event UnlockConfirmed(uint64 indexed messageId, bytes32 indexed messageHash, address indexed relayer);
    event RelayerAdded(address indexed relayer);
    event RelayerRemoved(address indexed relayer);
    event RequiredSignaturesUpdated(uint256 newRequired);
    event TokenSupportUpdated(address indexed token, bool supported);
    event UnlockLimitUpdated(address indexed token, uint256 limit);
    event GuardianUpdated(address indexed guardian);
    event CallScheduled(bytes32 indexed id, bytes data, uint256 readyAt);
    event CallCancelled(bytes32 indexed id);
    event CallExecuted(bytes32 indexed id);

    // ------------------------------------------------------------------
    // Modifiers
    // ------------------------------------------------------------------

    /// The current call must have been scheduled at least ADMIN_DELAY ago.
    modifier timelocked() {
        bytes32 id = keccak256(msg.data);
        uint256 readyAt = scheduledAt[id];
        require(readyAt != 0, "Call not scheduled");
        require(block.timestamp >= readyAt, "Timelock not expired");
        delete scheduledAt[id];
        emit CallExecuted(id);
        _;
    }

    modifier onlyGuardianOrOwner() {
        require(msg.sender == guardian || msg.sender == owner(), "Not guardian or owner");
        _;
    }

    /**
     * @param _destChainId Nebula chain id
     * @param _relayers Initial relayer addresses
     * @param _requiredSignatures Distinct relayers an unlock needs
     * @param _guardian Pause guardian
     * @param _nativeUnlockLimit Most wei unlocked per LIMIT_WINDOW
     */
    constructor(
        uint32 _destChainId,
        address[] memory _relayers,
        uint256 _requiredSignatures,
        address _guardian,
        uint256 _nativeUnlockLimit
    ) Ownable(msg.sender) {
        require(_relayers.length >= MIN_SIGNATURES, "Insufficient relayers");
        require(_relayers.length <= MAX_RELAYERS, "Too many relayers");
        require(_requiredSignatures >= MIN_SIGNATURES, "Insufficient required signatures");
        require(_requiredSignatures <= _relayers.length, "Required > available");
        require(_requiredSignatures * 2 > _relayers.length, "Required must be a majority");
        require(_guardian != address(0), "Invalid guardian");
        require(block.chainid <= type(uint32).max, "Chain id too large");

        chainId = uint32(block.chainid);
        destChainId = _destChainId;
        requiredSignatures = _requiredSignatures;
        nextMessageId = 1;
        guardian = _guardian;
        unlockLimit[address(0)] = _nativeUnlockLimit;

        for (uint256 i = 0; i < _relayers.length; i++) {
            require(_relayers[i] != address(0), "Invalid relayer");
            require(!relayers[_relayers[i]], "Duplicate relayer");
            relayers[_relayers[i]] = true;
            relayerList.push(_relayers[i]);
        }
    }

    // ------------------------------------------------------------------
    // Lock (Ethereum -> Nebula)
    // ------------------------------------------------------------------

    /**
     * @notice Lock tokens to send to Nebula
     * @param token Token address (address(0) for ETH); ERC20s must be supported
     * @param amount Amount to lock
     * @param recipient Recipient address on Nebula (left-padded)
     */
    function lockTokens(
        address token,
        uint256 amount,
        bytes32 recipient
    ) external payable override whenNotPaused nonReentrant returns (uint64) {
        require(amount > 0, "Amount must be > 0");
        require(recipient != bytes32(0), "Invalid recipient");
        require(uint256(recipient) >> 160 == 0, "Recipient must be a 20-byte address");

        uint256 received;
        if (token == address(0)) {
            require(msg.value == amount, "Incorrect ETH amount");
            received = amount;
        } else {
            // Nebula cannot mint unsupported tokens: they would be stuck here.
            require(supportedTokens[token], "Token not supported");
            require(msg.value == 0, "ETH not accepted for ERC20");
            // Credit what actually arrived (fee-on-transfer tokens).
            uint256 before = IERC20(token).balanceOf(address(this));
            IERC20(token).safeTransferFrom(msg.sender, address(this), amount);
            received = IERC20(token).balanceOf(address(this)) - before;
            require(received > 0, "Nothing received");
        }

        uint64 messageId = nextMessageId++;
        totalLocked[token] += received;

        emit TokensLocked(messageId, msg.sender, token, received, recipient);
        return messageId;
    }

    // ------------------------------------------------------------------
    // Unlock (Nebula -> Ethereum)
    // ------------------------------------------------------------------

    /// Hash relayers sign (EIP-191) for a message to this contract.
    function messageHash(BridgeMessage calldata message) public view returns (bytes32) {
        return message.hash(address(this), block.chainid);
    }

    /**
     * @notice Unlock with `requiredSignatures` relayer signatures at once.
     */
    function unlockTokens(
        BridgeMessage calldata message,
        bytes[] calldata signatures
    ) external override whenNotPaused nonReentrant {
        require(signatures.length >= requiredSignatures, "Insufficient signatures");
        bytes32 hash = messageHash(message);
        require(verifySignatures(hash, signatures), "Invalid signatures");
        _unlock(message);
    }

    /**
     * @notice A relayer's on-chain confirmation of an unlock. The unlock is
     *         executed by the confirmation that reaches the threshold, so
     *         independent relayers need no off-chain signature exchange.
     */
    function confirmUnlock(BridgeMessage calldata message) external override whenNotPaused nonReentrant {
        require(relayers[msg.sender], "Not a relayer");
        require(!processedMessages[message.id], "Already processed");
        bytes32 hash = messageHash(message);
        require(!confirmedBy[hash][msg.sender], "Already confirmed");
        confirmedBy[hash][msg.sender] = true;
        confirmers[hash].push(msg.sender);
        emit UnlockConfirmed(message.id, hash, msg.sender);

        // Only confirmations from current relayers count.
        address[] storage list = confirmers[hash];
        uint256 valid;
        for (uint256 i = 0; i < list.length; i++) {
            if (relayers[list[i]]) valid++;
        }
        if (valid >= requiredSignatures) {
            _unlock(message);
        }
    }

    function confirmations(bytes32 hash) external view returns (address[] memory) {
        return confirmers[hash];
    }

    function _unlock(BridgeMessage calldata message) internal {
        require(!processedMessages[message.id], "Already processed");
        require(message.sourceChain == destChainId, "Invalid source chain");
        require(message.destChain == chainId, "Invalid dest chain");
        require(message.amount > 0, "Invalid amount");
        require(uint256(message.recipient) >> 160 == 0, "Invalid recipient");
        require(uint256(message.token) >> 160 == 0, "Invalid token");

        address recipient = address(uint160(uint256(message.recipient)));
        address token = address(uint160(uint256(message.token)));
        require(recipient != address(0), "Invalid recipient");

        processedMessages[message.id] = true;
        _consumeLimit(token, message.amount);
        totalLocked[token] -= message.amount;

        if (token == address(0)) {
            (bool success, ) = recipient.call{value: message.amount}("");
            require(success, "ETH transfer failed");
        } else {
            IERC20(token).safeTransfer(recipient, message.amount);
        }

        emit TokensUnlocked(message.id, recipient, token, message.amount);
        emit MessageProcessed(message.id);
    }

    function _consumeLimit(address token, uint256 amount) internal {
        uint256 window = block.timestamp - (block.timestamp % LIMIT_WINDOW);
        if (unlockWindowStart[token] != window) {
            unlockWindowStart[token] = window;
            unlockedInWindow[token] = 0;
        }
        uint256 used = unlockedInWindow[token] + amount;
        require(used <= unlockLimit[token], "Unlock limit reached");
        unlockedInWindow[token] = used;
    }

    /**
     * @notice Verify relayer signatures: all from distinct current relayers.
     */
    function verifySignatures(
        bytes32 hash,
        bytes[] calldata signatures
    ) internal view returns (bool) {
        bytes32 ethSignedMessageHash = MessageLib.toEthSignedMessageHash(hash);
        address[] memory signers = new address[](signatures.length);

        for (uint256 i = 0; i < signatures.length; i++) {
            address signer = MessageLib.recoverSigner(ethSignedMessageHash, signatures[i]);
            if (!relayers[signer]) {
                return false;
            }
            for (uint256 j = 0; j < i; j++) {
                if (signers[j] == signer) {
                    return false;
                }
            }
            signers[i] = signer;
        }
        return true;
    }

    // ------------------------------------------------------------------
    // Timelock
    // ------------------------------------------------------------------

    /**
     * @notice Schedule an admin call (the exact calldata, e.g.
     *         abi.encodeCall(Bridge.addRelayer, (r))); make the call itself
     *         after ADMIN_DELAY.
     */
    function schedule(bytes calldata data) external onlyOwner returns (bytes32 id) {
        id = keccak256(data);
        require(scheduledAt[id] == 0, "Already scheduled");
        uint256 readyAt = block.timestamp + ADMIN_DELAY;
        scheduledAt[id] = readyAt;
        emit CallScheduled(id, data, readyAt);
    }

    function cancel(bytes32 id) external onlyGuardianOrOwner {
        require(scheduledAt[id] != 0, "Not scheduled");
        delete scheduledAt[id];
        emit CallCancelled(id);
    }

    // ------------------------------------------------------------------
    // Admin (timelocked)
    // ------------------------------------------------------------------

    function addRelayer(address relayer) external onlyOwner timelocked {
        require(relayer != address(0), "Invalid relayer");
        require(!relayers[relayer], "Already a relayer");
        require(relayerList.length < MAX_RELAYERS, "Max relayers reached");

        relayers[relayer] = true;
        relayerList.push(relayer);
        // Keep the threshold a majority.
        require(requiredSignatures * 2 > relayerList.length, "Raise requiredSignatures first");

        emit RelayerAdded(relayer);
    }

    function removeRelayer(address relayer) external onlyOwner timelocked {
        require(relayers[relayer], "Not a relayer");
        require(relayerList.length > requiredSignatures, "Cannot remove, would break threshold");

        relayers[relayer] = false;
        for (uint256 i = 0; i < relayerList.length; i++) {
            if (relayerList[i] == relayer) {
                relayerList[i] = relayerList[relayerList.length - 1];
                relayerList.pop();
                break;
            }
        }

        emit RelayerRemoved(relayer);
    }

    function updateRequiredSignatures(uint256 newRequired) external onlyOwner timelocked {
        require(newRequired >= MIN_SIGNATURES, "Below minimum");
        require(newRequired <= relayerList.length, "Exceeds relayer count");
        require(newRequired * 2 > relayerList.length, "Must be a majority");

        requiredSignatures = newRequired;
        emit RequiredSignaturesUpdated(newRequired);
    }

    function setTokenSupported(address token, bool supported) external onlyOwner timelocked {
        require(token != address(0), "Native ETH is always supported");
        supportedTokens[token] = supported;
        emit TokenSupportUpdated(token, supported);
    }

    function setGuardian(address newGuardian) external onlyOwner timelocked {
        require(newGuardian != address(0), "Invalid guardian");
        guardian = newGuardian;
        emit GuardianUpdated(newGuardian);
    }

    /// Raising a limit is timelocked; lowering it is not (see lowerUnlockLimit).
    function raiseUnlockLimit(address token, uint256 limit) external onlyOwner timelocked {
        require(limit > unlockLimit[token], "Not a raise");
        unlockLimit[token] = limit;
        emit UnlockLimitUpdated(token, limit);
    }

    /// Ownership moves through the timelock too (and then needs acceptOwnership).
    function transferOwnership(address newOwner) public override onlyOwner timelocked {
        super.transferOwnership(newOwner);
    }

    function renounceOwnership() public pure override {
        revert("Renouncing ownership is disabled");
    }

    // ------------------------------------------------------------------
    // Emergency (guardian or owner, immediate)
    // ------------------------------------------------------------------

    function pause() external onlyGuardianOrOwner {
        _pause();
    }

    /// Only the owner (the multisig) can resume.
    function unpause() external onlyOwner {
        _unpause();
    }

    function lowerUnlockLimit(address token, uint256 limit) external onlyGuardianOrOwner {
        require(limit < unlockLimit[token], "Not a reduction");
        unlockLimit[token] = limit;
        emit UnlockLimitUpdated(token, limit);
    }

    // ------------------------------------------------------------------
    // Views
    // ------------------------------------------------------------------

    function isProcessed(uint64 messageId) external view returns (bool) {
        return processedMessages[messageId];
    }

    function getRelayers() external view returns (address[] memory) {
        return relayerList;
    }

    /// Plain ETH sent here is not a lock and could never be bridged.
    receive() external payable {
        revert("Use lockTokens");
    }
}
