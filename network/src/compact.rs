//! Compact blocks: proposals and finalized blocks are gossiped as their
//! header plus transaction hashes, not whole.
//!
//! **Why.** An ML-DSA transfer is about 5.4 KB, so a full block is
//! megabytes. Every transaction has already been gossiped once on its own.
//! Sending it again inside every proposal and every finalized block
//! multiplied the traffic, and votes queued behind it.
//!
//! **How.**
//! 1. The sender gossips a [`CompactBlock`] (or a [`CompactProposal`]
//!    wrapping one): about 32 bytes per transaction.
//! 2. Each receiver checks the hashes against `header.extrinsics_root`
//!    before anything else, and a proposal's signature (it covers the
//!    header hash, so it needs no transactions).
//! 3. It fills in the transactions from its mempool and the
//!    [`TxCache`] of recently seen transactions.
//! 4. Anything missing is fetched with [`TxFetchRequest`] from the peer that
//!    relayed the block. That peer must have it: a node only forwards a
//!    compact block after rebuilding it.
//! 5. Until the block is complete, its gossip validation stays pending, so
//!    an incomplete block is never forwarded.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::sync::Arc;

use async_trait::async_trait;
use common::consensus_types::{CommitCertificate, Proposal, Vote};
use common::types::{Block, Hash, Header, Transaction};
use futures::prelude::*;
use libp2p::request_response::Codec;
use serde::{Deserialize, Serialize};

use crate::protocol::{read_length_prefixed, write_length_prefixed};

/// Looks up a pending transaction by `Transaction::hash` (the node's
/// mempool).
pub type TxLookup = Arc<dyn Fn(&Hash) -> Option<Transaction> + Send + Sync>;

/// Most transactions one fetch may ask for. A block holds at most a few
/// thousand.
pub const MAX_FETCH_HASHES: usize = 8192;

/// A block without its transactions' bodies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactBlock {
    pub header: Header,
    pub tx_hashes: Vec<Hash>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<CommitCertificate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<CommitCertificate>,
}

impl CompactBlock {
    pub fn from_block(block: &Block) -> Self {
        Self {
            header: block.header.clone(),
            tx_hashes: block.extrinsics.iter().map(Transaction::hash).collect(),
            commit: block.commit.clone(),
            last_commit: block.last_commit.clone(),
        }
    }

    /// Whether the hashes are the ones the header commits to. Checked before
    /// fetching anything, so a forged list costs the sender, not us.
    pub fn hashes_match_header(&self) -> bool {
        common::types::extrinsics_root_of_hashes(&self.tx_hashes) == self.header.extrinsics_root
    }

    /// The block, with the empty body: everything except transactions. Its
    /// hash is the full block's (the hash covers the header only).
    pub fn shell(&self) -> Block {
        Block {
            header: self.header.clone(),
            extrinsics: Vec::new(),
            commit: self.commit.clone(),
            last_commit: self.last_commit.clone(),
        }
    }

    /// The full block, given the transactions in `tx_hashes` order.
    pub fn into_block(self, extrinsics: Vec<Transaction>) -> Block {
        Block {
            header: self.header,
            extrinsics,
            commit: self.commit,
            last_commit: self.last_commit,
        }
    }
}

/// A proposal whose block is compact. Its signature covers the block hash,
/// which is the header hash, so it verifies without the transactions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactProposal {
    pub height: u64,
    pub round: u64,
    pub block: CompactBlock,
    #[serde(with = "serde_bytes")]
    pub signature: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub proposer: Vec<u8>,
    #[serde(default)]
    pub valid_round: Option<u64>,
}

impl CompactProposal {
    pub fn from_proposal(proposal: &Proposal) -> Self {
        Self {
            height: proposal.height,
            round: proposal.round,
            block: CompactBlock::from_block(&proposal.block),
            signature: proposal.signature.clone(),
            proposer: proposal.proposer.clone(),
            valid_round: proposal.valid_round,
        }
    }

    /// The proposal with `block` in place of the compact one.
    pub fn with_block(&self, block: Block) -> Proposal {
        Proposal {
            height: self.height,
            round: self.round,
            block,
            signature: self.signature.clone(),
            proposer: self.proposer.clone(),
            valid_round: self.valid_round,
        }
    }
}

/// What travels on the consensus topic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConsensusGossip {
    Vote(Vote),
    Proposal(Box<CompactProposal>),
}

/// What travels on the block topic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactBlockMessage {
    pub block: CompactBlock,
}

/// Recently seen transactions, by hash, up to `max_bytes` of encoded size
/// (oldest dropped first). Covers transactions the node did not admit to
/// its mempool, and lets this node serve a block's transactions to the peers
/// it forwarded the block to.
pub struct TxCache {
    txs: HashMap<Hash, (Transaction, usize)>,
    order: VecDeque<Hash>,
    bytes: usize,
    max_bytes: usize,
}

impl TxCache {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            txs: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            max_bytes,
        }
    }

    pub fn insert(&mut self, tx: Transaction) {
        let hash = tx.hash();
        if self.txs.contains_key(&hash) {
            return;
        }
        let size = common::wire::encoded_len(&tx);
        self.txs.insert(hash, (tx, size));
        self.order.push_back(hash);
        self.bytes += size;
        while self.bytes > self.max_bytes {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some((_, size)) = self.txs.remove(&old) {
                self.bytes -= size;
            }
        }
    }

    pub fn get(&self, hash: &Hash) -> Option<Transaction> {
        self.txs.get(hash).map(|(tx, _)| tx.clone())
    }

    pub fn len(&self) -> usize {
        self.txs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.txs.is_empty()
    }
}

