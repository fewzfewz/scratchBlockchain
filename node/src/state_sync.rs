//! State sync: start a new node from a snapshot instead of replaying every
//! block since genesis.
//!
//! **Serving.** A node with `state_sync.snapshot_interval = N` writes a
//! snapshot of its state right after committing every N-th block H, to
//! `<data_dir>/snapshots/<H>.snap` (the last two are kept), and serves them at
//! `GET /snapshots` and `GET /snapshots/<H>`. A snapshot holds:
//!
//! - the flat state (`State` column, without node-local `local:` keys) and
//!   every trie node reachable from the trie root: the complete consensus
//!   state after block H;
//! - blocks H-1 and H (H with its commit certificate);
//! - the validator set that certified H, which the next block's last commit
//!   is checked against.
//!
//! **Restoring.** A node with an empty database and `state_sync.enabled`
//! downloads the newest snapshot below its highest trusted checkpoint T from
//! one of `state_sync.rpc_servers` (untrusted) and checks it:
//!
//! - every trie node hashes to its key and the trie under the root is
//!   complete;
//! - block H extends block H-1, and the certifying set hashes to H-1's
//!   `next_validators_hash` and has signed H's commit certificate.
//!
//! The state itself is authenticated by the chain: block H+1's header commits
//! to the state after H (`state_root`), and the node checks that before
//! applying H+1. The node then syncs H+1, H+2, ... like any other, and cannot
//! leave sync below T, whose hash is trusted. A forged snapshot therefore
//! cannot get a node to follow a different chain: either the real H+1 does
//! not apply on top of it, or the forger's chain never reaches T's hash.
//!
//! Snapshots are taken on the consensus loop (the state must not change while
//! it is read), so on a large state only non-validator nodes should serve
//! them.

use common::consensus_types::validator_set_hash;
use common::types::Block;
use consensus::ValidatorInfo;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use storage::commitment::LtHash;
use storage::staged::{LOCAL_STATE_PREFIX, STATE_LTHASH_KEY};
use storage::trie::PatriciaTrie;
use storage::{ChainStore, ColumnFamily, WriteBatch, STATE_ROOT_KEY};

/// Node-local record (outside the state root) of the validator set that
/// certified the tip block.
pub const CERT_SET_KEY: &[u8] = b"local:consensus:cert_set";

/// Node-local record of the height a node was restored at (absent if it
/// started from genesis), to recognise a bad snapshot at the next block.
pub const RESTORED_AT_KEY: &[u8] = b"local:state_sync:restored_at";

/// The height this node was restored at by state sync, if it was.
pub fn restored_at(chain_store: &ChainStore) -> Option<u64> {
    let bytes = chain_store.get_state(RESTORED_AT_KEY).ok()??;
    Some(u64::from_le_bytes(bytes.try_into().ok()?))
}

const MAGIC: &[u8; 8] = b"NEBSNAP1";
/// Snapshots kept on disk by a serving node.
pub const KEEP_SNAPSHOTS: usize = 2;
/// Largest snapshot a restoring node downloads.
pub const MAX_SNAPSHOT_BYTES: u64 = 4 << 30;

const TAG_END: u8 = 0;
const TAG_BLOCK: u8 = 1;
const TAG_FLAT: u8 = 2;
const TAG_TRIE_NODE: u8 = 3;
const TAG_CERT_SET: u8 = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    pub height: u64,
    pub chain_id: u64,
    /// SHA-256 of the genesis file (as in the data-dir manifest), hex.
    pub genesis_hash: String,
    pub trie_root: [u8; 32],
    /// Encoded blocks H-1 and H.
    pub blocks: Vec<Vec<u8>>,
    pub flat: Vec<(Vec<u8>, Vec<u8>)>,
    pub trie_nodes: Vec<Vec<u8>>,
    /// JSON `Vec<ValidatorInfo>`, as stored under `CERT_SET_KEY`.
    pub cert_set: Vec<u8>,
}

// ----------------------------------------------------------------------------
// Encoding: magic, header, then tagged length-prefixed records.
// ----------------------------------------------------------------------------

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

