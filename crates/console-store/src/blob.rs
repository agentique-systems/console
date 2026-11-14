//! Content addresses for blobs (spec §10.1 "Assets: content-addressed files").

use std::fmt;
use std::str::FromStr;

use sha2::{Digest as _, Sha256};

/// The SHA-256 digest of a blob's bytes; its identity and its file name (spec §10.1).
///
/// Displayed and parsed as 64 lowercase hexadecimal characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct BlobId([u8; BlobId::LEN]);

impl BlobId {
    /// Length of a blob id in bytes.
    pub const LEN: usize = 32;

    /// Computes the id of `bytes`.
    pub fn of(bytes: &[u8]) -> Self {
        BlobId(Sha256::digest(bytes).into())
    }

    /// Wraps a digest that was computed elsewhere, for example read from a database row.
    pub const fn from_bytes(digest: [u8; BlobId::LEN]) -> Self {
        BlobId(digest)
    }

    /// The raw digest.
    pub const fn as_bytes(&self) -> &[u8; BlobId::LEN] {
        &self.0
    }

    /// The digest as 64 lowercase hexadecimal characters.
    pub fn to_hex(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

impl fmt::Debug for BlobId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "BlobId({self})")
    }
}

/// The text was not 64 lowercase hexadecimal characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a blob id is 64 lowercase hexadecimal characters")]
pub struct ParseBlobIdError;

impl FromStr for BlobId {
    type Err = ParseBlobIdError;

    /// Parses the canonical form only. Uppercase is rejected so that an id has exactly one
    /// spelling and therefore exactly one file name, including on case-sensitive file systems.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let text = text.as_bytes();
        if text.len() != BlobId::LEN * 2 {
            return Err(ParseBlobIdError);
        }
        let nibble = |c: u8| match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err(ParseBlobIdError),
        };
        let mut digest = [0u8; BlobId::LEN];
        for (byte, pair) in digest.iter_mut().zip(text.chunks_exact(2)) {
            *byte = nibble(pair[0])? << 4 | nibble(pair[1])?;
        }
        Ok(BlobId(digest))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn matches_the_published_sha256_test_vectors() {
        // FIPS 180-2 appendix B.1 and the empty-message digest.
        assert_eq!(
            BlobId::of(b"abc").to_hex(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            BlobId::of(b"").to_hex(),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn rejects_malformed_text() {
        let good = BlobId::of(b"abc").to_hex();
        assert!(good.parse::<BlobId>().is_ok());
        assert_eq!(good.to_uppercase().parse::<BlobId>(), Err(ParseBlobIdError));
        assert_eq!(good[1..].parse::<BlobId>(), Err(ParseBlobIdError));
        assert_eq!(format!("{good}0").parse::<BlobId>(), Err(ParseBlobIdError));
        assert_eq!(good.replace('a', "g").parse::<BlobId>(), Err(ParseBlobIdError));
        assert_eq!("".parse::<BlobId>(), Err(ParseBlobIdError));
        // Multi-byte characters must not panic on a byte-length coincidence.
        assert_eq!("é".repeat(32).parse::<BlobId>(), Err(ParseBlobIdError));
    }

    proptest! {
        #[test]
        fn hex_round_trips(digest in any::<[u8; 32]>()) {
            let id = BlobId::from_bytes(digest);
            let hex = id.to_hex();
            prop_assert_eq!(hex.len(), 64);
            prop_assert_eq!(hex.parse::<BlobId>(), Ok(id));
            prop_assert_eq!(format!("{id:?}"), format!("BlobId({hex})"));
        }

        #[test]
        fn parsing_arbitrary_text_never_panics(text in ".{0,80}") {
            if let Ok(id) = text.parse::<BlobId>() {
                prop_assert_eq!(id.to_hex(), text);
            }
        }
    }
}
