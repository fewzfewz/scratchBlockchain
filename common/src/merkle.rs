//! # Binary Merkle tree (RFC 6962 style)
//!
//! - Leaves and internal nodes are hashed with different prefixes,
//!   `H(0x00 ‖ leaf)` and `H(0x01 ‖ left ‖ right)`, so a leaf can never be
//!   passed off as an internal node (second-preimage attack).
//! - A level with an odd number of nodes promotes its last node unchanged.
//!   The previous version duplicated it (`H(x ‖ x)`), the CVE-2012-2459
//!   pattern: lists `[a, b, c]` and `[a, b, c, c]` had the same root.
//! - The empty tree's root is all zeros.
//!
//! Not used for block or state roots (see `node::state_root` and the header's
//! extrinsics root); kept as a general utility with sound proofs.

use sha2::{Digest, Sha256};

const LEAF_PREFIX: u8 = 0x00;
const NODE_PREFIX: u8 = 0x01;

/// `H(0x00 ‖ data)`.
pub fn hash_leaf(data: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([LEAF_PREFIX]);
    h.update(data);
    h.finalize().into()
}

/// `H(0x01 ‖ left ‖ right)`.
pub fn hash_node(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update([NODE_PREFIX]);
    h.update(left);
    h.update(right);
    h.finalize().into()
}

/// Proof that `leaf` is at `leaf_index` in a tree of `leaf_count` leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleProof {
    /// Sibling hashes from the bottom up. Levels where the node was promoted
    /// (no sibling) contribute nothing.
    pub siblings: Vec<[u8; 32]>,
    /// For each sibling: `true` if the sibling is on the left.
    pub indices: Vec<bool>,
    /// The leaf data being proven (hashed with the leaf prefix).
    pub leaf: [u8; 32],
    pub leaf_index: usize,
    pub leaf_count: usize,
}

impl MerkleProof {
    /// Verify the proof against `root`. The path is recomputed from
    /// `leaf_index` and `leaf_count`, so the sibling sides cannot be chosen
    /// freely by the prover.
    pub fn verify(&self, root: &[u8; 32]) -> bool {
        if self.leaf_index >= self.leaf_count || self.siblings.len() != self.indices.len() {
            return false;
        }
        let mut current = hash_leaf(&self.leaf);
        let mut idx = self.leaf_index;
        let mut size = self.leaf_count;
        let mut used = 0;
        while size > 1 {
            let has_sibling = idx % 2 == 1 || idx + 1 < size;
            if has_sibling {
                let (Some(sibling), Some(&sibling_left)) =
                    (self.siblings.get(used), self.indices.get(used))
                else {
                    return false;
                };
                if sibling_left != (idx % 2 == 1) {
                    return false;
                }
                current = if sibling_left {
                    hash_node(sibling, &current)
                } else {
                    hash_node(&current, sibling)
                };
                used += 1;
            }
            idx /= 2;
            size = size.div_ceil(2);
        }
        used == self.siblings.len() && &current == root
    }
}

/// Merkle tree over 32-byte leaves.
#[derive(Debug, Clone)]
pub struct MerkleTree {
    leaves: Vec<[u8; 32]>,
    /// `levels[0]` = hashed leaves, last = `[root]`.
    levels: Vec<Vec<[u8; 32]>>,
}

impl MerkleTree {
    pub fn new(leaves: Vec<[u8; 32]>) -> Self {
        let mut levels = Vec::new();
        if !leaves.is_empty() {
            let mut level: Vec<[u8; 32]> = leaves.iter().map(hash_leaf).collect();
            while level.len() > 1 {
                let next = level
                    .chunks(2)
                    // A lone last node is promoted, not duplicated.
                    .map(|pair| match pair.get(1) {
                        Some(right) => hash_node(&pair[0], right),
                        None => pair[0],
                    })
                    .collect();
                levels.push(level);
                level = next;
            }
            levels.push(level);
        }
        Self { leaves, levels }
    }

