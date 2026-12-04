//! Data-directory layout and compatibility.
//!
//! ```text
//! {data_dir}/
//!   chaindb/              RocksDB: blocks, receipts, state, trie
//!   chain_manifest.json   which chain and storage format chaindb holds
//!   bft_state.json        signing watermark for that chain
//!   peers.json            peer cache
//!   validator_key.json    kept across resets
//!   node_key              kept across resets (stable peer ID)
//! ```
//!
//! At startup the manifest is compared with the genesis being loaded and with
//! [`STORAGE_FORMAT`]. A database from another genesis (a new devnet) or an
//! older format cannot be used: the node either refuses to start or, when
//! the operator opted in (`NODE_STORAGE_RESET_ON_INCOMPATIBLE=true`, set on
//! the Render devnet), deletes the chain data — never the keys — and starts
//! from the new genesis. A deploy that changes genesis or the storage
//! format therefore needs no manual disk wipe there.
//!
//! Bump [`STORAGE_FORMAT`] with every change that makes existing chain
//! data unusable (state encoding, state-root rules, block format).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Version of the on-disk chain data. History:
/// 1. RocksDB directly in `data_dir` (no manifest).
/// 2. `chaindb/` subdirectory; zero EVM storage slots deleted; strict
///    signatures; trusted checkpoints.
/// 3. Blocks stored as MessagePack (`storage::encode_block`), not JSON.
/// 4. Headers carry a VRF seed proof (`NEBULA_HEADER_V3`): every block hash
///    changed.
/// 5. Bonded-ratio inflation (`economics/state` in the trie, validator
///    `reward_index`): the state transition changed.
/// 6. Post-quantum: ML-DSA-65 keys and signatures everywhere (new addresses),
///    hash-chain seed reveals instead of the VRF (`NEBULA_HEADER_V4`,
///    `NEBULA_TX_V3`), binary byte fields on the wire.
/// 7. Compact commit certificates (validator addresses, `NEBULA_COMMIT_V2`
///    hash), account public-key registry (`acct_pk:` in flat state), seed
///    chain generations.
pub const STORAGE_FORMAT: u32 = 7;

pub const DB_DIR: &str = "chaindb";
pub const MANIFEST: &str = "chain_manifest.json";

/// Chain data that a reset removes, besides `chaindb/`. Keys stay.
const CHAIN_FILES: [&str; 3] = ["bft_state.json", "bft_state.json.tmp", "peers.json"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub storage_format: u32,
    pub chain_id: u64,
    /// SHA-256 of the genesis file, 0x-hex.
    pub genesis_hash: String,
}

impl Manifest {
    pub fn new(chain_id: u64, genesis_bytes: &[u8]) -> Self {
        Self {
            storage_format: STORAGE_FORMAT,
            chain_id,
            genesis_hash: format!("0x{}", hex::encode(Sha256::digest(genesis_bytes))),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    /// No chain data yet.
    Fresh,
    /// The data belongs to this genesis and format.
    Compatible,
    /// The data cannot be used; the reason says why.
    Incompatible(String),
}

pub fn db_path(data_dir: &Path) -> PathBuf {
    data_dir.join(DB_DIR)
}

/// Where this node keeps the state-sync snapshots it serves.
pub fn snapshots_path(data_dir: &Path) -> PathBuf {
    data_dir.join("snapshots")
}

/// RocksDB files of a format-1 database stored directly in `data_dir`.
fn legacy_db_files(data_dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(data_dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            matches!(name, "CURRENT" | "IDENTITY" | "LOCK")
                || name.starts_with("LOG")
                || name.starts_with("MANIFEST-")
                || name.starts_with("OPTIONS-")
                || name.ends_with(".sst")
                || name.ends_with(".log")
                || name.ends_with(".blob")
        })
        .collect()
}

pub fn check(data_dir: &Path, expected: &Manifest) -> Result<Status, String> {
    let legacy = !legacy_db_files(data_dir).is_empty();
    let has_db = db_path(data_dir).join("CURRENT").exists();
    let manifest_path = data_dir.join(MANIFEST);

    if legacy {
        return Ok(Status::Incompatible(
            "the chain database is in the old layout (storage format 1)".into(),
        ));
    }
    if !manifest_path.exists() {
        return Ok(if has_db {
            Status::Incompatible("the chain database has no manifest".into())
        } else {
            Status::Fresh
        });
    }
    let raw = fs::read(&manifest_path).map_err(|e| format!("reading {}: {}", MANIFEST, e))?;
    let found: Manifest = match serde_json::from_slice(&raw) {
        Ok(m) => m,
        Err(e) => {
            return Ok(Status::Incompatible(format!(
                "unreadable {}: {}",
                MANIFEST, e
            )))
        }
    };
    if !has_db {
        return Ok(Status::Fresh);
    }
    if found.storage_format != expected.storage_format {
        return Ok(Status::Incompatible(format!(
            "storage format {} on disk, this binary uses {}",
            found.storage_format, expected.storage_format
        )));
    }
    if found.chain_id != expected.chain_id {
        return Ok(Status::Incompatible(format!(
            "data is for chain id {}, configured chain id is {}",
            found.chain_id, expected.chain_id
        )));
    }
    if found.genesis_hash != expected.genesis_hash {
        return Ok(Status::Incompatible(format!(
            "data is for genesis {}, the genesis file is {}",
            found.genesis_hash, expected.genesis_hash
        )));
    }
    Ok(Status::Compatible)
}

/// Delete the chain data (database, manifest, BFT watermark, peer cache),
/// keeping `validator_key.json`, `node_key` and anything else.
pub fn reset(data_dir: &Path) -> Result<(), String> {
    let db = db_path(data_dir);
    if db.exists() {
        fs::remove_dir_all(&db).map_err(|e| format!("removing {}: {}", db.display(), e))?;
    }
    // State-sync snapshots belong to the chain being wiped.
    let snapshots = snapshots_path(data_dir);
    if snapshots.exists() {
        fs::remove_dir_all(&snapshots)
            .map_err(|e| format!("removing {}: {}", snapshots.display(), e))?;
    }
    let extra = CHAIN_FILES
        .iter()
        .chain(std::iter::once(&MANIFEST))
        .map(|f| data_dir.join(f));
    for path in legacy_db_files(data_dir).into_iter().chain(extra) {
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("removing {}: {}", path.display(), e))?;
        }
    }
    Ok(())
}

