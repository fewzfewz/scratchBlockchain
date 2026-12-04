//! Validator signing, local or through a remote signer.
//!
//! A remote signer (`nebula-signer`) keeps the validator key on a separate
//! machine or process, like Tendermint KMS: the node asks it to sign, and a
//! compromised node cannot extract the key. The signer keeps its own
//! double-sign watermark, so even a node with corrupted state (or two nodes
//! pointed at one signer) cannot get two conflicting votes or proposals
//! signed.
//!
//! What the signer will sign:
//! - **votes and proposals**, given as their `signing_bytes` (domain
//!   `NEBULA_VOTE_V2` / `NEBULA_PROPOSAL_V3`), for its own key and chain ID,
//!   only above its watermark;
//! - **block headers**, given whole (it hashes them itself and checks the
//!   proposer is its key), so it never signs an opaque 32-byte hash that
//!   could be a transaction;
//! - **VRF proofs** (unique per input, so harmless to repeat).
//!
//! Wire format: `u32` big-endian length, then a JSON object. Requests carry
//! an HMAC-SHA256 over `nonce ‖ op ‖ data` with a pre-shared key; the
//! connection is not encrypted (signatures are public), so run it over a
//! private network or an SSH/WireGuard tunnel.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::consensus_types::{PROPOSAL_DOMAIN, VOTE_DOMAIN};
use crate::crypto::SigningKey;
use crate::types::Header;

/// Largest frame accepted (a header with a long last commit fits easily).
pub const MAX_FRAME: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// Fresh per request; covered by the MAC.
    pub nonce: u64,
    /// `pubkey`, `sign_consensus`, `sign_header` or `seed_reveal`.
    pub op: String,
    /// Hex: signing bytes, JSON header, or `remaining` (u64 LE) for a reveal.
    pub data: String,
    /// Hex HMAC-SHA256(key, nonce ‖ op ‖ data).
    pub mac: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    /// Hex: public key, signature or proof.
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub error: String,
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

pub fn request_mac(key: &[u8], nonce: u64, op: &str, data: &str) -> String {
    let mut msg = nonce.to_be_bytes().to_vec();
    msg.extend_from_slice(op.as_bytes());
    msg.push(0);
    msg.extend_from_slice(data.as_bytes());
    hex::encode(hmac(key, &msg))
}

/// Constant-time equality.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn write_frame(stream: &mut impl Write, value: &impl Serialize) -> std::io::Result<()> {
    let body = serde_json::to_vec(value)?;
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)?;
    stream.flush()
}

pub fn read_frame<T: for<'de> Deserialize<'de>>(stream: &mut impl Read) -> std::io::Result<T> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

// ---------------------------------------------------------------------------
// What a consensus message is, for the watermark
// ---------------------------------------------------------------------------

/// Height, round and step of a vote or proposal (proposal = step 0, prevote
/// = 1, precommit = 2), its chain ID and signer key, parsed from its signing
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsensusMessage<'a> {
    pub chain_id: u64,
    pub height: u64,
    pub round: u64,
    pub step: u8,
    pub signer: &'a [u8],
}

fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

/// Parse vote or proposal signing bytes; `None` for anything else.
pub fn parse_consensus_message(bytes: &[u8]) -> Option<ConsensusMessage<'_>> {
    // Both start: domain ‖ chain_id ‖ height ‖ round.
    let (domain, is_vote) = if bytes.starts_with(VOTE_DOMAIN) {
        (VOTE_DOMAIN.len(), true)
    } else if bytes.starts_with(PROPOSAL_DOMAIN) {
        (PROPOSAL_DOMAIN.len(), false)
    } else {
        return None;
    };
    let chain_id = u64_at(bytes, domain)?;
    let height = u64_at(bytes, domain + 8)?;
    let round = u64_at(bytes, domain + 16)?;
    let mut at = domain + 24;
    let step = if is_vote {
        // step ‖ (1 ‖ hash | 0)
        let step = *bytes.get(at)?;
        at += 1;
        at += match bytes.get(at)? {
            1 => 33,
            0 => 1,
            _ => return None,
        };
        match step {
            1 => 1, // Prevote
            2 => 2, // Precommit
            _ => return None,
        }
    } else {
        // (1 ‖ valid_round | 0) ‖ block hash
        at += match bytes.get(at)? {
            1 => 9,
            0 => 1,
            _ => return None,
        };
        at += 32;
        0
    };
    let len = u64_at(bytes, at)? as usize;
    let signer = bytes.get(at + 8..at + 8 + len)?;
    if at + 8 + len != bytes.len() {
        return None;
    }
    Some(ConsensusMessage {
        chain_id,
        height,
        round,
        step,
        signer,
    })
}

