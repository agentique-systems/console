//! Single-use tokens (spec §4.3: "a per-run, single-use `token` issued with `Run`"; §4.9:
//! boundaries are verified because "they come from markers carrying that run's single-use
//! token, which only the integration inside the kernel knows").
//!
//! A token is 128 bits from the operating system's cryptographic random source, written as
//! 32 lower-case hex digits. It travels to the shell only over the kernel channel, never on a
//! command line or in an environment (spec §4.4 item 8), and comes back in the in-band markers.

use std::fmt;

use subtle::ConstantTimeEq;

use crate::error::KernelError;

/// Number of hex digits of a token.
pub const TOKEN_HEX_LEN: usize = 32;

/// A single-use token. `Debug` does not show it; [`Token::to_hex`] does, for the channel and
/// the markers only.
#[derive(Clone)]
pub struct Token([u8; 16]);

impl Token {
    /// A fresh token from the operating system's cryptographic random source.
    pub fn generate() -> Result<Token, KernelError> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).map_err(KernelError::Random)?;
        Ok(Token(bytes))
    }

    /// The token as 32 lower-case hex digits, as it appears on the channel and in markers.
    pub fn to_hex(&self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    /// Parses 32 lower-case hex digits. Anything else is not a token.
    pub fn from_hex(text: &str) -> Option<Token> {
        let bytes = text.as_bytes();
        if bytes.len() != TOKEN_HEX_LEN
            || !bytes.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
        {
            return None;
        }
        let mut out = [0u8; 16];
        for (i, pair) in bytes.chunks_exact(2).enumerate() {
            let text = std::str::from_utf8(pair).ok()?;
            out[i] = u8::from_str_radix(text, 16).ok()?;
        }
        Some(Token(out))
    }

    /// Whether `other` is the same token, compared in constant time.
    pub fn matches(&self, other: &Token) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_fresh_hex_and_round_trip() {
        let a = Token::generate().expect("random");
        let b = Token::generate().expect("random");
        assert!(!a.matches(&b), "two tokens are never equal");
        let hex = a.to_hex();
        assert_eq!(hex.len(), TOKEN_HEX_LEN);
        assert!(hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert!(Token::from_hex(&hex).expect("parses").matches(&a));
    }

    #[test]
    fn only_32_lower_case_hex_digits_are_a_token() {
        for bad in ["", "abc", &"A".repeat(32), &"g".repeat(32), &"0".repeat(31), &"0".repeat(33)] {
            assert!(Token::from_hex(bad).is_none(), "{bad:?}");
        }
        assert!(Token::from_hex(&"0".repeat(32)).is_some());
    }

    #[test]
    fn debug_never_shows_the_token() {
        let token = Token::generate().expect("random");
        assert!(!format!("{token:?}").contains(&token.to_hex()));
    }
}
