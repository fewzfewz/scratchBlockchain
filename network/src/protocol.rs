use async_trait::async_trait;
use common::types::Block;
use futures::prelude::*;
use libp2p::request_response::Codec;
use serde::{Deserialize, Serialize};
use std::io;

#[derive(Debug, Clone)]
pub struct BlockExchangeProtocol();

#[derive(Clone, Default)]
pub struct BlockExchangeCodec;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockRequest {
    pub start_height: u64,
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct BlockResponse {
    pub blocks: Vec<Block>,
    /// Blocks already in wire encoding (as stored on disk), sent instead of
    /// `blocks` without decoding and re-encoding them. Never on the wire as
    /// a field: the message is byte-identical to one built from `blocks`.
    #[serde(skip)]
    pub encoded: Vec<Vec<u8>>,
}

impl BlockResponse {
    pub fn from_blocks(blocks: Vec<Block>) -> Self {
        Self {
            blocks,
            encoded: Vec::new(),
        }
    }

    /// A response from blocks in wire encoding (`common::wire`).
    pub fn from_encoded(encoded: Vec<Vec<u8>>) -> Self {
        Self {
            blocks: Vec::new(),
            encoded,
        }
    }

    /// The message bytes: MessagePack `{"blocks": [<block>, ...]}`, exactly
    /// what `common::wire::encode` produces for the same blocks.
    fn to_wire(&self) -> Result<Vec<u8>, String> {
        if self.encoded.is_empty() {
            return common::wire::encode(self);
        }
        let n = self.encoded.len();
        let mut out = Vec::with_capacity(16 + self.encoded.iter().map(Vec::len).sum::<usize>());
        out.push(0x81); // map with one entry
        out.push(0xa6); // str of 6 bytes
        out.extend_from_slice(b"blocks");
        if n < 16 {
            out.push(0x90 | n as u8);
        } else if n <= u16::MAX as usize {
            out.push(0xdc);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            out.push(0xdd);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        for block in &self.encoded {
            out.extend_from_slice(block);
        }
        Ok(out)
    }
}

impl AsRef<str> for BlockExchangeProtocol {
    fn as_ref(&self) -> &str {
        "/blockchain/sync/1.0.0"
    }
}

#[async_trait]
impl Codec for BlockExchangeCodec {
    type Protocol = BlockExchangeProtocol;
    type Request = BlockRequest;
    type Response = BlockResponse;

