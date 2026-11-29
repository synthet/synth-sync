use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// A device's long-lived Ed25519 public key ([S-VV-1] uses its [`ShortId`]).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub [u8; 32]);

/// First 8 bytes of a [`DeviceId`], big-endian. Key type for version vectors.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
pub struct ShortId(pub u64);

impl DeviceId {
    pub fn short(&self) -> ShortId {
        let mut b = [0u8; 8];
        b.copy_from_slice(&self.0[..8]);
        ShortId(u64::from_be_bytes(b))
    }

    /// Human-facing short form used in conflict file names ([S-RC-4]).
    pub fn base32_short(&self) -> String {
        base32_prefix(&self.0[..5], 7)
    }
}

fn base32_prefix(bytes: &[u8], chars: usize) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let mut buffer: u32 = 0;
    let mut bits = 0;
    for &b in bytes {
        buffer = (buffer << 8) | b as u32;
        bits += 8;
        while bits >= 5 && out.len() < chars {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    out
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}
impl fmt::Debug for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "DeviceId({})", &hex::encode(self.0)[..10])
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid id: {0}")]
pub struct IdParseError(String);

fn parse_hex<const N: usize>(s: &str) -> Result<[u8; N], IdParseError> {
    let v = hex::decode(s.trim()).map_err(|e| IdParseError(e.to_string()))?;
    v.try_into()
        .map_err(|_| IdParseError(format!("expected {N} bytes")))
}

impl FromStr for DeviceId {
    type Err = IdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_hex::<32>(s).map(DeviceId)
    }
}

/// Random 128-bit share identifier.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ShareId(pub [u8; 16]);

impl ShareId {
    pub fn random() -> Self {
        ShareId(rand::random())
    }
}
impl fmt::Display for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}
impl fmt::Debug for ShareId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ShareId({})", &hex::encode(self.0)[..8])
    }
}
impl FromStr for ShareId {
    type Err = IdParseError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        parse_hex::<16>(s).map(ShareId)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_and_short() {
        let d = DeviceId([0xAB; 32]);
        assert_eq!(d.to_string().parse::<DeviceId>().unwrap(), d);
        assert_eq!(d.short(), ShortId(0xABAB_ABAB_ABAB_ABAB));
        assert_eq!(d.base32_short().len(), 7);
        assert_eq!(DeviceId([0; 32]).base32_short(), "AAAAAAA");
    }
}
