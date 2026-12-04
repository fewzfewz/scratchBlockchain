"""Vectors shared with the node (common/src/crypto.rs, types.rs, seed_reveal.rs)."""

import hashlib

import pytest

pytest.importorskip("dilithium_py")

from nebula.wallet import Wallet, seed_commitment  # noqa: E402


def test_keys_and_signatures_match_the_node():
    w = Wallet(bytes([7] * 32))
    assert hashlib.sha256(w.public_key).hexdigest() == (
        "d3a1e51ecf491b79ca7691bd269271f8d8e8d94313a6abcc6c8ae8bc34b5f9aa"
    )
    assert hashlib.sha256(w.sign(b"nebula")).hexdigest() == (
        "aca02ddc97c3d3e90f757172637506c848cd8de0d8b3282d36e4600edf793b72"
    )


def test_tx_hash_matches_the_node():
    tx = {
        "sender": [0x11] * 20,
        "nonce": 7,
        "public_key": [0x22] * 32,
        "payload": [1, 2, 3],
        "gas_limit": 21000,
        "max_fee_per_gas": 1_000_000_000,
        "max_priority_fee_per_gas": 100_000_000,
        "chain_id": 1,
        "to": [0x33] * 20,
        "value": 5,
    }
    assert Wallet.hash_tx(tx).hex() == (
        "b136134930785e6d01a1b5a59bd1b812ef7e21d5bcd99eaf5f4eb09d87f9d381"
    )


def test_seed_commitment_matches_the_node():
    assert seed_commitment(bytes([1] * 32), 16) == (
        "a49bea66d17afd1b8cc748e3171d4187dc5a7c85542fef2e30f047431354c1c2"
    )
