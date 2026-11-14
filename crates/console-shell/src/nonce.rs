//! The per-session nonce of the verified channel (spec §5.4 rule 2, ADR-008 decision 4).

use std::fmt;

use subtle::ConstantTimeEq;

/// Number of hex digits in a nonce: 128 bits.
const HEX_LEN: usize = 32;

/// Errors of this crate that are not about parsing a marker.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// The operating system's random source failed.
    #[error("the system random source failed: {0}")]
    Random(getrandom::Error),
    /// A nonce must be exactly 32 lowercase hex digits.
    #[error("a nonce is 32 lowercase hex digits")]
    InvalidNonce,
}

/// The secret that authenticates one session's verified channel (ADR-008 decision 4):
/// 128 random bits, written as 32 lowercase hex digits.
///
/// It travels to the injected script in the environment variable `CONSOLE_NONCE` and nowhere
/// else: never on a command line and never in a file. `Debug` does not print it.
#[derive(Clone)]
pub struct Nonce {
    hex: String,
}

impl Nonce {
    /// A fresh nonce from the operating system's random source.
    pub fn generate() -> Result<Nonce, ShellError> {
        let mut bytes = [0u8; HEX_LEN / 2];
        getrandom::fill(&mut bytes).map_err(ShellError::Random)?;
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut hex = String::with_capacity(HEX_LEN);
        for byte in bytes {
            hex.push(char::from(DIGITS[usize::from(byte >> 4)]));
            hex.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
        }
        Ok(Nonce { hex })
    }

    /// A nonce received from elsewhere (for example the WSL session host, which gets it from
    /// the daemon). Anything but 32 lowercase hex digits is refused.
    pub fn from_hex(hex: &str) -> Result<Nonce, ShellError> {
        let valid = hex.len() == HEX_LEN
            && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if valid { Ok(Nonce { hex: hex.to_owned() }) } else { Err(ShellError::InvalidNonce) }
    }

    /// The 32 hex digits. Put them in `CONSOLE_NONCE` only; do not log them.
    pub fn as_hex(&self) -> &str {
        &self.hex
    }

    /// Whether `candidate` is this nonce, compared in constant time (ADR-008 decision 4).
    /// A candidate of another length is rejected at once: the length is not a secret.
    pub(crate) fn matches(&self, candidate: &[u8]) -> bool {
        bool::from(self.hex.as_bytes().ct_eq(candidate))
    }
}

impl fmt::Debug for Nonce {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Nonce(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_nonces_are_32_lowercase_hex_digits_and_differ() {
        let a = Nonce::generate().expect("random source");
        let b = Nonce::generate().expect("random source");
        for nonce in [&a, &b] {
            assert_eq!(nonce.as_hex().len(), 32);
            assert!(
                nonce.as_hex().bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
            );
        }
        assert_ne!(a.as_hex(), b.as_hex(), "two nonces from the system source must differ");
    }

    #[test]
    fn debug_never_shows_the_nonce() {
        let nonce = Nonce::generate().expect("random source");
        let shown = format!("{nonce:?} {:#?}", Some(&nonce));
        assert!(!shown.contains(nonce.as_hex()));
        assert!(!shown.contains(&nonce.as_hex()[..8]));
    }

    #[test]
    fn from_hex_accepts_only_32_lowercase_hex_digits() {
        let good = "0123456789abcdef0123456789abcdef";
        assert_eq!(Nonce::from_hex(good).expect("valid").as_hex(), good);
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef;123456789abcdef",
        ] {
            assert!(matches!(Nonce::from_hex(bad), Err(ShellError::InvalidNonce)), "{bad:?}");
        }
    }

    #[test]
    fn matches_is_exact() {
        let nonce = Nonce::from_hex("0123456789abcdef0123456789abcdef").expect("valid");
        assert!(nonce.matches(b"0123456789abcdef0123456789abcdef"));
        assert!(!nonce.matches(b"0123456789abcdef0123456789abcdee"));
        assert!(!nonce.matches(b"0123456789abcdef0123456789abcde"));
        assert!(!nonce.matches(b""));
    }
}
