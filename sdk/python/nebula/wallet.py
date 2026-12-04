"""ML-DSA-65 (post-quantum, NIST FIPS 204) wallet helpers for signed Nebula
transactions (requires dilithium-py).

A private key is its 32-byte FIPS 204 seed; the 1,952-byte public key is
derived from it. Signatures (3,309 bytes) use an empty context and the
deterministic variant, byte-identical to the node's own signer."""

from __future__ import annotations

import hashlib
import json
import struct
from typing import Any

import os

try:
    from dilithium_py.ml_dsa import ML_DSA_65
except ImportError as exc:  # pragma: no cover
    raise ImportError(
        "Install dilithium-py for signing: pip install 'nebula-chain-sdk[signing]'"
    ) from exc

from nebula.client import NebulaClient


TX_DOMAIN = b"NEBULA_TX_V3"
SEED_SECRET_DOMAIN = b"NEBULA_REVEAL_SECRET_V1"
SEED_STEP_DOMAIN = b"NEBULA_REVEAL_STEP_V1"
DEFAULT_SEED_CHAIN_LEN = 1 << 22


def _sha256(data: bytes) -> bytes:
    return hashlib.sha256(data).digest()


def derive_address(public_key: bytes) -> str:
    return "0x" + _sha256(public_key)[-20:].hex()


def seed_commitment(key_seed: bytes, length: int = DEFAULT_SEED_CHAIN_LEN) -> str:
    """Anchor of a validator's proposer-seed hash chain (as ``node key-info``).

    Hashes ``length`` times: slow in pure Python for the default length
    (tens of seconds); ``node key-info`` computes the same value faster.
    """
    x = _sha256(SEED_SECRET_DOMAIN + key_seed + struct.pack("<Q", 0))
    for _ in range(length):
        x = _sha256(SEED_STEP_DOMAIN + x)
    return x.hex()


class Wallet:
    def __init__(self, secret_key: bytes):
        if len(secret_key) != 32:
            raise ValueError("an ML-DSA key seed is 32 bytes")
        self.seed = bytes(secret_key)
        self.public_key, self._secret = ML_DSA_65.key_derive(self.seed)
        self.address = derive_address(self.public_key)

    @classmethod
    def generate(cls) -> "Wallet":
        return cls(os.urandom(32))

    def sign(self, message: bytes) -> bytes:
        return ML_DSA_65.sign(self._secret, message, deterministic=True)

    @staticmethod
    def hash_tx(tx: dict[str, Any]) -> bytes:
        """Canonical tx hash; must match Rust ``Transaction::hash``.

        Domain tag, length-prefixed payload, and presence tags on
        ``chain_id`` / ``to`` so no two transactions share an encoding.
        """
        u64 = lambda v: struct.pack("<Q", int(v))  # noqa: E731
        payload = bytes(tx.get("payload", []))
        parts = [
            TX_DOMAIN,
            bytes(tx["sender"][:20]),
            u64(tx["nonce"]),
            u64(len(tx["public_key"])),
            bytes(tx["public_key"]),
            u64(len(payload)),
            payload,
            u64(tx["gas_limit"]),
            u64(tx["max_fee_per_gas"]),
            u64(tx["max_priority_fee_per_gas"]),
        ]
        chain_id = tx.get("chain_id")
        parts.append(b"\x01" + u64(chain_id) if chain_id is not None else b"\x00")
        to = tx.get("to")
        parts.append(b"\x01" + bytes(to[:20]) if to else b"\x00")
        # value is a u128: 16 little-endian bytes.
        parts.append(int(tx.get("value", 0)).to_bytes(16, "little"))
        return _sha256(b"".join(parts))

    def sign_tx(self, tx: dict[str, Any], omit_public_key: bool = False) -> dict[str, Any]:
        """Set ``public_key`` and ``signature`` on a node-format tx dict.

        ``omit_public_key`` leaves the 1,952-byte key out: allowed once an
        earlier transaction put it on-chain (``/balance`` reports
        ``public_key_registered``).
        """
        tx["public_key"] = [] if omit_public_key else list(self.public_key)
        tx["signature"] = list(self.sign(self.hash_tx(tx)))
        return tx

    def submit_governance_action(
        self, client: NebulaClient, action: dict[str, Any]
    ) -> Any:
        bal = client.balance(self.address)
        nonce = int(bal.get("nonce", 0))
        payload = list(json.dumps(action).encode("utf-8"))
        sender = bytes.fromhex(self.address.removeprefix("0x"))
        tx = {
            "sender": list(sender),
            "nonce": nonce,
            "value": 0,
            "gas_limit": 21000,
            "max_fee_per_gas": 1_000_000_000,
            "max_priority_fee_per_gas": 1_000_000_000,
            "payload": payload,
            "chain_id": 1,
            "to": None,
            "signature": [],
        }
        return client.submit_tx(
            self.sign_tx(tx, omit_public_key=bool(bal.get("public_key_registered")))
        )

    def send_nbl(
        self,
        client: NebulaClient,
        to: str,
        amount_nbl: float | str,
        chain_id: int = 1,
    ) -> Any:
        """Sign and submit a native NBL transfer in one call."""
        from decimal import Decimal

        bal = client.balance(self.address)
        nonce = int(bal.get("nonce", 0))
        gas_info = client.gas_price()
        base_fee = int(gas_info.get("base_fee", 1_000_000_000)) if isinstance(gas_info, dict) else 1_000_000_000
        value_wei = int(Decimal(str(amount_nbl)) * Decimal(10**18))
        sender = bytes.fromhex(self.address.removeprefix("0x"))
        recipient = bytes.fromhex(to.removeprefix("0x"))
        tx = {
            "sender": list(sender),
            "nonce": nonce,
            "value": str(value_wei),  # u128 as a decimal string
            "gas_limit": 21_000,
            "max_fee_per_gas": max(base_fee * 2, 1_000_000_000),
            "max_priority_fee_per_gas": 1_000_000_000,
            "payload": [],
            "chain_id": chain_id,
            "to": list(recipient),
            "signature": [],
        }
        return client.submit_tx(
            self.sign_tx(tx, omit_public_key=bool(bal.get("public_key_registered")))
        )