    async fn read_request<T>(
        &mut self,
        _protocol: &BlockExchangeProtocol,
        io: &mut T,
    ) -> io::Result<Self::Request>
    where
        T: AsyncRead + Unpin + Send,
    {
        let raw_bytes = read_length_prefixed(io).await?;
        common::wire::decode(&raw_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    async fn read_response<T>(
        &mut self,
        _protocol: &BlockExchangeProtocol,
        io: &mut T,
    ) -> io::Result<Self::Response>
    where
        T: AsyncRead + Unpin + Send,
    {
        let raw_bytes = read_length_prefixed(io).await?;
        common::wire::decode(&raw_bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    async fn write_request<T>(
        &mut self,
        _protocol: &BlockExchangeProtocol,
        io: &mut T,
        req: Self::Request,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = common::wire::encode(&req)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_length_prefixed(io, &bytes).await
    }

    async fn write_response<T>(
        &mut self,
        _protocol: &BlockExchangeProtocol,
        io: &mut T,
        res: Self::Response,
    ) -> io::Result<()>
    where
        T: AsyncWrite + Unpin + Send,
    {
        let bytes = res
            .to_wire()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        write_length_prefixed(io, &bytes).await
    }
}

/// Largest block-sync request/response accepted (a full batch of blocks).
pub const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

pub(crate) async fn read_length_prefixed<T>(io: &mut T) -> io::Result<Vec<u8>>
where
    T: AsyncRead + Unpin,
{
    let len = read_varint(io).await?;
    // The length comes from the peer: bound it before allocating.
    if len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("message of {} bytes exceeds {}", len, MAX_MESSAGE_BYTES),
        ));
    }
    let mut buf = vec![0u8; len];
    io.read_exact(&mut buf).await?;
    Ok(buf)
}

pub(crate) async fn write_length_prefixed<T>(io: &mut T, data: &[u8]) -> io::Result<()>
where
    T: AsyncWrite + Unpin,
{
    write_varint(io, data.len()).await?;
    io.write_all(data).await?;
    Ok(())
}

async fn read_varint<T>(io: &mut T) -> io::Result<usize>
where
    T: AsyncRead + Unpin,
{
    use unsigned_varint::decode;

    let mut buf = [0u8; 10];
    for i in 0..buf.len() {
        io.read_exact(&mut buf[i..i + 1]).await?;
        if buf[i] & 0x80 == 0 {
            let (value, _) = decode::usize(&buf[..=i])
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            return Ok(value);
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        "varint too long",
    ))
}

async fn write_varint<T>(io: &mut T, value: usize) -> io::Result<()>
where
    T: AsyncWrite + Unpin,
{
    use unsigned_varint::encode;

    let mut buf = encode::usize_buffer();
    let encoded = encode::usize(value, &mut buf);
    io.write_all(encoded).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::io::Cursor;

    fn create_test_block(height: u64) -> Block {
        use common::types::Header;
        Block {
            header: Header {
                parent_hash: [0u8; 32],
                slot: height,
                state_root: [0u8; 32],
                extrinsics_root: [0u8; 32],
                epoch: 0,
                validator_set_id: 0,
                signature: vec![],
                gas_used: 0,
                base_fee: 0,
                timestamp: 0,
                last_commit_hash: [0; 32],
                proposer: Vec::new(),
                next_validators_hash: [0; 32],
                seed_reveal: vec![],
                seed: [0; 32],
            },
            extrinsics: vec![],
            commit: None,
            last_commit: None,
        }
    }

    #[tokio::test]
    async fn test_request_response_roundtrip() {
        let mut codec = BlockExchangeCodec;
        let protocol = BlockExchangeProtocol();

        let original_request = BlockRequest {
            start_height: 100,
            limit: 50,
        };

        let mut write_buffer = Vec::new();
        let mut write_cursor = Cursor::new(&mut write_buffer);
        codec
            .write_request(&protocol, &mut write_cursor, original_request.clone())
            .await
            .unwrap();

        let mut read_cursor = Cursor::new(&write_buffer);
        let decoded_request = codec
            .read_request(&protocol, &mut read_cursor)
            .await
            .unwrap();

        assert_eq!(original_request, decoded_request);
    }

    #[tokio::test]
    async fn oversized_length_prefix_is_rejected_before_allocating() {
        let mut codec = BlockExchangeCodec;
        let protocol = BlockExchangeProtocol();
        // A peer claims a ~1 TB message (varint of 2^40).
        let mut buf = [0u8; 10];
        let prefix = unsigned_varint::encode::usize(1 << 40, &mut buf);
        let mut read_cursor = Cursor::new(prefix.to_vec());
        let err = codec
            .read_response(&protocol, &mut read_cursor)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[tokio::test]
    async fn test_multiple_messages_on_same_connection() {
        let mut codec = BlockExchangeCodec;
        let protocol = BlockExchangeProtocol();

        let mut write_buffer = Vec::new();
        let mut write_cursor = Cursor::new(&mut write_buffer);

        let req1 = BlockRequest {
            start_height: 1,
            limit: 10,
        };
        let req2 = BlockRequest {
            start_height: 11,
            limit: 10,
        };

        codec
            .write_request(&protocol, &mut write_cursor, req1.clone())
            .await
            .unwrap();
        codec
            .write_request(&protocol, &mut write_cursor, req2.clone())
            .await
            .unwrap();

        let mut read_cursor = Cursor::new(&write_buffer);
        let decoded1 = codec
            .read_request(&protocol, &mut read_cursor)
            .await
            .unwrap();
        let decoded2 = codec
            .read_request(&protocol, &mut read_cursor)
            .await
            .unwrap();

        assert_eq!(req1, decoded1);
        assert_eq!(req2, decoded2);
    }

    #[test]
    fn encoded_response_is_byte_identical() {
        for n in [0usize, 1, 15, 16, 17, 300] {
            let blocks: Vec<Block> = (0..n as u64).map(create_test_block).collect();
            let encoded: Vec<Vec<u8>> = blocks
                .iter()
                .map(|b| common::wire::encode(b).unwrap())
                .collect();
            let direct = BlockResponse::from_blocks(blocks).to_wire().unwrap();
            if n == 0 {
                // An empty encoded response falls back to the struct path.
                assert_eq!(
                    BlockResponse::from_encoded(encoded).to_wire().unwrap(),
                    direct
                );
                continue;
            }
            let raw = BlockResponse::from_encoded(encoded).to_wire().unwrap();
            assert_eq!(raw, direct, "n={}", n);
            let decoded: BlockResponse = common::wire::decode(&raw).unwrap();
            assert_eq!(decoded.blocks.len(), n);
        }
    }

    #[tokio::test]
    async fn test_response_roundtrip() {
        let mut codec = BlockExchangeCodec;
        let protocol = BlockExchangeProtocol();

        let original_response =
            BlockResponse::from_blocks(vec![create_test_block(100), create_test_block(101)]);

        let mut write_buffer = Vec::new();
        let mut write_cursor = Cursor::new(&mut write_buffer);
        codec
            .write_response(&protocol, &mut write_cursor, original_response.clone())
            .await
            .unwrap();

        let mut read_cursor = Cursor::new(&write_buffer);
        let decoded_response = codec
            .read_response(&protocol, &mut read_cursor)
            .await
            .unwrap();

        assert_eq!(
            original_response.blocks.len(),
            decoded_response.blocks.len()
        );
    }

    #[tokio::test]
    async fn test_invalid_json_returns_error() {
        let mut codec = BlockExchangeCodec;
        let protocol = BlockExchangeProtocol();

        let mut write_buffer = Vec::new();
        let invalid_data = b"not valid json";
        write_varint(&mut write_buffer, invalid_data.len())
            .await
            .unwrap();
        use futures::io::AsyncWriteExt;
        write_buffer.write_all(invalid_data).await.unwrap();

        let mut read_cursor = Cursor::new(&write_buffer);
        let result = codec.read_request(&protocol, &mut read_cursor).await;

        assert!(result.is_err(), "Invalid JSON should cause error");
        assert!(result.unwrap_err().kind() == io::ErrorKind::InvalidData);
    }
}
