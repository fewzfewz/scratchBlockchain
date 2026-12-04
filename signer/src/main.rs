//! `nebula-signer`: holds a validator key and signs for one validator node.
//!
//! ```text
//! nebula-signer --key validator_key.json --chain-id 1 \
//!   --listen 10.0.0.5:26659 --auth-key <64 hex>      (or NEBULA_SIGNER_AUTH_KEY)
//! ```
//!
//! The node sets `validator.remote_signer = "10.0.0.5:26659"` and the same
//! auth key. Protocol and rules: `common::remote_signer`.
//!
//! **Double-sign protection.** The signer records the highest (height,
//! round, step) it signed a vote or proposal for, with the exact bytes and
//! signature, in `--state` (fsynced before the signature is returned). It
//! refuses anything lower, and anything at the same point that differs; the
//! same bytes again get the same signature back. A node restored from an old
//! backup, or a second node started by mistake with the same signer, cannot
//! make it equivocate.
//!
//! Run exactly one signer per validator key, and keep `--state` with it.

use std::fs;
use std::io::Write;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use clap::Parser;
use common::crypto::SigningKey;
use common::remote_signer::{
    ct_eq, hmac, parse_consensus_message, read_frame, request_mac, write_frame, Request, Response,
};
use serde::{Deserialize, Serialize};

#[derive(Parser, Debug)]
#[command(
    name = "nebula-signer",
    about = "Remote signer for a Nebula validator key"
)]
struct Args {
    /// Validator key file (`{"secret_key": "<64 hex>"}`, as the node writes).
    #[arg(long)]
    key: PathBuf,
    /// Numeric chain ID; votes and proposals for any other are refused.
    #[arg(long)]
    chain_id: u64,
    /// Address to listen on (a private interface).
    #[arg(long, default_value = "127.0.0.1:26659")]
    listen: String,
    /// 32-byte hex key the node authenticates requests with.
    #[arg(long, env = "NEBULA_SIGNER_AUTH_KEY", hide_env_values = true)]
    auth_key: String,
    /// Watermark file (default: `signer_state.json` next to the key).
    #[arg(long)]
    state: Option<PathBuf>,
}

/// The last vote or proposal signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Watermark {
    height: u64,
    round: u64,
    /// 0 proposal, 1 prevote, 2 precommit.
    step: u8,
    /// Hex of the signed bytes and the signature.
    sign_bytes: String,
    signature: String,
}

impl Watermark {
    fn hrs(&self) -> (u64, u64, u8) {
        (self.height, self.round, self.step)
    }
}

struct Signer {
    key: SigningKey,
    chain_id: u64,
    auth_key: Vec<u8>,
    state_path: PathBuf,
    last: Option<Watermark>,
    reveals: common::seed_reveal::RevealCache,
    /// Newest chain generation and lowest `remaining` a reveal was served
    /// for since start.
    lowest_reveal: Option<(u64, u64)>,
}

fn load_key(path: &Path) -> Result<SigningKey, String> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {}", path.display(), e))?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let secret = json["secret_key"]
        .as_str()
        .ok_or("key file has no secret_key")?;
    let bytes = hex::decode(secret.trim()).map_err(|e| e.to_string())?;
    SigningKey::from_bytes(&bytes).map_err(|e| format!("bad key: {:?}", e))
}

/// The watermark, if any. A file that exists but cannot be read is an
/// error: starting from nothing could re-sign below the real watermark.
fn load_state(path: &Path) -> Result<Option<Watermark>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("{} is corrupt ({}); refusing to start", path.display(), e)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {}", path.display(), e)),
    }
}