// ---------------------------------------------------------------------------
// The signer a node uses
// ---------------------------------------------------------------------------

/// How the validator signs: with a key in this process, or through a
/// remote signer.
#[derive(Clone)]
// One per node, cloned rarely: the size difference does not matter.
#[allow(clippy::large_enum_variant)]
pub enum ValidatorSigner {
    Local(SigningKey, Arc<crate::seed_reveal::RevealCache>),
    Remote(Arc<RemoteSigner>),
}

impl From<SigningKey> for ValidatorSigner {
    fn from(key: SigningKey) -> Self {
        ValidatorSigner::Local(key, Arc::default())
    }
}

impl ValidatorSigner {
    pub fn public_key(&self) -> Vec<u8> {
        match self {
            ValidatorSigner::Local(key, _) => key.public_key(),
            ValidatorSigner::Remote(remote) => remote.public_key.clone(),
        }
    }

    /// The key's seed, if it is held in this process.
    pub fn local_key(&self) -> Option<&SigningKey> {
        match self {
            ValidatorSigner::Local(key, _) => Some(key),
            ValidatorSigner::Remote(_) => None,
        }
    }

    /// Sign vote or proposal signing bytes.
    pub fn sign_consensus(&self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        match self {
            ValidatorSigner::Local(key, _) => Ok(key.sign(bytes)),
            ValidatorSigner::Remote(remote) => remote.call("sign_consensus", bytes),
        }
    }

    /// Sign a block header (its hash).
    pub fn sign_header(&self, header: &Header) -> Result<Vec<u8>, String> {
        match self {
            ValidatorSigner::Local(key, _) => Ok(key.sign(&header.hash())),
            ValidatorSigner::Remote(remote) => {
                let json = serde_json::to_vec(header).map_err(|e| e.to_string())?;
                remote.call("sign_header", &json)
            }
        }
    }

    /// The hash-chain reveal owed when the chain state says `remaining`
    /// reveals are left in chain `generation` (`crate::seed_reveal`). The
    /// first call hashes the chain (about a second for a full-length chain).
    ///
    /// Wire: `remaining` (u64 LE) for generation 0, else `generation ‖
    /// remaining` (two u64 LE).
    pub fn seed_reveal(&self, generation: u64, remaining: u64) -> Result<[u8; 32], String> {
        match self {
            ValidatorSigner::Local(key, cache) => cache
                .reveal(key.seed(), generation, remaining)
                .ok_or_else(|| "no reveals left".to_string()),
            ValidatorSigner::Remote(remote) => {
                let mut data = Vec::with_capacity(16);
                if generation > 0 {
                    data.extend_from_slice(&generation.to_le_bytes());
                }
                data.extend_from_slice(&remaining.to_le_bytes());
                remote.call("seed_reveal", &data)
            }?
            .try_into()
            .map_err(|_| "signer returned a reveal that is not 32 bytes".to_string()),
        }
    }
}

/// Client side of the signer protocol. One connection, reopened on error;
/// calls are blocking with short timeouts (signing takes microseconds).
pub struct RemoteSigner {
    address: String,
    auth_key: Vec<u8>,
    public_key: Vec<u8>,
    conn: Mutex<Option<TcpStream>>,
    nonce: Mutex<u64>,
}

const IO_TIMEOUT: Duration = Duration::from_secs(2);