impl Snapshot {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&self.height.to_le_bytes());
        out.extend_from_slice(&self.chain_id.to_le_bytes());
        put_bytes(&mut out, self.genesis_hash.as_bytes());
        out.extend_from_slice(&self.trie_root);
        for block in &self.blocks {
            out.push(TAG_BLOCK);
            put_bytes(&mut out, block);
        }
        for (key, value) in &self.flat {
            out.push(TAG_FLAT);
            put_bytes(&mut out, key);
            put_bytes(&mut out, value);
        }
        for node in &self.trie_nodes {
            out.push(TAG_TRIE_NODE);
            put_bytes(&mut out, node);
        }
        out.push(TAG_CERT_SET);
        put_bytes(&mut out, &self.cert_set);
        out.push(TAG_END);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, String> {
        let mut r = Reader { bytes, pos: 0 };
        if r.take(8)? != MAGIC {
            return Err("not a Nebula snapshot (bad magic)".into());
        }
        let mut snapshot = Snapshot {
            height: r.u64()?,
            chain_id: r.u64()?,
            ..Default::default()
        };
        snapshot.genesis_hash = String::from_utf8(r.bytes()?.to_vec())
            .map_err(|_| "genesis hash is not text".to_string())?;
        snapshot.trie_root = r
            .take(32)?
            .try_into()
            .map_err(|_| "truncated".to_string())?;
        loop {
            match r.take(1)?[0] {
                TAG_END => break,
                TAG_BLOCK => snapshot.blocks.push(r.bytes()?.to_vec()),
                TAG_FLAT => {
                    let key = r.bytes()?.to_vec();
                    snapshot.flat.push((key, r.bytes()?.to_vec()));
                }
                TAG_TRIE_NODE => snapshot.trie_nodes.push(r.bytes()?.to_vec()),
                TAG_CERT_SET => snapshot.cert_set = r.bytes()?.to_vec(),
                tag => return Err(format!("unknown record tag {}", tag)),
            }
        }
        if r.pos != bytes.len() {
            return Err("trailing bytes after the end record".into());
        }
        Ok(snapshot)
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self
            .pos
            .checked_add(n)
            .filter(|end| *end <= self.bytes.len())
            .ok_or_else(|| "snapshot is truncated".to_string())?;
        let out = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u64(&mut self) -> Result<u64, String> {
        let b: [u8; 8] = self.take(8)?.try_into().map_err(|_| "truncated")?;
        Ok(u64::from_le_bytes(b))
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let b: [u8; 4] = self.take(4)?.try_into().map_err(|_| "truncated")?;
        self.take(u32::from_le_bytes(b) as usize)
    }
}

// ----------------------------------------------------------------------------
// Serving
// ----------------------------------------------------------------------------

/// Snapshot of the committed state at the tip `height`. Call between blocks
/// (no stage open), so the state cannot change while it is read.
pub fn create(
    chain_store: &ChainStore,
    trie: &PatriciaTrie,
    height: u64,
    chain_id: u64,
    genesis_hash: &str,
) -> Result<Snapshot, String> {
    if height == 0 {
        return Err("no snapshot of genesis: start from the genesis file".into());
    }
    let mut blocks = Vec::with_capacity(2);
    for h in [height - 1, height] {
        let block = chain_store
            .get_block_by_height(h)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("block {} is not stored (pruned?)", h))?;
        blocks.push(block);
    }
    let mut flat: Vec<(Vec<u8>, Vec<u8>)> = chain_store
        .iter_state()
        .map_err(|e| e.to_string())?
        .filter(|(key, _)| !key.starts_with(LOCAL_STATE_PREFIX))
        .collect();
    flat.sort();
    let cert_set = chain_store
        .get_state(CERT_SET_KEY)
        .map_err(|e| e.to_string())?
        .unwrap_or_else(|| b"[]".to_vec());
    Ok(Snapshot {
        height,
        chain_id,
        genesis_hash: genesis_hash.to_string(),
        trie_root: trie.root_hash(),
        blocks,
        flat,
        trie_nodes: trie.export_reachable().map_err(|e| e.to_string())?,
        cert_set,
    })
}

fn snapshot_file(dir: &Path, height: u64) -> PathBuf {
    dir.join(format!("{}.snap", height))
}

/// Write `bytes` as the snapshot at `height` and drop all but the newest
/// `KEEP_SNAPSHOTS`.
pub fn save(dir: &Path, height: u64, bytes: &[u8]) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = snapshot_file(dir, height);
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).map_err(|e| format!("writing {}: {}", tmp.display(), e))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("writing {}: {}", path.display(), e))?;
    let all = list(dir);
    for (old, _) in all.iter().rev().skip(KEEP_SNAPSHOTS) {
        let _ = std::fs::remove_file(snapshot_file(dir, *old));
    }
    Ok(())
}