    /// The root; all zeros for an empty tree.
    pub fn root(&self) -> [u8; 32] {
        self.levels
            .last()
            .and_then(|l| l.first())
            .copied()
            .unwrap_or([0u8; 32])
    }

    pub fn leaf_count(&self) -> usize {
        self.leaves.len()
    }

    pub fn get_leaf(&self, index: usize) -> Option<[u8; 32]> {
        self.leaves.get(index).copied()
    }

    pub fn generate_proof(&self, leaf_index: usize) -> Option<MerkleProof> {
        let leaf = *self.leaves.get(leaf_index)?;
        let mut siblings = Vec::new();
        let mut indices = Vec::new();
        let mut idx = leaf_index;
        for level in &self.levels[..self.levels.len().saturating_sub(1)] {
            let sibling = if idx % 2 == 1 {
                Some(idx - 1)
            } else {
                Some(idx + 1)
            }
            .filter(|s| *s < level.len());
            if let Some(s) = sibling {
                siblings.push(level[s]);
                indices.push(idx % 2 == 1);
            }
            idx /= 2;
        }
        Some(MerkleProof {
            siblings,
            indices,
            leaf,
            leaf_index,
            leaf_count: self.leaves.len(),
        })
    }

    pub fn verify_proof(&self, proof: &MerkleProof) -> bool {
        proof.leaf_count == self.leaves.len() && proof.verify(&self.root())
    }

    /// A tree over transaction hashes.
    pub fn from_transactions(txs: &[crate::types::Transaction]) -> Self {
        Self::new(txs.iter().map(|tx| tx.hash()).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaves(n: usize) -> Vec<[u8; 32]> {
        (0..n)
            .map(|i| {
                let mut leaf = [0u8; 32];
                leaf[0] = i as u8;
                leaf[1] = 0xaa;
                leaf
            })
            .collect()
    }

    #[test]
    fn empty_and_single() {
        assert_eq!(MerkleTree::new(vec![]).root(), [0u8; 32]);
        let leaf = [1u8; 32];
        assert_eq!(MerkleTree::new(vec![leaf]).root(), hash_leaf(&leaf));
    }

    #[test]
    fn two_leaves() {
        let l = leaves(2);
        assert_eq!(
            MerkleTree::new(l.clone()).root(),
            hash_node(&hash_leaf(&l[0]), &hash_leaf(&l[1]))
        );
    }

    #[test]
    fn proofs_verify_for_every_size_and_index() {
        for n in 1..=17 {
            let tree = MerkleTree::new(leaves(n));
            for i in 0..n {
                let proof = tree.generate_proof(i).unwrap();
                assert!(tree.verify_proof(&proof), "n={n} i={i}");
                let mut tampered = proof.clone();
                tampered.leaf = [0xff; 32];
                assert!(!tree.verify_proof(&tampered), "n={n} i={i}");
                if n > 1 {
                    let mut moved = proof.clone();
                    moved.leaf_index = (i + 1) % n;
                    assert!(!tree.verify_proof(&moved), "n={n} i={i} moved");
                }
            }
            assert!(tree.generate_proof(n).is_none());
        }
    }

    /// CVE-2012-2459: duplicating the last node made `[a, b, c]` and
    /// `[a, b, c, c]` share a root.
    #[test]
    fn duplicated_last_leaf_changes_the_root() {
        let l = leaves(3);
        let mut dup = l.clone();
        dup.push(l[2]);
        assert_ne!(MerkleTree::new(l).root(), MerkleTree::new(dup).root());
    }

    /// An internal node presented as a leaf does not verify.
    #[test]
    fn internal_node_is_not_a_leaf() {
        let l = leaves(4);
        let tree = MerkleTree::new(l.clone());
        let left = hash_node(&hash_leaf(&l[0]), &hash_leaf(&l[1]));
        let right = hash_node(&hash_leaf(&l[2]), &hash_leaf(&l[3]));
        let forged = MerkleProof {
            siblings: vec![right],
            indices: vec![false],
            leaf: left,
            leaf_index: 0,
            leaf_count: 2,
        };
        assert!(!forged.verify(&tree.root()));
    }
}
