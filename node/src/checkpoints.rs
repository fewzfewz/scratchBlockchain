//! Trusted checkpoints (weak subjectivity).
//!
//! Sync checks every block's commit certificate against the validator set
//! replayed up to it. That cannot tell a new node which chain is real: once
//! validators of an early period have unbonded, their old keys can sign a
//! complete alternative history (a long-range attack), and a node syncing
//! from genesis would accept whichever chain it is served first.
//!
//! An operator therefore pins one or more recent `(height, block hash)` pairs
//! from a source they trust (their own nodes, the explorer, other operators).
//! The node then
//!
//! - refuses to start if its stored block at a checkpoint height differs;
//! - drops a sync peer that serves a different block at a checkpoint height;
//! - stops with a fatal error if the checkpoint block itself does not extend
//!   its local chain (the chain below the checkpoint is a fork: wipe and
//!   resync) — the hash is trusted, so a peer cannot fake this;
//! - does not leave sync, and so does not vote, while it is below the
//!   highest checkpoint.
//!
//! A checkpoint is only as good as its age: it must be newer than the
//! unbonding period (`staking::UNBONDING_BLOCKS`), so that every validator
//! that could sign an alternative chain after it still has stake to slash.

use std::collections::BTreeMap;

pub type BlockHash = [u8; 32];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkpoints(BTreeMap<u64, BlockHash>);

/// What sync should do with a block at a checkpoint height.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// No checkpoint at this height, or the block matches and extends our tip.
    Ok,
    /// The peer served a different block at a checkpoint height.
    WrongBlock { height: u64 },
    /// The trusted block does not extend our chain: our chain below the
    /// checkpoint is a fork.
    LocalFork { height: u64 },
}

impl Checkpoints {
    /// Parse `(height, 0x-hex hash)` pairs. Duplicate heights must agree.
    pub fn parse<'a>(pairs: impl IntoIterator<Item = (u64, &'a str)>) -> Result<Self, String> {
        let mut map = BTreeMap::new();
        for (height, hash) in pairs {
            let bytes = hex::decode(hash.trim().trim_start_matches("0x"))
                .map_err(|_| format!("checkpoint at {}: hash is not hex", height))?;
            let hash: BlockHash = bytes
                .try_into()
                .map_err(|_| format!("checkpoint at {}: hash must be 32 bytes", height))?;
            if let Some(prev) = map.insert(height, hash) {
                if prev != hash {
                    return Err(format!("two different checkpoints at height {}", height));
                }
            }
        }
        Ok(Self(map))
    }

    /// `"h:0xhash,h:0xhash"` (the environment-variable form).
    pub fn parse_list(list: &str) -> Result<Vec<(u64, String)>, String> {
        list.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|item| {
                let (h, hash) = item
                    .split_once(':')
                    .ok_or_else(|| format!("checkpoint '{}' is not height:hash", item))?;
                let h = h
                    .trim()
                    .parse::<u64>()
                    .map_err(|_| format!("checkpoint '{}': bad height", item))?;
                Ok((h, hash.trim().to_string()))
            })
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn at(&self, height: u64) -> Option<&BlockHash> {
        self.0.get(&height)
    }

    /// The highest checkpoint height: sync must reach it before the node
    /// takes part in consensus.
    pub fn highest(&self) -> Option<u64> {
        self.0.keys().next_back().copied()
    }

    /// Check the stored chain at startup. `stored(h)` returns our block hash
    /// at `h`, or `None` if we do not have it (not synced yet, or pruned).
    pub fn check_local(
        &self,
        mut stored: impl FnMut(u64) -> Result<Option<BlockHash>, String>,
    ) -> Result<(), String> {
        for (height, want) in &self.0 {
            if let Some(have) = stored(*height)? {
                if have != *want {
                    return Err(format!(
                        "stored block at checkpoint height {} is 0x{}, the trusted checkpoint is 0x{}: \
                         this node synced a different chain. Wipe its data directory and resync.",
                        height,
                        hex::encode(have),
                        hex::encode(want)
                    ));
                }
            }
        }
        Ok(())
    }

    /// Check a block about to be applied by sync on top of our tip.
    pub fn check_synced(
        &self,
        height: u64,
        hash: &BlockHash,
        parent: &BlockHash,
        tip: &BlockHash,
    ) -> Verdict {
        match self.0.get(&height) {
            None => Verdict::Ok,
            Some(want) if want != hash => Verdict::WrongBlock { height },
            Some(_) if parent != tip => Verdict::LocalFork { height },
            Some(_) => Verdict::Ok,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(b: u8) -> String {
        format!("0x{}", hex::encode([b; 32]))
    }

    #[test]
    fn parse_and_query() {
        let cps = Checkpoints::parse([(10, h(1).as_str()), (20, h(2).as_str())]).unwrap();
        assert_eq!(cps.highest(), Some(20));
        assert_eq!(cps.at(10), Some(&[1; 32]));
        assert!(Checkpoints::parse([(1, "0x12")]).is_err());
        assert!(Checkpoints::parse([(1, h(1).as_str()), (1, h(2).as_str())]).is_err());

        let list = Checkpoints::parse_list(&format!("10:{}, 20:{}", h(1), h(2))).unwrap();
        assert_eq!(list.len(), 2);
        assert!(Checkpoints::parse_list("nonsense").is_err());
    }

    #[test]
    fn local_chain_must_match() {
        let cps = Checkpoints::parse([(10, h(1).as_str())]).unwrap();
        assert!(
            cps.check_local(|_| Ok(None)).is_ok(),
            "not synced that far yet"
        );
        assert!(cps.check_local(|_| Ok(Some([1; 32]))).is_ok());
        assert!(cps.check_local(|_| Ok(Some([9; 32]))).is_err());
    }

    #[test]
    fn sync_verdicts() {
        let cps = Checkpoints::parse([(10, h(1).as_str())]).unwrap();
        let tip = [5u8; 32];
        assert_eq!(cps.check_synced(9, &[7; 32], &tip, &tip), Verdict::Ok);
        assert_eq!(cps.check_synced(10, &[1; 32], &tip, &tip), Verdict::Ok);
        assert_eq!(
            cps.check_synced(10, &[2; 32], &tip, &tip),
            Verdict::WrongBlock { height: 10 }
        );
        // The trusted block, but it does not extend our tip.
        assert_eq!(
            cps.check_synced(10, &[1; 32], &[6; 32], &tip),
            Verdict::LocalFork { height: 10 }
        );
    }
}
