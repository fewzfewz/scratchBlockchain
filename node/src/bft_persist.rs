//! Durable BFT safety state: the lock, the valid value and the signing
//! watermark, which a validator must never lose (see `BftSafetyState`).
//!
//! It is written before every vote leaves the node, so the per-vote write
//! must be small. Locked and valid blocks (megabytes each with ML-DSA
//! signatures) are therefore kept apart, one file per block under
//! `bft_blocks/<hash>.bin` in the wire encoding. A block file is written
//! once, when the block is first locked or marked valid. `bft_state.json`
//! holds only heights, rounds, block hashes and the watermark.
//!
//! Every file is written to a temporary name, synced and renamed, and the
//! directory is synced. A block file is always written before the state
//! that refers to it, so a crash never leaves the state pointing at a
//! missing block.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use common::consensus_types::Step;
use common::types::Block;
use consensus::bft::BftSafetyState;
use serde::{Deserialize, Serialize};

const FORMAT: u32 = 2;

#[derive(Serialize, Deserialize)]
struct Meta {
    format: u32,
    height: u64,
    round: u64,
    /// (block hash hex, round)
    locked: Option<(String, u64)>,
    valid: Option<(String, u64)>,
    last_signed: Option<(u64, u64, Step)>,
    last_saved: u64,
}

/// The format before block files: whole blocks inside the JSON.
#[derive(Deserialize)]
struct LegacyState {
    safety: BftSafetyState,
}

pub struct BftStateStore {
    path: PathBuf,
    blocks_dir: PathBuf,
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    fs::File::open(dir)?.sync_all()
}

/// Write `content` to `path` atomically and durably.
fn write_durable(path: &Path, content: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(content)?;
        file.sync_all()?;
    }
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        sync_dir(dir)?;
    }
    Ok(())
}

impl BftStateStore {
    /// State at `path` (`bft_state.json`); block files next to it.
    pub fn new(path: PathBuf) -> Self {
        let blocks_dir = path
            .parent()
            .map(|d| d.join("bft_blocks"))
            .unwrap_or_else(|| PathBuf::from("bft_blocks"));
        Self { path, blocks_dir }
    }

    fn block_path(&self, hash_hex: &str) -> PathBuf {
        self.blocks_dir.join(format!("{}.bin", hash_hex))
    }

    /// Write the block file for `block` unless it exists; returns its hash.
    fn store_block(&self, block: &Block) -> io::Result<String> {
        let hash = hex::encode(block.hash());
        let path = self.block_path(&hash);
        if !path.exists() {
            fs::create_dir_all(&self.blocks_dir)?;
            let bytes = common::wire::encode(block).map_err(io::Error::other)?;
            write_durable(&path, &bytes)?;
        }
        Ok(hash)
    }

    pub fn save(&self, state: &BftSafetyState) -> io::Result<()> {
        let locked = match &state.locked {
            Some((block, round)) => Some((self.store_block(block)?, *round)),
            None => None,
        };
        let valid = match &state.valid {
            Some((block, round)) => Some((self.store_block(block)?, *round)),
            None => None,
        };
        let meta = Meta {
            format: FORMAT,
            height: state.height,
            round: state.round,
            locked,
            valid,
            last_signed: state.last_signed,
            last_saved: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        };
        let content = serde_json::to_vec(&meta).map_err(io::Error::other)?;
        write_durable(&self.path, &content)?;
        self.prune(&meta);
        Ok(())
    }

