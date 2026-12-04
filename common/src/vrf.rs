//! ECVRF-EDWARDS25519-SHA512-TAI (RFC 9381), over the validators' existing
//! Ed25519 keys (same secret key, same public key).
//!
//! A VRF output is unique: for a given key and input there is exactly one
//! valid proof and output. An Ed25519 signature is not (a signer can choose
//! its nonce), so it cannot serve as unbiasable randomness; this can. Used
//! for the proposer schedule's seed (`types::Header::seed_proof`).
//!
//! Strict decoding: points must be canonical encodings (RFC 8032 5.1.3) and
//! `s < q`; public keys of small order are rejected (`validate_key`).

use curve25519_dalek::constants::ED25519_BASEPOINT_POINT;
use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::scalar::Scalar;
use curve25519_dalek::traits::IsIdentity;
use sha2::{Digest, Sha512};

const SUITE: u8 = 0x03;
pub const PROOF_LEN: usize = 80;
pub type Output = [u8; 64];

fn decode_point(bytes: &[u8]) -> Option<EdwardsPoint> {
    let bytes: [u8; 32] = bytes.try_into().ok()?;
    let point = CompressedEdwardsY(bytes).decompress()?;
    // Reject non-canonical encodings (y >= p, or x = 0 with the sign bit).
    (point.compress().0 == bytes).then_some(point)
}

/// RFC 8032 5.1.5: the secret scalar x, and the second half of SHA-512(SK)
/// (the nonce key).
fn expand(secret: &[u8; 32]) -> (Scalar, [u8; 32]) {
    let h = Sha512::digest(secret);
    let mut x = [0u8; 32];
    x.copy_from_slice(&h[..32]);
    x[0] &= 248;
    x[31] &= 127;
    x[31] |= 64;
    let mut nonce_key = [0u8; 32];
    nonce_key.copy_from_slice(&h[32..]);
    (Scalar::from_bytes_mod_order(x), nonce_key)
}

/// ECVRF_encode_to_curve_try_and_increment, salted with the public key.
fn encode_to_curve(public_key: &[u8; 32], alpha: &[u8]) -> Option<EdwardsPoint> {
    for ctr in 0u8..=255 {
        let hash = Sha512::new()
            .chain_update([SUITE, 0x01])
            .chain_update(public_key)
            .chain_update(alpha)
            .chain_update([ctr, 0x00])
            .finalize();
        if let Some(point) = decode_point(&hash[..32]) {
            let point = point.mul_by_cofactor();
            if !point.is_identity() {
                return Some(point);
            }
        }
    }
    None // probability ~2^-256
}

fn challenge(points: [&EdwardsPoint; 5]) -> [u8; 16] {
    let mut hasher = Sha512::new().chain_update([SUITE, 0x02]);
    for point in points {
        hasher.update(point.compress().as_bytes());
    }
    let hash = hasher.chain_update([0x00]).finalize();
    let mut c = [0u8; 16];
    c.copy_from_slice(&hash[..16]);
    c
}

fn challenge_scalar(c: &[u8; 16]) -> Scalar {
    let mut wide = [0u8; 32];
    wide[..16].copy_from_slice(c);
    Scalar::from_bytes_mod_order(wide)
}

fn proof_to_hash(gamma: &EdwardsPoint) -> Output {
    Sha512::new()
        .chain_update([SUITE, 0x03])
        .chain_update(gamma.mul_by_cofactor().compress().as_bytes())
        .chain_update([0x00])
        .finalize()
        .into()
}

/// The proof for `alpha` under the Ed25519 secret key (seed) `secret`, and
/// its output.
pub fn prove(secret: &[u8; 32], alpha: &[u8]) -> Option<([u8; PROOF_LEN], Output)> {
    let (x, nonce_key) = expand(secret);
    let y = ED25519_BASEPOINT_POINT * x;
    let public_key = y.compress().0;
    let h = encode_to_curve(&public_key, alpha)?;
    let gamma = h * x;
    let k_hash = Sha512::new()
        .chain_update(nonce_key)
        .chain_update(h.compress().as_bytes())
        .finalize();
    let k = Scalar::from_bytes_mod_order_wide(&k_hash.into());
    let c = challenge([&y, &h, &gamma, &(ED25519_BASEPOINT_POINT * k), &(h * k)]);
    let s = k + challenge_scalar(&c) * x;
    let mut proof = [0u8; PROOF_LEN];
    proof[..32].copy_from_slice(gamma.compress().as_bytes());
    proof[32..48].copy_from_slice(&c);
    proof[48..].copy_from_slice(s.as_bytes());
    Some((proof, proof_to_hash(&gamma)))
}

/// The output of a well-formed proof, without verifying it (for proofs
/// already verified when their block was accepted).
pub fn proof_output(proof: &[u8]) -> Option<Output> {
    if proof.len() != PROOF_LEN {
        return None;
    }
    decode_point(&proof[..32]).map(|gamma| proof_to_hash(&gamma))
}