/// Write the manifest (atomically) once the database holds this chain.
pub fn write_manifest(data_dir: &Path, manifest: &Manifest) -> Result<(), String> {
    let path = data_dir.join(MANIFEST);
    let tmp = data_dir.join(format!("{}.tmp", MANIFEST));
    let json = serde_json::to_vec_pretty(manifest).map_err(|e| e.to_string())?;
    fs::write(&tmp, json).map_err(|e| format!("writing {}: {}", tmp.display(), e))?;
    fs::rename(&tmp, &path).map_err(|e| format!("writing {}: {}", path.display(), e))
}

/// Check the data directory and, if it holds an incompatible chain, reset it
/// when `allow_reset`, or fail with instructions.
pub fn prepare(data_dir: &Path, expected: &Manifest, allow_reset: bool) -> Result<Status, String> {
    let status = check(data_dir, expected)?;
    if let Status::Incompatible(reason) = &status {
        if !allow_reset {
            return Err(format!(
                "{} cannot be used: {}. Delete its chain data (keep validator_key.json and \
                 node_key), or set NODE_STORAGE_RESET_ON_INCOMPATIBLE=true to do it automatically.",
                data_dir.display(),
                reason
            ));
        }
        reset(data_dir)?;
    }
    Ok(status)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nebula-datadir-{}-{}",
            std::process::id(),
            rand::random::<u64>()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn fake_db(dir: &Path) {
        fs::create_dir_all(db_path(dir)).unwrap();
        fs::write(db_path(dir).join("CURRENT"), "MANIFEST-000001\n").unwrap();
    }

    #[test]
    fn fresh_then_compatible() {
        let dir = tmp();
        let m = Manifest::new(7, b"genesis-a");
        assert_eq!(check(&dir, &m).unwrap(), Status::Fresh);
        fake_db(&dir);
        write_manifest(&dir, &m).unwrap();
        assert_eq!(check(&dir, &m).unwrap(), Status::Compatible);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn new_genesis_resets_chain_data_but_keeps_keys() {
        let dir = tmp();
        fake_db(&dir);
        write_manifest(&dir, &Manifest::new(7, b"genesis-a")).unwrap();
        fs::write(dir.join("validator_key.json"), "key").unwrap();
        fs::write(dir.join("node_key"), "nk").unwrap();
        fs::write(dir.join("bft_state.json"), "{}").unwrap();

        let next = Manifest::new(7, b"genesis-b");
        assert!(
            prepare(&dir, &next, false).is_err(),
            "refuses without opt-in"
        );
        assert!(dir.join("bft_state.json").exists(), "nothing deleted");

        assert!(matches!(
            prepare(&dir, &next, true).unwrap(),
            Status::Incompatible(_)
        ));
        assert!(!db_path(&dir).exists());
        assert!(!dir.join("bft_state.json").exists());
        assert!(!dir.join(MANIFEST).exists());
        assert!(dir.join("validator_key.json").exists());
        assert!(dir.join("node_key").exists());
        assert_eq!(check(&dir, &next).unwrap(), Status::Fresh);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn legacy_layout_and_format_bump_are_incompatible() {
        let dir = tmp();
        fs::write(dir.join("CURRENT"), "x").unwrap();
        fs::write(dir.join("000012.sst"), "x").unwrap();
        fs::write(dir.join("validator_key.json"), "key").unwrap();
        let m = Manifest::new(1, b"g");
        assert!(matches!(check(&dir, &m).unwrap(), Status::Incompatible(_)));
        reset(&dir).unwrap();
        assert!(!dir.join("CURRENT").exists() && !dir.join("000012.sst").exists());
        assert!(dir.join("validator_key.json").exists());

        fake_db(&dir);
        let mut old = m.clone();
        old.storage_format = STORAGE_FORMAT - 1;
        write_manifest(&dir, &old).unwrap();
        assert!(matches!(check(&dir, &m).unwrap(), Status::Incompatible(_)));
        fs::remove_dir_all(&dir).unwrap();
    }
}
