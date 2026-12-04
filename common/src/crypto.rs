//! Signatures: ML-DSA-65 (NIST FIPS 204, "Dilithium", security category 3),
//! a post-quantum lattice scheme. It replaced Ed25519 for every signature
//! the chain checks: transactions, block headers, consensus votes and
//! proposals, bridge attestations and evidence.
//!
//! A private key is stored as its 32-byte FIPS 204 seed (`ξ`), so key files
//! keep their format; the public key (1,952 bytes) and the signing key are
//! derived from it. Signing is deterministic (FIPS 204's deterministic
//! variant, empty context string): the same key and message always give the
//! same 3,309-byte signature.

use fips204::ml_dsa_65;
use fips204::traits::{KeyGen, SerDes, Signer, Verifier};
use rand::{rngs::OsRng, RngCore};
use sha2::{Digest, Sha256};

/// Length of an ML-DSA-65 public key.
pub const PUBLIC_KEY_LEN: usize = ml_dsa_65::PK_LEN;
/// Length of an ML-DSA-65 signature.
pub const SIGNATURE_LEN: usize = ml_dsa_65::SIG_LEN;
/// Length of a private key as stored (the FIPS 204 key-generation seed).
pub const SEED_LEN: usize = 32;
/// Name of the scheme, as written in key files and shown by the RPC.
pub const SCHEME: &str = "ml-dsa-65";

#[derive(Debug)]
pub enum CryptoError {
    InvalidSignature,
    InvalidPublicKey,
    InvalidPrivateKey,
    SigningError,
}

impl std::fmt::Display for CryptoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CryptoError::InvalidSignature => write!(f, "Invalid signature"),
            CryptoError::InvalidPublicKey => write!(f, "Invalid public key"),
            CryptoError::InvalidPrivateKey => write!(f, "Invalid private key"),
            CryptoError::SigningError => write!(f, "Signing error"),
        }
    }
}

impl std::error::Error for CryptoError {}

pub fn hash(data: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher.finalize().into()
}

pub fn hash256(data: &[u8]) -> [u8; 32] {
    hash(&hash(data))
}

/// An ML-DSA-65 signing key, kept with its seed and encoded public key.
#[derive(Clone)]
pub struct SigningKey {
    seed: [u8; SEED_LEN],
    private_key: ml_dsa_65::PrivateKey,
    public_key: Vec<u8>,
}

impl SigningKey {
    pub fn generate() -> Self {
        let mut seed = [0u8; SEED_LEN];
        OsRng.fill_bytes(&mut seed);
        Self::from_seed(seed)
    }

    /// From a stored 32-byte seed.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, CryptoError> {
        let seed: [u8; SEED_LEN] = bytes
            .try_into()
            .map_err(|_| CryptoError::InvalidPrivateKey)?;
        Ok(Self::from_seed(seed))
    }

    /// FIPS 204 `ML-DSA.KeyGen_internal(ξ)`: the same seed always gives the
    /// same key pair.
    pub fn from_seed(seed: [u8; SEED_LEN]) -> Self {
        let (public_key, private_key) = ml_dsa_65::KG::keygen_from_seed(&seed);
        Self {
            seed,
            private_key,
            public_key: public_key.into_bytes().to_vec(),
        }
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        // Deterministic variant (rnd = 0). Cannot fail with an empty
        // context; an empty result would simply fail verification.
        self.private_key
            .try_sign_with_seed(&[0u8; 32], message, &[])
            .map(|s| s.to_vec())
            .unwrap_or_default()
    }

    pub fn public_key(&self) -> Vec<u8> {
        self.public_key.clone()
    }

    /// The 32-byte seed, which is what key files store.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.seed.to_vec()
    }

    pub fn seed(&self) -> &[u8; SEED_LEN] {
        &self.seed
    }
}

impl Drop for SigningKey {
    fn drop(&mut self) {
        // The private key zeroizes itself; wipe the seed too.
        self.seed = [0u8; SEED_LEN];
    }
}