/// `(height, size in bytes)` of the stored snapshots, oldest first.
pub fn list(dir: &Path) -> Vec<(u64, u64)> {
    let mut out: Vec<(u64, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;
            let height = name.strip_suffix(".snap")?.parse().ok()?;
            Some((height, entry.metadata().ok()?.len()))
        })
        .collect();
    out.sort();
    out
}

/// The stored snapshot at `height`, as served.
pub fn read(dir: &Path, height: u64) -> Option<Vec<u8>> {
    std::fs::read(snapshot_file(dir, height)).ok()
}

// ----------------------------------------------------------------------------
// Restoring
// ----------------------------------------------------------------------------

/// A checked snapshot, ready to be written into an empty database.
pub struct Restore {
    pub height: u64,
    pub tip_hash: [u8; 32],
    /// State root after block H; block H+1's header must commit to it.
    pub state_root: [u8; 32],
    pub batch: WriteBatch,
}

/// Check `snapshot` for this chain and build the write batch that installs
/// it. `below` is the highest trusted checkpoint: the snapshot must be older,
/// so that sync has to reach the checkpoint (and its trusted hash) after it.
pub fn verify(
    snapshot: Snapshot,
    chain_id: u64,
    genesis_hash: &str,
    below: u64,
) -> Result<Restore, String> {
    if snapshot.chain_id != chain_id {
        return Err(format!(
            "snapshot is for chain {}, this node is on {}",
            snapshot.chain_id, chain_id
        ));
    }
    if !snapshot.genesis_hash.eq_ignore_ascii_case(genesis_hash) {
        return Err("snapshot is for a different genesis".into());
    }
    let height = snapshot.height;
    if height == 0 || height >= below {
        return Err(format!(
            "snapshot height {} must be between 1 and the trusted checkpoint {}",
            height, below
        ));
    }

    // Blocks H-1 and H, linked.
    let [parent_bytes, tip_bytes]: [Vec<u8>; 2] = snapshot
        .blocks
        .try_into()
        .map_err(|_| "snapshot must hold exactly blocks H-1 and H".to_string())?;
    let parent: Block = storage::decode_block(&parent_bytes)?;
    let tip: Block = storage::decode_block(&tip_bytes)?;
    if tip.header.slot != height || parent.header.slot + 1 != height {
        return Err("snapshot blocks are not H-1 and H".into());
    }
    if tip.header.parent_hash != parent.hash() {
        return Err("block H does not extend block H-1".into());
    }

    // The set that certified H: committed by H-1's header, and it signed H.
    let cert_set: Vec<ValidatorInfo> =
        serde_json::from_slice(&snapshot.cert_set).map_err(|e| format!("certifying set: {}", e))?;
    let committed = parent.header.next_validators_hash;
    if committed != [0; 32] && committed != validator_set_hash(&cert_set) {
        return Err("certifying set does not match block H-1's commitment".into());
    }
    crate::light_client::verify_finality(&tip, &cert_set).map_err(|e| format!("block H: {}", e))?;

    // The trie: complete and content-addressed under the root.
    let nodes: HashMap<[u8; 32], Vec<u8>> = snapshot
        .trie_nodes
        .into_iter()
        .map(|bytes| (Sha256::digest(&bytes).into(), bytes))
        .collect();
    let reachable = PatriciaTrie::verify_node_set(snapshot.trie_root, &nodes)?;

    // The flat state and its commitment.
    let mut lthash = LtHash::identity();
    let mut batch = WriteBatch::new();
    let mut previous: Option<&[u8]> = None;
    for (key, value) in &snapshot.flat {
        if key.starts_with(LOCAL_STATE_PREFIX) {
            return Err("snapshot holds node-local state".into());
        }
        // Sorted and unique (as iterated), so no key counts twice.
        if previous.is_some_and(|p| p >= key.as_slice()) {
            return Err("flat state is not sorted".into());
        }
        previous = Some(key);
        lthash.add(key, value);
        batch.put(ColumnFamily::State, key.clone(), value.clone());
    }
    let state_root = crate::state_root::compute(&lthash.checksum(), &snapshot.trie_root);

    for (hash, bytes) in nodes {
        if reachable.contains(&hash) {
            batch.put(ColumnFamily::Trie, hash.to_vec(), bytes);
        }
    }
    batch.put(
        ColumnFamily::Trie,
        b"root".to_vec(),
        snapshot.trie_root.to_vec(),
    );
    batch.put(
        ColumnFamily::State,
        CERT_SET_KEY.to_vec(),
        snapshot.cert_set,
    );
    batch.put(
        ColumnFamily::State,
        RESTORED_AT_KEY.to_vec(),
        height.to_le_bytes().to_vec(),
    );
    let tip_hash = tip.hash();
    for (block, bytes) in [(&parent, parent_bytes), (&tip, tip_bytes)] {
        let hash = block.hash();
        batch.put(ColumnFamily::Blocks, hash.to_vec(), bytes);
        batch.put(
            ColumnFamily::BlockHeights,
            block.header.slot.to_le_bytes().to_vec(),
            hash.to_vec(),
        );
    }
    batch.put(
        ColumnFamily::Meta,
        STATE_LTHASH_KEY.to_vec(),
        lthash.to_bytes(),
    );
    batch.put(
        ColumnFamily::Meta,
        STATE_ROOT_KEY.to_vec(),
        state_root.to_vec(),
    );
    batch.put(
        ColumnFamily::Meta,
        b"latest_height".to_vec(),
        height.to_le_bytes().to_vec(),
    );
    Ok(Restore {
        height,
        tip_hash,
        state_root,
        batch,
    })
}

