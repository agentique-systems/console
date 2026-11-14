//! The two secrets of the verified channel (spec §5.4 rule 2; ADR-008 decision 4 as replaced
//! by Amendment B): the bootstrap token a shell is started with, and the fingerprints the
//! controller side keeps of it and of the session nonce.

use std::fmt;

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Number of hex digits in a bootstrap token and in a session nonce: 128 bits.
pub(crate) const HEX_LEN: usize = 32;

/// Errors of this crate that are not about parsing a marker.
#[derive(Debug, thiserror::Error)]
pub enum ShellError {
    /// The operating system's random source failed.
    #[error("the system random source failed: {0}")]
    Random(getrandom::Error),
    /// A bootstrap token must be exactly 32 lowercase hex digits.
    #[error("a bootstrap token is 32 lowercase hex digits")]
    InvalidToken,
}

/// Whether `field` is 32 lowercase hex digits: the form of both secrets.
pub(crate) fn is_secret_hex(field: &[u8]) -> bool {
    field.len() == HEX_LEN && field.iter().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// What a shell is given at start (ADR-008 Amendment B, "N0"): 128 random bits, written as 32
/// lowercase hex digits, that authenticate exactly one hello and nothing else.
///
/// It travels to the injected script in the environment variable
/// [`TOKEN_ENV`](crate::TOKEN_ENV) and nowhere else: never on a command line and never in a
/// file. The script removes it from the environment, makes the session nonce inside the
/// shell, and announces that nonce once, authenticated by this token. Everything that ran
/// before the script (a PowerShell profile, a system start-up file, a launcher program) may
/// have inherited the token; that is why it carries no authority after the hello.
///
/// `Debug` does not print it. The value is overwritten when it is dropped, as far as the
/// language allows without `unsafe` (a best effort: the compiler may remove a store to memory
/// that is about to be freed).
#[derive(Clone)]
pub struct BootstrapToken {
    hex: [u8; HEX_LEN],
}

impl BootstrapToken {
    /// A fresh token from the operating system's random source.
    pub fn generate() -> Result<BootstrapToken, ShellError> {
        let mut bytes = [0u8; HEX_LEN / 2];
        getrandom::fill(&mut bytes).map_err(ShellError::Random)?;
        const DIGITS: &[u8; 16] = b"0123456789abcdef";
        let mut hex = [0u8; HEX_LEN];
        for (index, byte) in bytes.iter().enumerate() {
            hex[2 * index] = DIGITS[usize::from(byte >> 4)];
            hex[2 * index + 1] = DIGITS[usize::from(byte & 0x0f)];
        }
        bytes.fill(0);
        Ok(BootstrapToken { hex })
    }

    /// A token received from elsewhere (for example the WSL session host, which gets it from
    /// the daemon). Anything but 32 lowercase hex digits is refused.
    pub fn from_hex(hex: &str) -> Result<BootstrapToken, ShellError> {
        let bytes: [u8; HEX_LEN] =
            hex.as_bytes().try_into().map_err(|_| ShellError::InvalidToken)?;
        if is_secret_hex(&bytes) {
            Ok(BootstrapToken { hex: bytes })
        } else {
            Err(ShellError::InvalidToken)
        }
    }

    /// The 32 hex digits. Put them in [`TOKEN_ENV`](crate::TOKEN_ENV) only; do not log them.
    pub fn as_hex(&self) -> &str {
        // The digits are ASCII by construction (`generate` and `from_hex` produce nothing
        // else), so this never takes the fallback.
        std::str::from_utf8(&self.hex).unwrap_or_default()
    }

    /// The fingerprint the controller side keeps instead of the token.
    pub(crate) fn fingerprint(&self) -> Fingerprint {
        Fingerprint::of(&self.hex)
    }
}

impl Drop for BootstrapToken {
    fn drop(&mut self) {
        self.hex.fill(0);
        // Keeps the store above from being seen as dead. Best effort, see the type's docs.
        std::hint::black_box(&self.hex);
    }
}

impl fmt::Debug for BootstrapToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BootstrapToken(<redacted>)")
    }
}

/// SHA-256 of a secret as it is written on the wire (32 hex digits).
///
/// The controller side keeps fingerprints and never the secrets themselves: recognising a
/// secret needs only an equality test, and a fingerprint of 128 random bits cannot be turned
/// back into them. So nothing that reads the controller's memory later learns a value that
/// would authenticate a marker.
///
/// The type has no `PartialEq` on purpose: [`Fingerprint::matches`] is the only comparison,
/// and it runs in constant time (ADR-008 decision 4).
#[derive(Clone)]
pub(crate) struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// The fingerprint of one payload field. The work depends on the field's length only.
    pub(crate) fn of(field: &[u8]) -> Fingerprint {
        let digest = Sha256::digest(field);
        let mut bytes = [0u8; 32];
        bytes.copy_from_slice(&digest);
        Fingerprint(bytes)
    }

    /// Whether both fingerprints are of the same secret, compared in constant time.
    pub(crate) fn matches(&self, other: &Fingerprint) -> bool {
        bool::from(self.0.ct_eq(&other.0))
    }
}