/// A block being rebuilt: the transactions found so far, in block order.
pub struct Partial {
    pub hashes: Vec<Hash>,
    pub found: Vec<Option<Transaction>>,
}

impl Partial {
    /// Fill in what `lookup` has.
    pub fn new(hashes: &[Hash], lookup: impl Fn(&Hash) -> Option<Transaction>) -> Self {
        let found = hashes.iter().map(&lookup).collect();
        Self {
            hashes: hashes.to_vec(),
            found,
        }
    }

    pub fn missing(&self) -> Vec<Hash> {
        self.hashes
            .iter()
            .zip(&self.found)
            .filter(|(_, tx)| tx.is_none())
            .map(|(hash, _)| *hash)
            .collect()
    }

    /// Add fetched transactions. Each must be one we are missing (checked
    /// by hash, so a peer cannot substitute another transaction).
    pub fn fill(&mut self, txs: Vec<Transaction>) {
        let mut by_hash: HashMap<Hash, Transaction> =
            txs.into_iter().map(|tx| (tx.hash(), tx)).collect();
        for (hash, slot) in self.hashes.iter().zip(self.found.iter_mut()) {
            if slot.is_none() {
                *slot = by_hash.remove(hash);
            }
        }
    }

    /// All transactions, if none is missing.
    pub fn complete(self) -> Option<Vec<Transaction>> {
        self.found.into_iter().collect()
    }
}

// ============================================================================
// Transaction fetch protocol (`/nebula/txs/1.0.0`)
// ============================================================================

#[derive(Debug, Clone)]
pub struct TxFetchProtocol();

impl AsRef<str> for TxFetchProtocol {
    fn as_ref(&self) -> &str {
        "/nebula/txs/1.0.0"
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TxFetchRequest {
    pub hashes: Vec<Hash>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TxFetchResponse {
    pub txs: Vec<Transaction>,
}

#[derive(Clone, Default)]
pub struct TxFetchCodec;

fn invalid(e: impl ToString) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

#[async_trait]
impl Codec for TxFetchCodec {
    type Protocol = TxFetchProtocol;
    type Request = TxFetchRequest;
    type Response = TxFetchResponse;

    async fn read_request<T>(
        &mut self,
        _: &TxFetchProtocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let bytes = read_length_prefixed(io).await?;
        let request: TxFetchRequest = common::wire::decode(&bytes).map_err(invalid)?;
        if request.hashes.len() > MAX_FETCH_HASHES {
            return Err(invalid("too many hashes"));
        }
        Ok(request)
    }

    async fn read_response<T>(
        &mut self,
        _: &TxFetchProtocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        let bytes = read_length_prefixed(io).await?;
        common::wire::decode(&bytes).map_err(invalid)
    }

    async fn write_request<T>(
        &mut self,
        _: &TxFetchProtocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = common::wire::encode(&req).map_err(invalid)?;
        write_length_prefixed(io, &bytes).await
    }

    async fn write_response<T>(
        &mut self,
        _: &TxFetchProtocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = common::wire::encode(&res).map_err(invalid)?;
        write_length_prefixed(io, &bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use common::crypto::SigningKey;

    fn tx(nonce: u64) -> Transaction {
        let key = SigningKey::from_seed([4u8; 32]);
        let mut tx = Transaction::simple_transfer([0; 20], [1; 20], 7, nonce, 1);
        tx.sign_with(&key);
        tx
    }

    fn block(txs: Vec<Transaction>) -> Block {
        let mut header = Header::new([1; 32], 5);
        let hashes: Vec<Hash> = txs.iter().map(Transaction::hash).collect();
        header.extrinsics_root = common::types::extrinsics_root_of_hashes(&hashes);
        Block::new(header, txs)
    }

    #[test]
    fn rebuilds_the_same_block_and_is_small() {
        let txs: Vec<_> = (0..20).map(tx).collect();
        let full = block(txs.clone());
        let compact = CompactBlock::from_block(&full);
        assert!(compact.hashes_match_header());
        assert_eq!(compact.shell().hash(), full.hash());
        let full_len = common::wire::encoded_len(&full);
        let compact_len = common::wire::encoded_len(&compact);
        assert!(
            compact_len * 10 < full_len,
            "{} vs {}",
            compact_len,
            full_len
        );

        // Half from the "mempool", the rest fetched.
        let pool: HashMap<Hash, Transaction> = txs
            .iter()
            .step_by(2)
            .map(|t| (t.hash(), t.clone()))
            .collect();
        let mut partial = Partial::new(&compact.tx_hashes, |h| pool.get(h).cloned());
        assert_eq!(partial.missing().len(), 10);
        // A peer sending an unrelated transaction does not fill a gap.
        partial.fill(vec![tx(999)]);
        assert_eq!(partial.missing().len(), 10);
        partial.fill(txs.iter().skip(1).step_by(2).cloned().collect());
        let rebuilt = compact.into_block(partial.complete().unwrap());
        assert_eq!(rebuilt, full);
    }

    #[test]
    fn forged_hash_lists_are_caught() {
        let full = block((0..4).map(tx).collect());
        let mut compact = CompactBlock::from_block(&full);
        compact.tx_hashes.swap(0, 1);
        assert!(!compact.hashes_match_header());
        compact.tx_hashes.truncate(1);
        assert!(!compact.hashes_match_header());
    }

    #[test]
    fn cache_is_bounded_by_bytes() {
        let one = common::wire::encoded_len(&tx(0));
        let mut cache = TxCache::new(one * 3);
        for n in 0..5 {
            cache.insert(tx(n));
        }
        assert_eq!(cache.len(), 3);
        assert!(cache.get(&tx(0).hash()).is_none());
        assert!(cache.get(&tx(4).hash()).is_some());
    }
}
