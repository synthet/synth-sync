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
    Data(Vec<u8>),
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
}