/// Write `state` durably: temp file, fsync, rename, fsync the directory.
fn persist_state(path: &Path, state: &Watermark) -> Result<(), String> {
    let tmp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
    let mut file = fs::File::create(&tmp).map_err(|e| e.to_string())?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

impl Signer {
    fn handle(&mut self, request: &Request) -> Result<Vec<u8>, String> {
        let expected = request_mac(&self.auth_key, request.nonce, &request.op, &request.data);
        if !ct_eq(expected.as_bytes(), request.mac.as_bytes()) {
            return Err("bad request MAC".into());
        }
        let data = hex::decode(&request.data).map_err(|e| e.to_string())?;
        match request.op.as_str() {
            "pubkey" => Ok(self.key.public_key()),
            "sign_consensus" => self.sign_consensus(&data),
            "sign_header" => {
                let header: common::types::Header =
                    serde_json::from_slice(&data).map_err(|e| format!("not a header: {}", e))?;
                if header.proposer.as_slice() != self.key.public_key().as_slice() {
                    return Err("header proposer is not this key".into());
                }
                Ok(self.key.sign(&header.hash()))
            }
            "seed_reveal" => {
                let u64_at = |i: usize| {
                    data.get(i..i + 8)
                        .and_then(|b| b.try_into().ok())
                        .map(u64::from_le_bytes)
                };
                let (generation, remaining) = match data.len() {
                    8 => (0, u64_at(0)),
                    16 => (u64_at(0).unwrap_or(0), u64_at(8)),
                    _ => (0, None),
                };
                let remaining =
                    remaining.ok_or("seed_reveal takes remaining, or generation and remaining")?;
                // Reveals are made in decreasing `remaining` order within a
                // generation, and generations only move forward. Serving a
                // much lower one would disclose every reveal above it, and
                // with them this validator's future schedule contributions.
                match self.lowest_reveal {
                    Some((g, _)) if generation < g => {
                        return Err(format!(
                            "seed chain generation {} was replaced by {}",
                            generation, g
                        ));
                    }
                    Some((g, lowest))
                        if generation == g && remaining.saturating_add(1) < lowest =>
                    {
                        return Err(format!(
                            "reveal {} is ahead of the next one due ({})",
                            remaining,
                            lowest - 1
                        ));
                    }
                    _ => {}
                }
                let reveal = self
                    .reveals
                    .reveal(self.key.seed(), generation, remaining)
                    .ok_or("no reveals left")?;
                self.lowest_reveal = Some(match self.lowest_reveal {
                    Some((g, lowest)) if g == generation => (g, lowest.min(remaining)),
                    _ => (generation, remaining),
                });
                Ok(reveal.to_vec())
            }
            other => Err(format!("unknown op {}", other)),
        }
    }

    fn sign_consensus(&mut self, bytes: &[u8]) -> Result<Vec<u8>, String> {
        let msg = parse_consensus_message(bytes).ok_or("not a vote or proposal")?;
        if msg.signer != self.key.public_key().as_slice() {
            return Err("message is for another validator key".into());
        }
        if msg.chain_id != self.chain_id {
            return Err(format!(
                "message is for chain {}, this signer serves chain {}",
                msg.chain_id, self.chain_id
            ));
        }
        let hrs = (msg.height, msg.round, msg.step);
        if let Some(last) = &self.last {
            if hrs < last.hrs() {
                return Err(format!(
                    "height/round/step {:?} is below the watermark {:?}",
                    hrs,
                    last.hrs()
                ));
            }
            if hrs == last.hrs() {
                if last.sign_bytes == hex::encode(bytes) {
                    // The same message again: same signature (ML-DSA signing here is
                    // deterministic, but return the stored one anyway).
                    return hex::decode(&last.signature).map_err(|e| e.to_string());
                }
                return Err(format!(
                    "refusing to double-sign: a different message was signed at {:?}",
                    hrs
                ));
            }
        }
        let signature = self.key.sign(bytes);
        let next = Watermark {
            height: msg.height,
            round: msg.round,
            step: msg.step,
            sign_bytes: hex::encode(bytes),
            signature: hex::encode(&signature),
        };
        // Durable before the signature leaves this process.
        persist_state(&self.state_path, &next)?;
        self.last = Some(next);
        Ok(signature)
    }
}

fn serve(stream: TcpStream, signer: Arc<Mutex<Signer>>) {
    let peer = stream
        .peer_addr()
        .map(|a| a.to_string())
        .unwrap_or_default();
    eprintln!("connection from {}", peer);
    let mut stream = stream;
    let _ = stream.set_nodelay(true);
    while let Ok(request) = read_frame::<Request>(&mut stream) {
        let result = match signer.lock() {
            Ok(mut s) => s.handle(&request),
            Err(_) => Err("signer state poisoned".into()),
        };
        let response = match result {
            Ok(bytes) => Response {
                ok: true,
                result: hex::encode(bytes),
                error: String::new(),
            },
            Err(error) => {
                eprintln!("refused {} from {}: {}", request.op, peer, error);
                Response {
                    ok: false,
                    result: String::new(),
                    error,
                }
            }
        };
        if write_frame(&mut stream, &response).is_err() {
            break;
        }
    }
    eprintln!("connection from {} closed", peer);
}

fn run(args: Args) -> Result<(), String> {
    let key = load_key(&args.key)?;
    let auth_key = hex::decode(args.auth_key.trim()).map_err(|e| e.to_string())?;
    if auth_key.len() != 32 {
        return Err("--auth-key must be 32 bytes of hex".into());
    }
    let state_path = args.state.clone().unwrap_or_else(|| {
        args.key
            .parent()
            .unwrap_or(Path::new("."))
            .join("signer_state.json")
    });
    let last = load_state(&state_path)?;
    eprintln!(
        "nebula-signer: key {}, chain {}, watermark {:?}, listening on {}",
        hex::encode(key.public_key()),
        args.chain_id,
        last.as_ref().map(|w| w.hrs()),
        args.listen
    );
    // Sanity check of the MAC function before serving.
    debug_assert_eq!(hmac(b"", b"").len(), 32);
    let signer = Arc::new(Mutex::new(Signer {
        key,
        chain_id: args.chain_id,
        auth_key,
        state_path,
        last,
        reveals: Default::default(),
        lowest_reveal: None,
    }));
    let listener = TcpListener::bind(&args.listen).map_err(|e| e.to_string())?;
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let signer = signer.clone();
                std::thread::spawn(move || serve(stream, signer));
            }
            Err(e) => eprintln!("accept: {}", e),
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run(Args::parse()) {
        eprintln!("nebula-signer: {}", e);
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::consensus_types::{set_consensus_chain_id, Step, Vote};
    use common::remote_signer::{RemoteSigner, ValidatorSigner};

    const AUTH: [u8; 32] = [7u8; 32];

    fn signer(dir: &Path) -> Signer {
        Signer {
            key: SigningKey::from_seed([5u8; 32]),
            chain_id: 1,
            auth_key: AUTH.to_vec(),
            state_path: dir.join("state.json"),
            last: None,
            reveals: Default::default(),
            lowest_reveal: None,
        }
    }

    fn vote(key: &SigningKey, height: u64, round: u64, step: Step, hash: u8) -> Vote {
        Vote {
            height,
            round,
            step,
            block_hash: Some([hash; 32]),
            signature: vec![],
            voter: key.public_key(),
        }
    }

    /// Start a signer on a free port; returns its address.
    fn spawn(dir: &Path) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap().to_string();
        let shared = Arc::new(Mutex::new(signer(dir)));
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let shared = shared.clone();
                std::thread::spawn(move || serve(stream, shared));
            }
        });
        address
    }

    #[test]
    fn watermark_blocks_double_signing_and_survives_restart() {
        let _ = set_consensus_chain_id(1);
        let dir = tempfile::tempdir().unwrap();
        let mut s = signer(dir.path());
        let key = s.key.clone();
        let a = vote(&key, 10, 0, Step::Prevote, 1).signing_bytes();
        let b = vote(&key, 10, 0, Step::Prevote, 2).signing_bytes();
        let sig = s.sign_consensus(&a).unwrap();
        // Same message: same signature. Conflicting one: refused.
        assert_eq!(s.sign_consensus(&a).unwrap(), sig);
        assert!(s.sign_consensus(&b).unwrap_err().contains("double-sign"));
        // Higher step and round are fine; lower is not.
        s.sign_consensus(&vote(&key, 10, 0, Step::Precommit, 1).signing_bytes())
            .unwrap();
        assert!(s.sign_consensus(&b).unwrap_err().contains("below"));
        s.sign_consensus(&vote(&key, 10, 1, Step::Prevote, 3).signing_bytes())
            .unwrap();

        // A restarted signer keeps the watermark.
        let mut again = signer(dir.path());
        again.last = load_state(&dir.path().join("state.json")).unwrap();
        assert!(again
            .sign_consensus(&vote(&key, 10, 1, Step::Prevote, 4).signing_bytes())
            .is_err());
        // A corrupt state file stops the signer from starting.
        fs::write(dir.path().join("state.json"), b"{").unwrap();
        assert!(load_state(&dir.path().join("state.json")).is_err());
    }

    #[test]
    fn refuses_other_keys_chains_and_raw_hashes() {
        let _ = set_consensus_chain_id(1);
        let dir = tempfile::tempdir().unwrap();
        let mut s = signer(dir.path());
        let other = SigningKey::from_seed([6u8; 32]);
        assert!(s
            .sign_consensus(&vote(&other, 1, 0, Step::Prevote, 1).signing_bytes())
            .is_err());
        // A transaction hash is never signed.
        assert!(s.sign_consensus(&[9u8; 32]).is_err());
        s.chain_id = 2;
        let key = s.key.clone();
        assert!(s
            .sign_consensus(&vote(&key, 1, 0, Step::Prevote, 1).signing_bytes())
            .unwrap_err()
            .contains("chain"));
    }

    #[test]
    fn node_client_signs_through_the_socket() {
        let _ = set_consensus_chain_id(1);
        let dir = tempfile::tempdir().unwrap();
        let address = spawn(dir.path());
        let remote = RemoteSigner::connect(&address, AUTH.to_vec()).unwrap();
        let key = SigningKey::from_seed([5u8; 32]);
        assert_eq!(remote.public_key(), key.public_key().as_slice());
        let signer = ValidatorSigner::Remote(Arc::new(remote));

        let mut v = vote(&key, 3, 0, Step::Prevote, 1);
        v.signature = signer.sign_consensus(&v.signing_bytes()).unwrap();
        assert!(v.verify_signature());
        // Conflicting vote refused over the wire too.
        let conflicting = vote(&key, 3, 0, Step::Prevote, 2);
        assert!(signer
            .sign_consensus(&conflicting.signing_bytes())
            .unwrap_err()
            .contains("double-sign"));

        // Header: signed over its hash, only for this proposer.
        let mut header = common::types::Block::genesis().header;
        header.proposer = key.public_key();
        let sig = signer.sign_header(&header).unwrap();
        assert!(common::crypto::verify_signature(&key.public_key(), &header.hash(), &sig).is_ok());
        header.proposer = vec![1u8; 32];
        assert!(signer.sign_header(&header).is_err());

        // Reveals match a local chain, in decreasing order only.
        let chain = common::seed_reveal::RevealChain::for_key(key.seed(), 100);
        assert_eq!(
            signer.seed_reveal(0, 100).unwrap(),
            chain.reveal(100).unwrap()
        );
        assert_eq!(
            signer.seed_reveal(0, 99).unwrap(),
            chain.reveal(99).unwrap()
        );
        assert_eq!(
            signer.seed_reveal(0, 99).unwrap(),
            chain.reveal(99).unwrap()
        );
        assert!(signer.seed_reveal(0, 10).is_err());
        let local = ValidatorSigner::from(key.clone());
        assert_eq!(local.seed_reveal(0, 98).unwrap(), chain.reveal(98).unwrap());
        // After a rotation: the next generation from the top, and never
        // the old one again.
        let next = common::seed_reveal::RevealChain::for_generation(key.seed(), 1, 100);
        assert_eq!(
            signer.seed_reveal(1, 100).unwrap(),
            next.reveal(100).unwrap()
        );
        assert!(signer.seed_reveal(0, 98).is_err());
        assert!(signer.seed_reveal(1, 10).is_err());

        // Wrong auth key: refused.
        assert!(RemoteSigner::connect(&address, vec![0u8; 32]).is_err());
    }
}