impl fmt::Debug for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Fingerprint(<redacted>)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fails to compile if [`Fingerprint`] ever gets a `==`: the trait lookup below is
    /// ambiguous for a type that implements `PartialEq`. The constant-time
    /// [`Fingerprint::matches`] must stay the only way to compare secrets.
    #[allow(dead_code)]
    const FINGERPRINT_HAS_NO_EQUALITY_OPERATOR: fn() = || {
        trait AmbiguousIfComparable<Marker> {
            fn check() {}
        }
        impl<T: ?Sized> AmbiguousIfComparable<()> for T {}
        struct Comparable;
        impl<T: ?Sized + PartialEq> AmbiguousIfComparable<Comparable> for T {}
        let _ = <Fingerprint as AmbiguousIfComparable<_>>::check;
        let _ = <BootstrapToken as AmbiguousIfComparable<_>>::check;
    };

    #[test]
    fn generated_tokens_are_32_lowercase_hex_digits_and_differ() {
        let a = BootstrapToken::generate().expect("random source");
        let b = BootstrapToken::generate().expect("random source");
        for token in [&a, &b] {
            assert_eq!(token.as_hex().len(), 32);
            assert!(is_secret_hex(token.as_hex().as_bytes()));
        }
        assert_ne!(a.as_hex(), b.as_hex(), "two tokens from the system source must differ");
    }

    #[test]
    fn debug_never_shows_a_secret() {
        let token = BootstrapToken::generate().expect("random source");
        let shown = format!("{token:?} {:#?} {:?}", Some(&token), token.fingerprint());
        assert!(!shown.contains(token.as_hex()));
        assert!(!shown.contains(&token.as_hex()[..8]));
        assert_eq!(format!("{token:?}"), "BootstrapToken(<redacted>)");
    }

    #[test]
    fn from_hex_accepts_only_32_lowercase_hex_digits() {
        let good = "0123456789abcdef0123456789abcdef";
        assert_eq!(BootstrapToken::from_hex(good).expect("valid").as_hex(), good);
        for bad in [
            "",
            "0123456789abcdef0123456789abcde",
            "0123456789abcdef0123456789abcdef0",
            "0123456789ABCDEF0123456789ABCDEF",
            "0123456789abcdef0123456789abcdeg",
            "0123456789abcdef;123456789abcdef",
            "0123456789abcdef0123456789abcd\u{e9}",
        ] {
            assert!(
                matches!(BootstrapToken::from_hex(bad), Err(ShellError::InvalidToken)),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_clone_is_the_same_token() {
        let token = BootstrapToken::generate().expect("random source");
        let copy = token.clone();
        assert_eq!(token.as_hex(), copy.as_hex());
        assert!(token.fingerprint().matches(&copy.fingerprint()));
    }

    #[test]
    fn fingerprints_match_only_the_same_bytes() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let fingerprint = Fingerprint::of(secret);
        assert!(fingerprint.matches(&Fingerprint::of(secret)));
        // Every single-digit change, a prefix, an extension, and another case.
        for index in 0..secret.len() {
            let mut other = *secret;
            other[index] = if other[index] == b'0' { b'1' } else { b'0' };
            assert!(!fingerprint.matches(&Fingerprint::of(&other)), "digit {index}");
        }
        assert!(!fingerprint.matches(&Fingerprint::of(&secret[..31])));
        assert!(!fingerprint.matches(&Fingerprint::of(b"0123456789abcdef0123456789abcdef0")));
        assert!(!fingerprint.matches(&Fingerprint::of(b"0123456789ABCDEF0123456789ABCDEF")));
        assert!(!fingerprint.matches(&Fingerprint::of(b"")));
    }

    /// The fingerprint is SHA-256 of the hex digits, and holds none of them.
    #[test]
    fn a_fingerprint_does_not_contain_the_secret() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let Fingerprint(bytes) = Fingerprint::of(secret);
        assert_ne!(&bytes, secret);
        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        // `printf %s 0123456789abcdef0123456789abcdef | sha256sum`
        assert_eq!(hex, "3eb1bd439947eb762998e566ccc2e099c791118b2f40579cc4f7da2b5061b7f9");
    }
}