impl RemoteSigner {
    /// Connect and fetch the validator's public key.
    pub fn connect(address: &str, auth_key: Vec<u8>) -> Result<Self, String> {
        let mut signer = Self {
            address: address.to_string(),
            auth_key,
            public_key: Vec::new(),
            conn: Mutex::new(None),
            nonce: Mutex::new(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos() as u64)
                    .unwrap_or(1),
            ),
        };
        let key = signer.call("pubkey", &[])?;
        if key.len() != crate::crypto::PUBLIC_KEY_LEN {
            return Err(format!("signer returned a {}-byte public key", key.len()));
        }
        signer.public_key = key;
        Ok(signer)
    }

    pub fn public_key(&self) -> &[u8] {
        &self.public_key
    }

    fn open(&self) -> Result<TcpStream, String> {
        use std::net::ToSocketAddrs;
        let addr = self
            .address
            .to_socket_addrs()
            .map_err(|e| format!("signer address {}: {}", self.address, e))?
            .next()
            .ok_or_else(|| format!("signer address {} did not resolve", self.address))?;
        let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)
            .map_err(|e| format!("connecting to signer {}: {}", self.address, e))?;
        stream.set_read_timeout(Some(IO_TIMEOUT)).ok();
        stream.set_write_timeout(Some(IO_TIMEOUT)).ok();
        stream.set_nodelay(true).ok();
        Ok(stream)
    }

    fn call(&self, op: &str, data: &[u8]) -> Result<Vec<u8>, String> {
        let nonce = {
            let mut n = self.nonce.lock().map_err(|_| "signer lock poisoned")?;
            *n += 1;
            *n
        };
        let data = hex::encode(data);
        let request = Request {
            nonce,
            op: op.to_string(),
            mac: request_mac(&self.auth_key, nonce, op, &data),
            data,
        };
        let mut conn = self.conn.lock().map_err(|_| "signer lock poisoned")?;
        // One retry on a fresh connection (the old one may have dropped).
        let mut last_error = String::new();
        for _ in 0..2 {
            if conn.is_none() {
                match self.open() {
                    Ok(stream) => *conn = Some(stream),
                    Err(e) => {
                        last_error = e;
                        continue;
                    }
                }
            }
            let Some(stream) = conn.as_mut() else {
                continue;
            };
            let exchange =
                write_frame(stream, &request).and_then(|_| read_frame::<Response>(stream));
            match exchange {
                Ok(response) if response.ok => {
                    return hex::decode(&response.result).map_err(|e| e.to_string())
                }
                // A refusal is final (e.g. the watermark): do not retry.
                Ok(response) => return Err(format!("signer refused: {}", response.error)),
                Err(e) => {
                    last_error = format!("signer {}: {}", self.address, e);
                    *conn = None;
                }
            }
        }
        Err(last_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consensus_types::{set_consensus_chain_id, Step, Vote};

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        assert_eq!(
            hex::encode(hmac(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn parses_votes_and_proposals() {
        let _ = set_consensus_chain_id(1);
        let key = SigningKey::from_seed([3u8; 32]);
        for (step, hash) in [(Step::Prevote, Some([7u8; 32])), (Step::Precommit, None)] {
            let vote = Vote {
                height: 9,
                round: 2,
                step,
                block_hash: hash,
                signature: vec![],
                voter: key.public_key(),
            };
            let bytes = vote.signing_bytes();
            let m = parse_consensus_message(&bytes).unwrap();
            assert_eq!((m.chain_id, m.height, m.round), (1, 9, 2));
            assert_eq!(m.step, if step == Step::Prevote { 1 } else { 2 });
            assert_eq!(m.signer, key.public_key().as_slice());
            // Truncated or extended bytes are not a vote.
            assert!(parse_consensus_message(&bytes[..bytes.len() - 1]).is_none());
            let mut longer = bytes.clone();
            longer.push(0);
            assert!(parse_consensus_message(&longer).is_none());
        }
        let block = crate::types::Block::genesis();
        for valid_round in [None, Some(1)] {
            let proposal = crate::consensus_types::Proposal {
                height: 5,
                round: 3,
                block: block.clone(),
                signature: vec![],
                proposer: key.public_key(),
                valid_round,
            };
            let bytes = proposal.signing_bytes();
            let m = parse_consensus_message(&bytes).unwrap();
            assert_eq!((m.height, m.round, m.step), (5, 3, 0));
        }
        // A transaction hash is not a consensus message.
        assert!(parse_consensus_message(&[0u8; 32]).is_none());
    }
}