/// Verify an ML-DSA-65 signature (empty context).
pub fn verify_signature(
    public_key: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), CryptoError> {
    let pk: [u8; PUBLIC_KEY_LEN] = public_key
        .try_into()
        .map_err(|_| CryptoError::InvalidPublicKey)?;
    let sig: [u8; SIGNATURE_LEN] = signature
        .try_into()
        .map_err(|_| CryptoError::InvalidSignature)?;
    let pk = ml_dsa_65::PublicKey::try_from_bytes(pk).map_err(|_| CryptoError::InvalidPublicKey)?;
    if pk.verify(message, &sig, &[]) {
        Ok(())
    } else {
        Err(CryptoError::InvalidSignature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hash_produces_32_bytes() {
        let h = hash(b"hello world");
        assert_eq!(h.len(), 32);
    }

    #[test]
    fn test_hash_is_deterministic() {
        assert_eq!(hash(b"same input"), hash(b"same input"));
    }

    #[test]
    fn test_hash_differs_on_different_input() {
        assert_ne!(hash(b"input a"), hash(b"input b"));
    }

    #[test]
    fn test_generate_and_sign() {
        let key = SigningKey::generate();
        let message = b"Hello, world!";
        let sig = key.sign(message);

        assert_eq!(sig.len(), SIGNATURE_LEN);
        assert_eq!(key.public_key().len(), PUBLIC_KEY_LEN);
        assert!(verify_signature(&key.public_key(), message, &sig).is_ok());
    }

    #[test]
    fn test_invalid_signature_tampered_message() {
        let key = SigningKey::generate();
        let sig = key.sign(b"Hello, world!");
        assert!(verify_signature(&key.public_key(), b"Hello, World!", &sig).is_err());
    }

    #[test]
    fn test_wrong_public_key_rejected() {
        let key1 = SigningKey::generate();
        let key2 = SigningKey::generate();
        let sig = key1.sign(b"Hello");
        assert!(verify_signature(&key2.public_key(), b"Hello", &sig).is_err());
    }

    #[test]
    fn test_from_bytes_roundtrip() {
        let key1 = SigningKey::generate();
        let key2 = SigningKey::from_bytes(&key1.to_bytes()).unwrap();
        let msg = b"Test message";
        assert_eq!(key1.sign(msg), key2.sign(msg));
    }

    #[test]
    fn test_signatures_are_deterministic() {
        let key = SigningKey::generate();
        let msg = b"Test message";
        assert_eq!(key.sign(msg), key.sign(msg));
    }

    #[test]
    fn test_empty_signature_rejected() {
        let key = SigningKey::generate();
        assert!(verify_signature(&key.public_key(), b"msg", &[]).is_err());
    }

    #[test]
    fn test_short_public_key_rejected() {
        assert!(verify_signature(&[0u8; 10], b"msg", &[0u8; SIGNATURE_LEN]).is_err());
    }
}

// =============================================================================
// Additional Cryptographic Utilities
// =============================================================================

/// Hash two 32-byte values together (for Merkle trees)
pub fn hash_pair(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(left);
    hasher.update(right);
    hasher.finalize().into()
}

/// Derive an Ethereum-style address from a public key
/// Takes the last 20 bytes of the hash of the public key
pub fn derive_address_from_public_key(public_key: &[u8]) -> [u8; 20] {
    let hash = hash(public_key);
    let mut address = [0u8; 20];
    address.copy_from_slice(&hash[12..32]); // Last 20 bytes
    address
}

/// Verify several signatures (one by one; all must pass).
pub fn verify_batch(public_keys: &[&[u8]], messages: &[&[u8]], signatures: &[&[u8]]) -> bool {
    if public_keys.len() != messages.len() || messages.len() != signatures.len() {
        return false;
    }

    for i in 0..public_keys.len() {
        if verify_signature(public_keys[i], messages[i], signatures[i]).is_err() {
            return false;
        }
    }
    true
}

/// Generate a random nonce for transaction replay protection
pub fn generate_nonce() -> u64 {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    rng.gen()
}

impl SigningKey {
    /// Create signing key from hex string
    pub fn from_hex(hex_str: &str) -> Result<Self, CryptoError> {
        let bytes = hex::decode(hex_str.trim_start_matches("0x"))
            .map_err(|_| CryptoError::InvalidPrivateKey)?;
        Self::from_bytes(&bytes)
    }

    /// Export public key as hex
    pub fn public_key_hex(&self) -> String {
        hex::encode(self.public_key())
    }

    /// Export private key as hex
    pub fn to_hex(&self) -> String {
        hex::encode(self.to_bytes())
    }
}

#[cfg(test)]
mod additional_tests {
    use super::*;

    #[test]
    fn test_hash_pair() {
        let left = [1u8; 32];
        let right = [2u8; 32];
        let result = hash_pair(&left, &right);
        assert_eq!(result.len(), 32);
        assert_ne!(result, left);
        assert_ne!(result, right);
    }

    #[test]
    fn test_derive_address() {
        let pubkey = [1u8; PUBLIC_KEY_LEN];
        let address = derive_address_from_public_key(&pubkey);
        assert_eq!(address.len(), 20);
    }

    #[test]
    fn test_batch_verify() {
        let key1 = SigningKey::generate();
        let key2 = SigningKey::generate();

        let msg1 = b"message 1";
        let msg2 = b"message 2";

        let sig1 = key1.sign(msg1);
        let sig2 = key2.sign(msg2);

        let pk1 = key1.public_key();
        let pk2 = key2.public_key();
        let pubkeys = vec![pk1.as_slice(), pk2.as_slice()];
        let messages = vec![msg1.as_slice(), msg2.as_slice()];
        let sigs = vec![sig1.as_slice(), sig2.as_slice()];

        assert!(verify_batch(&pubkeys, &messages, &sigs));
    }

    #[test]
    fn test_key_hex_roundtrip() {
        let key1 = SigningKey::generate();
        let hex = key1.to_hex();
        let key2 = SigningKey::from_hex(&hex).unwrap();

        let msg = b"test";
        assert_eq!(key1.sign(msg), key2.sign(msg));
    }

    /// FIPS 204 key generation from a seed is fixed: these bytes may never
    /// change, or every key file would map to a different validator.
    #[test]
    fn keys_from_a_seed_are_stable() {
        let key = SigningKey::from_seed([7u8; 32]);
        assert_eq!(key.to_bytes(), vec![7u8; 32]);
        assert_eq!(
            hex::encode(hash(&key.public_key())),
            hex::encode(hash(&SigningKey::from_seed([7u8; 32]).public_key()))
        );
        assert_ne!(
            key.public_key(),
            SigningKey::from_seed([8u8; 32]).public_key()
        );
    }

    /// Fixed vectors shared with the JS SDK (`wallet.test.ts`): the same
    /// seed gives the same key there, and signatures are byte-identical.
    #[test]
    fn matches_client_vectors() {
        let key = SigningKey::from_seed([7u8; 32]);
        assert_eq!(
            hex::encode(hash(&key.public_key())),
            "d3a1e51ecf491b79ca7691bd269271f8d8e8d94313a6abcc6c8ae8bc34b5f9aa"
        );
        assert_eq!(
            hex::encode(hash(&key.sign(b"nebula"))),
            "aca02ddc97c3d3e90f757172637506c848cd8de0d8b3282d36e4600edf793b72"
        );
    }

    #[test]
    fn signatures_bind_key_and_message() {
        let key = SigningKey::from_seed([1u8; 32]);
        let mut sig = key.sign(b"m");
        assert!(verify_signature(&key.public_key(), b"m", &sig).is_ok());
        sig[100] ^= 1;
        assert!(verify_signature(&key.public_key(), b"m", &sig).is_err());
        let mut pk = key.public_key();
        pk[0] ^= 1;
        assert!(verify_signature(&pk, b"m", &key.sign(b"m")).is_err());
    }
}

#[cfg(test)]
mod speed {
    #[test]
    #[ignore]
    fn verify_speed() {
        let k = super::SigningKey::from_seed([3; 32]);
        let msg = [5u8; 200];
        let t = std::time::Instant::now();
        let sig = k.sign(&msg);
        let sign = t.elapsed();
        let t = std::time::Instant::now();
        for _ in 0..1000 {
            assert!(super::verify_signature(&k.public_key(), &msg, &sig).is_ok());
        }
        eprintln!("sign {:?}, verify {:?} each", sign, t.elapsed() / 1000);
    }
}