/// Verify `proof` for `alpha` under `public_key`; the output if valid.
pub fn verify(public_key: &[u8], alpha: &[u8], proof: &[u8]) -> Option<Output> {
    let public_key: [u8; 32] = public_key.try_into().ok()?;
    if proof.len() != PROOF_LEN {
        return None;
    }
    let y = decode_point(&public_key)?;
    if y.mul_by_cofactor().is_identity() {
        return None; // small-order key
    }
    let gamma = decode_point(&proof[..32])?;
    let c: [u8; 16] = proof[32..48].try_into().ok()?;
    let s_bytes: [u8; 32] = proof[48..].try_into().ok()?;
    let s: Scalar = Option::from(Scalar::from_canonical_bytes(s_bytes))?; // s < q
    let h = encode_to_curve(&public_key, alpha)?;
    let c_scalar = challenge_scalar(&c);
    let u = ED25519_BASEPOINT_POINT * s - y * c_scalar;
    let v = h * s - gamma * c_scalar;
    (challenge([&y, &h, &gamma, &u, &v]) == c).then(|| proof_to_hash(&gamma))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> Vec<u8> {
        hex::decode(s).unwrap()
    }

    /// RFC 9381 Appendix B.3, Examples 16-18.
    const VECTORS: [(&str, &str, &str, &str, &str); 3] = [
        (
            "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            "",
            "8657106690b5526245a92b003bb079ccd1a92130477671f6fc01ad16f26f723f26f8a57ccaed74ee1b190bed1f479d9727d2d0f9b005a6e456a35d4fb0daab1268a1b0db10836d9826a528ca76567805",
            "90cf1df3b703cce59e2a35b925d411164068269d7b2d29f3301c03dd757876ff66b71dda49d2de59d03450451af026798e8f81cd2e333de5cdf4f3e140fdd8ae",
        ),
        (
            "4ccd089b28ff96da9db6c346ec114e0f5b8a319f35aba624da8cf6ed4fb8a6fb",
            "3d4017c3e843895a92b70aa74d1b7ebc9c982ccf2ec4968cc0cd55f12af4660c",
            "72",
            "f3141cd382dc42909d19ec5110469e4feae18300e94f304590abdced48aed5933bf0864a62558b3ed7f2fea45c92a465301b3bbf5e3e54ddf2d935be3b67926da3ef39226bbc355bdc9850112c8f4b02",
            "eb4440665d3891d668e7e0fcaf587f1b4bd7fbfe99d0eb2211ccec90496310eb5e33821bc613efb94db5e5b54c70a848a0bef4553a41befc57663b56373a5031",
        ),
        (
            "c5aa8df43f9f837bedb7442f31dcb7b166d38535076f094b85ce3a2e0b4458f7",
            "fc51cd8e6218a1a38da47ed00230f0580816ed13ba3303ac5deb911548908025",
            "af82",
            "9bc0f79119cc5604bf02d23b4caede71393cedfbb191434dd016d30177ccbf8096bb474e53895c362d8628ee9f9ea3c0e52c7a5c691b6c18c9979866568add7a2d41b00b05081ed0f58ee5e31b3a970e",
            "645427e5d00c62a23fb703732fa5d892940935942101e456ecca7bb217c61c452118fec1219202a0edcf038bb6373241578be7217ba85a2687f7a0310b2df19f",
        ),
    ];

    #[test]
    fn rfc9381_vectors() {
        for (sk, pk, alpha, pi, beta) in VECTORS {
            let sk: [u8; 32] = h(sk).try_into().unwrap();
            // Same key pair as Ed25519.
            let ed = ed25519_dalek::SigningKey::from_bytes(&sk);
            assert_eq!(ed.verifying_key().to_bytes().to_vec(), h(pk));
            let (proof, output) = prove(&sk, &h(alpha)).unwrap();
            assert_eq!(proof.to_vec(), h(pi));
            assert_eq!(output.to_vec(), h(beta));
            assert_eq!(verify(&h(pk), &h(alpha), &h(pi)).unwrap().to_vec(), h(beta));
        }
    }

    #[test]
    fn verification_rejects_wrong_input_key_or_proof() {
        let (sk, pk, alpha, pi, _) = VECTORS[1];
        let (pk, alpha, pi) = (h(pk), h(alpha), h(pi));
        assert!(verify(&pk, b"other", &pi).is_none());
        assert!(verify(&h(VECTORS[0].1), &alpha, &pi).is_none());
        for i in [0, 33, 50, 79] {
            let mut bad = pi.clone();
            bad[i] ^= 1;
            assert!(verify(&pk, &alpha, &bad).is_none(), "byte {}", i);
        }
        // s >= q (add q to s).
        let mut big = pi.clone();
        big[79] |= 0xf0;
        assert!(verify(&pk, &alpha, &big).is_none());
        // Small-order key (the identity point).
        let mut identity = [0u8; 32];
        identity[0] = 1;
        assert!(verify(&identity, &alpha, &pi).is_none());
        assert!(verify(&pk, &alpha, &pi[..79]).is_none());
        let _ = sk;
    }
}