/// Download and check the newest usable snapshot from the first server that
/// has one. Servers are untrusted: a bad snapshot is skipped.
pub async fn fetch(
    servers: &[String],
    chain_id: u64,
    genesis_hash: &str,
    below: u64,
) -> Result<Restore, String> {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .map_err(|e| e.to_string())?;
    let mut errors = Vec::new();
    for server in servers {
        let base = server.trim_end_matches('/');
        match fetch_from(&http, base, chain_id, genesis_hash, below).await {
            Ok(restore) => return Ok(restore),
            Err(e) => {
                tracing::warn!("State sync from {} failed: {}", base, e);
                errors.push(format!("{}: {}", base, e));
            }
        }
    }
    Err(format!("no usable snapshot ({})", errors.join("; ")))
}

#[derive(serde::Deserialize)]
struct Listed {
    height: u64,
    size: u64,
}

async fn fetch_from(
    http: &reqwest::Client,
    base: &str,
    chain_id: u64,
    genesis_hash: &str,
    below: u64,
) -> Result<Restore, String> {
    let listed: Vec<Listed> = http
        .get(format!("{}/snapshots", base))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .json()
        .await
        .map_err(|e| e.to_string())?;
    let pick = listed
        .iter()
        .filter(|s| s.height < below && s.size <= MAX_SNAPSHOT_BYTES)
        .max_by_key(|s| s.height)
        .ok_or_else(|| format!("no snapshot below the trusted checkpoint {}", below))?;
    tracing::info!(
        "📥 Downloading snapshot at height {} ({} MB) from {}",
        pick.height,
        pick.size / 1_000_000,
        base
    );
    let bytes = http
        .get(format!("{}/snapshots/{}", base, pick.height))
        .send()
        .await
        .map_err(|e| e.to_string())?
        .error_for_status()
        .map_err(|e| e.to_string())?
        .bytes()
        .await
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
        return Err("snapshot too large".into());
    }
    let snapshot = Snapshot::decode(&bytes)?;
    if snapshot.height != pick.height {
        return Err("served a different height than listed".into());
    }
    verify(snapshot, chain_id, genesis_hash, below)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encoding_roundtrips_and_rejects_garbage() {
        let snapshot = Snapshot {
            height: 7,
            chain_id: 1,
            genesis_hash: "0xabc".into(),
            trie_root: [3; 32],
            blocks: vec![vec![1, 2], vec![3]],
            flat: vec![(b"a".to_vec(), b"1".to_vec()), (b"b".to_vec(), vec![])],
            trie_nodes: vec![b"{}".to_vec()],
            cert_set: b"[]".to_vec(),
        };
        let bytes = snapshot.encode();
        assert_eq!(Snapshot::decode(&bytes).unwrap(), snapshot);
        assert!(Snapshot::decode(&bytes[..bytes.len() - 1]).is_err());
        assert!(Snapshot::decode(b"NEBSNAP0........").is_err());
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(Snapshot::decode(&extra).is_err());
    }

    #[test]
    fn save_keeps_the_newest_two() {
        let dir = tempfile::tempdir().unwrap();
        for h in [10, 20, 30] {
            save(dir.path(), h, b"x").unwrap();
        }
        assert_eq!(list(dir.path()), vec![(20, 1), (30, 1)]);
        assert_eq!(read(dir.path(), 30).as_deref(), Some(&b"x"[..]));
        assert!(read(dir.path(), 10).is_none());
    }
}
