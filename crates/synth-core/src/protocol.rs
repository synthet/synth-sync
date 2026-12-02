//! Wire messages. Encoding: postcard, framed by the transport with a u32 length prefix.
use crate::{FileEntry, ShareId};
use serde::{Deserialize, Serialize};

pub const PROTOCOL_VERSION: u32 = 1;
pub const ALPN: &[u8] = b"synth-sync/1";
pub const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Entries per Index message.
pub const INDEX_BATCH: usize = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    /// First message on the control stream in each direction.
    Hello {
        version: u32,
        device_name: String,
        shares: Vec<ShareId>,
    },
    /// [S-IX-2] `full` marks the start of a full index for that share.
    Index {
        share: ShareId,
        entries: Vec<FileEntry>,
        full: bool,
    },
    /// [S-CT-2] request one block on a fresh bidirectional stream.
    BlockRequest {
        share: ShareId,
        hash: [u8; 32],
        index: u32,
    },
    BlockResponse(BlockResponse),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum BlockResponse {
    /// Encoded as bytes, not as a sequence of `u8`: same wire format in postcard, but one copy
    /// instead of a per-byte serde call for every 1 MiB block.
    Data(#[serde(with = "serde_bytes")] Vec<u8>),
    Unavailable,
    Denied,
}

pub fn encode(m: &Message) -> Vec<u8> {
    postcard::to_stdvec(m).expect("serialisation of owned message cannot fail")
}

pub fn decode(b: &[u8]) -> Result<Message, postcard::Error> {
    postcard::from_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip() {
        let m = Message::Hello {
            version: PROTOCOL_VERSION,
            device_name: "x".into(),
            shares: vec![ShareId([7; 16])],
        };
        assert_eq!(decode(&encode(&m)).unwrap(), m);
        assert!(decode(&[0xff, 0xff, 0xff]).is_err());
    }

    /// The `serde_bytes` encoding of block data is byte-identical to the original
    /// sequence-of-u8 encoding, so peers on either version interoperate.
    #[test]
    fn block_data_wire_format_unchanged() {
        #[derive(Serialize)]
        enum OldBlockResponse {
            Data(Vec<u8>),
        }
        #[derive(Serialize)]
        enum OldMessage {
            _Hello,
            _Index,
            _BlockRequest,
            BlockResponse(OldBlockResponse),
        }
        let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7) as u8).collect();
        let old = postcard::to_stdvec(&OldMessage::BlockResponse(OldBlockResponse::Data(
            data.clone(),
        )))
        .unwrap();
        let new = encode(&Message::BlockResponse(BlockResponse::Data(data.clone())));
        assert_eq!(old, new);
        assert_eq!(
            decode(&old).unwrap(),
            Message::BlockResponse(BlockResponse::Data(data))
        );
    }
}