    /// Remove block files the state no longer refers to (best effort).
    fn prune(&self, meta: &Meta) {
        let Ok(entries) = fs::read_dir(&self.blocks_dir) else {
            return;
        };
        let keep: Vec<String> = [&meta.locked, &meta.valid]
            .into_iter()
            .flatten()
            .map(|(hash, _)| format!("{}.bin", hash))
            .collect();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !keep.contains(&name) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    fn load_block(&self, hash_hex: &str) -> Result<Block, String> {
        let path = self.block_path(hash_hex);
        let bytes = fs::read(&path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let block: Block =
            common::wire::decode(&bytes).map_err(|e| format!("{}: {}", path.display(), e))?;
        if hex::encode(block.hash()) != hash_hex {
            return Err(format!("{}: block hash does not match", path.display()));
        }
        Ok(block)
    }

    /// The saved state. A missing file yields `None` (first start). A file
    /// that exists but cannot be read or parsed, or that refers to a block
    /// file that is missing or damaged, is an error: starting without the
    /// watermark could make this validator double-sign.
    pub fn load(&self) -> Result<Option<BftSafetyState>, String> {
        let content = match fs::read(&self.path) {
            Ok(content) => content,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(self.refuse(&format!("cannot read it: {}", e))),
        };
        let meta = match serde_json::from_slice::<Meta>(&content) {
            Ok(meta) if meta.format == FORMAT => meta,
            Ok(meta) => {
                return Err(self.refuse(&format!("unknown format {}", meta.format)));
            }
            Err(e) => {
                return match serde_json::from_slice::<LegacyState>(&content) {
                    Ok(legacy) => Ok(Some(legacy.safety)),
                    Err(_) => Err(self.refuse(&e.to_string())),
                };
            }
        };
        let block_of = |entry: &Option<(String, u64)>| -> Result<Option<(Block, u64)>, String> {
            match entry {
                Some((hash, round)) => Ok(Some((
                    self.load_block(hash).map_err(|e| self.refuse(&e))?,
                    *round,
                ))),
                None => Ok(None),
            }
        };
        Ok(Some(BftSafetyState {
            height: meta.height,
            round: meta.round,
            locked: block_of(&meta.locked)?,
            valid: block_of(&meta.valid)?,
            last_signed: meta.last_signed,
        }))
    }

    fn refuse(&self, reason: &str) -> String {
        format!(
            "BFT safety state at {} is unreadable ({}). Refusing to start: \
             without it this validator could double-sign. Restore the file, or \
             delete it (and {}) only if you are certain this key has not signed \
             at the current chain height.",
            self.path.display(),
            reason,
            self.blocks_dir.display()
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(slot: u64) -> Block {
        let mut b = Block::genesis();
        b.header.slot = slot;
        b
    }

    fn state(locked: Option<u64>, valid: Option<u64>) -> BftSafetyState {
        BftSafetyState {
            height: 7,
            round: 2,
            locked: locked.map(|s| (block(s), 1)),
            valid: valid.map(|s| (block(s), 2)),
            last_signed: Some((7, 2, Step::Precommit)),
        }
    }

    #[test]
    fn round_trips_and_keeps_votes_small() {
        let dir = tempfile::tempdir().unwrap();
        let store = BftStateStore::new(dir.path().join("bft_state.json"));
        assert_eq!(store.load().unwrap(), None);

        let s = state(Some(5), Some(6));
        store.save(&s).unwrap();
        assert_eq!(store.load().unwrap(), Some(s));
        // The per-vote file holds hashes, not blocks.
        assert!(
            fs::metadata(dir.path().join("bft_state.json"))
                .unwrap()
                .len()
                < 1024
        );

        // A new lock: the old block file goes, the new one is kept.
        let s = state(Some(8), None);
        store.save(&s).unwrap();
        assert_eq!(store.load().unwrap(), Some(s));
        assert_eq!(
            fs::read_dir(dir.path().join("bft_blocks")).unwrap().count(),
            1
        );
    }

    #[test]
    fn a_missing_or_damaged_block_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let store = BftStateStore::new(dir.path().join("bft_state.json"));
        store.save(&state(Some(5), None)).unwrap();
        let file = fs::read_dir(dir.path().join("bft_blocks"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        fs::write(&file, b"garbage").unwrap();
        assert!(store.load().is_err());
        fs::remove_file(&file).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn garbage_state_refuses_and_legacy_state_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bft_state.json");
        let store = BftStateStore::new(path.clone());
        fs::write(&path, b"{not json").unwrap();
        assert!(store.load().is_err());

        let s = state(Some(5), None);
        let legacy = serde_json::json!({ "safety": s, "last_saved": 1 });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(store.load().unwrap(), Some(s));
    }
}
