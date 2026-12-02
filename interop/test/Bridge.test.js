const { expect } = require("chai");
const { ethers, network } = require("hardhat");
const { hashBridgeMessage } = require("../scripts/lib/bridge-message");

describe("Bridge", function () {
  const NEBULA_CHAIN_ID = 1;
  const DAY = 24 * 60 * 60;
  const LIMIT = ethers.parseEther("5");

  async function deployBridgeFixture() {
    const [owner, relayer1, relayer2, relayer3, user, outsider, guardian] =
      await ethers.getSigners();
    const Bridge = await ethers.getContractFactory("Bridge");
    const bridge = await Bridge.deploy(
      NEBULA_CHAIN_ID,
      [relayer1.address, relayer2.address, relayer3.address],
      2,
      guardian.address,
      LIMIT
    );
    await bridge.waitForDeployment();
    const ethChainId = (await ethers.provider.getNetwork()).chainId;
    return { bridge, owner, relayer1, relayer2, relayer3, user, outsider, guardian, ethChainId };
  }

  async function lock(bridge, user, amount) {
    const recipient = ethers.zeroPadValue(user.address, 32);
    await bridge.connect(user).lockTokens(ethers.ZeroAddress, amount, recipient, { value: amount });
  }

  function unlockMessage(ctx, id, amount) {
    const recipient = ethers.zeroPadValue(ctx.user.address, 32);
    return {
      id: BigInt(id),
      sourceChain: NEBULA_CHAIN_ID,
      destChain: Number(ctx.ethChainId),
      sender: recipient,
      recipient,
      token: ethers.ZeroHash,
      amount,
      nonce: 0n,
    };
  }

  async function sign(ctx, msg, signer, bridgeAddress) {
    const hash = hashBridgeMessage(msg, bridgeAddress || (await ctx.bridge.getAddress()), ctx.ethChainId);
    return signer.signMessage(ethers.getBytes(hash));
  }

  async function passDelay() {
    await network.provider.send("evm_increaseTime", [2 * DAY + 1]);
    await network.provider.send("evm_mine");
  }

  it("rejects bad relayer sets in the constructor", async function () {
    const [, r1, r2, r3, , , guardian] = await ethers.getSigners();
    const Bridge = await ethers.getContractFactory("Bridge");
    await expect(
      Bridge.deploy(NEBULA_CHAIN_ID, [r1.address], 2, guardian.address, LIMIT)
    ).to.be.revertedWith("Insufficient relayers");
    await expect(
      Bridge.deploy(NEBULA_CHAIN_ID, [r1.address, r1.address], 2, guardian.address, LIMIT)
    ).to.be.revertedWith("Duplicate relayer");
    // 2 of 4 is not a majority.
    const [, , , , a] = await ethers.getSigners();
    await expect(
      Bridge.deploy(NEBULA_CHAIN_ID, [r1.address, r2.address, r3.address, a.address], 2, guardian.address, LIMIT)
    ).to.be.revertedWith("Required must be a majority");
    await expect(
      Bridge.deploy(NEBULA_CHAIN_ID, [r1.address, r2.address], 2, ethers.ZeroAddress, LIMIT)
    ).to.be.revertedWith("Invalid guardian");
  });

  it("locks native ETH, rejects unsupported tokens and stray ETH", async function () {
    const { bridge, user } = await deployBridgeFixture();
    const amount = ethers.parseEther("1.5");
    const recipient = ethers.zeroPadValue(user.address, 32);

    await expect(
      bridge.connect(user).lockTokens(ethers.ZeroAddress, amount, recipient, { value: amount })
    )
      .to.emit(bridge, "TokensLocked")
      .withArgs(1n, user.address, ethers.ZeroAddress, amount, recipient);
    expect(await bridge.totalLocked(ethers.ZeroAddress)).to.equal(amount);

    const Mock = await ethers.getContractFactory("MockERC20");
    const token = await Mock.deploy("T", "T", 18);
    await expect(
      bridge.connect(user).lockTokens(await token.getAddress(), 1n, recipient)
    ).to.be.revertedWith("Token not supported");

    await expect(
      user.sendTransaction({ to: await bridge.getAddress(), value: 1n })
    ).to.be.revertedWith("Use lockTokens");
  });

  it("unlocks with 2 relayer signatures and prevents replay", async function () {
    const ctx = await deployBridgeFixture();
    const { bridge, relayer1, relayer2, user } = ctx;
    const amount = ethers.parseEther("1.0");
    await lock(bridge, user, amount);

    const message = unlockMessage(ctx, 1, amount);
    const sigs = [await sign(ctx, message, relayer1), await sign(ctx, message, relayer2)];

    await expect(bridge.unlockTokens(message, sigs))
      .to.emit(bridge, "TokensUnlocked")
      .withArgs(1n, user.address, ethers.ZeroAddress, amount);
    expect(await bridge.processedMessages(1n)).to.equal(true);
    expect(await bridge.totalLocked(ethers.ZeroAddress)).to.equal(0n);
    await expect(bridge.unlockTokens(message, sigs)).to.be.revertedWith("Already processed");
  });

  it("rejects duplicate, unauthorized or foreign-deployment signatures", async function () {
    const ctx = await deployBridgeFixture();
    const { bridge, relayer1, relayer2, outsider, user } = ctx;
    const amount = ethers.parseEther("0.5");
    await lock(bridge, user, amount);
    const message = unlockMessage(ctx, 2, amount);

    const sig1 = await sign(ctx, message, relayer1);
    await expect(bridge.unlockTokens(message, [sig1, sig1])).to.be.revertedWith("Invalid signatures");
    const sigOut = await sign(ctx, message, outsider);
    await expect(bridge.unlockTokens(message, [sig1, sigOut])).to.be.revertedWith("Invalid signatures");

    // Signed for another deployment of the bridge: does not verify here.
    const other = ethers.Wallet.createRandom().address;
    const foreign = [await sign(ctx, message, relayer1, other), await sign(ctx, message, relayer2, other)];
    await expect(bridge.unlockTokens(message, foreign)).to.be.revertedWith("Invalid signatures");
  });

  it("unlocks once enough relayers confirm on chain", async function () {
    const ctx = await deployBridgeFixture();
    const { bridge, relayer1, relayer2, outsider, user } = ctx;
    const amount = ethers.parseEther("1");
    await lock(bridge, user, amount);
    const message = unlockMessage(ctx, 3, amount);

    await expect(bridge.connect(outsider).confirmUnlock(message)).to.be.revertedWith("Not a relayer");
    await expect(bridge.connect(relayer1).confirmUnlock(message)).to.emit(bridge, "UnlockConfirmed");
    await expect(bridge.connect(relayer1).confirmUnlock(message)).to.be.revertedWith("Already confirmed");
    expect(await bridge.processedMessages(3n)).to.equal(false);

    const before = await ethers.provider.getBalance(user.address);
    await expect(bridge.connect(relayer2).confirmUnlock(message)).to.emit(bridge, "TokensUnlocked");
    expect(await ethers.provider.getBalance(user.address)).to.equal(before + amount);
  });

  it("caps unlocks per day and cannot pay out more than is locked", async function () {
    const ctx = await deployBridgeFixture();
    const { bridge, relayer1, relayer2, user } = ctx;
    await lock(bridge, user, ethers.parseEther("8"));

    const unlock = async (id, amount) => {
      const m = unlockMessage(ctx, id, amount);
      return bridge.unlockTokens(m, [await sign(ctx, m, relayer1), await sign(ctx, m, relayer2)]);
    };
    await unlock(10, ethers.parseEther("4"));
    await expect(unlock(11, ethers.parseEther("2"))).to.be.revertedWith("Unlock limit reached");

    await network.provider.send("evm_increaseTime", [DAY]);
    await network.provider.send("evm_mine");
    await unlock(11, ethers.parseEther("2"));
    // 2 ETH left locked; 3 is within today's limit but not held.
    await expect(unlock(12, ethers.parseEther("3"))).to.be.reverted;
  });

  it("timelocks relayer changes and lets the guardian cancel them", async function () {
    const { bridge, outsider, guardian } = await deployBridgeFixture();
    await expect(bridge.addRelayer(outsider.address)).to.be.revertedWith("Call not scheduled");

    const data = bridge.interface.encodeFunctionData("addRelayer", [outsider.address]);
    await bridge.schedule(data);
    await expect(bridge.addRelayer(outsider.address)).to.be.revertedWith("Timelock not expired");

    // The guardian can veto during the delay.
    await bridge.connect(guardian).cancel(ethers.keccak256(data));
    await passDelay();
    await expect(bridge.addRelayer(outsider.address)).to.be.revertedWith("Call not scheduled");

    // A 4th relayer with threshold 2 would break the majority rule; raise it first.
    const raise = bridge.interface.encodeFunctionData("updateRequiredSignatures", [3]);
    await bridge.schedule(raise);
    await bridge.schedule(data);
    await passDelay();
    await bridge.updateRequiredSignatures(3);
    await expect(bridge.addRelayer(outsider.address))
      .to.emit(bridge, "RelayerAdded")
      .withArgs(outsider.address);
    expect(await bridge.relayers(outsider.address)).to.equal(true);

    await expect(bridge.connect(outsider).schedule(data)).to.be.reverted;
  });

  it("guardian pauses and lowers limits; only the owner unpauses", async function () {
    const { bridge, user, guardian, outsider } = await deployBridgeFixture();
    const amount = ethers.parseEther("0.1");
    const recipient = ethers.zeroPadValue(user.address, 32);

    await expect(bridge.connect(outsider).pause()).to.be.revertedWith("Not guardian or owner");
    await bridge.connect(guardian).pause();
    await expect(
      bridge.connect(user).lockTokens(ethers.ZeroAddress, amount, recipient, { value: amount })
    ).to.be.reverted;
    await expect(bridge.connect(guardian).unpause()).to.be.reverted;
    await bridge.unpause();
    await expect(
      bridge.connect(user).lockTokens(ethers.ZeroAddress, amount, recipient, { value: amount })
    ).to.emit(bridge, "TokensLocked");

    await bridge.connect(guardian).lowerUnlockLimit(ethers.ZeroAddress, 1n);
    expect(await bridge.unlockLimit(ethers.ZeroAddress)).to.equal(1n);
    await expect(bridge.raiseUnlockLimit(ethers.ZeroAddress, LIMIT)).to.be.revertedWith(
      "Call not scheduled"
    );
    await expect(bridge.renounceOwnership()).to.be.revertedWith("Renouncing ownership is disabled");
  });
});
