//! Distribution names (spec §6.8, §13.1).
//!
//! A distribution name reaches Console from `wsl.exe --list`, the registry, a profile, or a
//! UNC path. It is untrusted text, and it ends up inside UNC paths and on the `wsl.exe` command
//! line, so it is validated wherever it is used.

/// Longest distribution name WSL registers (`LX_INIT_DISTRO_NAME_MAX` in the WSL sources).
pub const MAX_DISTRO_NAME_LEN: usize = 256;

/// Why a distribution name was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DistroNameError {
    /// The name is empty.
    #[error("the distribution name is empty")]
    Empty,
    /// The name is longer than [`MAX_DISTRO_NAME_LEN`].
    #[error("the distribution name has {len} characters; WSL allows {MAX_DISTRO_NAME_LEN}")]
    TooLong {
        /// Length of the refused name in bytes.
        len: usize,
    },
    /// The name contains a character WSL does not allow in a distribution name.
    #[error("the distribution name contains {ch:?}, which WSL does not allow")]
    InvalidCharacter {
        /// The first offending character.
        ch: char,
    },
    /// The name consists of dots only (`.`, `..`), which would be a path component with a
    /// meaning of its own inside `\\wsl.localhost\<name>\…`.
    #[error("the distribution name consists of dots only")]
    DotsOnly,
}

/// Checks a distribution name against the rule WSL applies when it registers one:
/// `^[a-zA-Z0-9._-]{1,256}$` (`s_ValidateDistroName` in the WSL service).
///
/// Console adds one rule: a name made of dots only is refused, because it would act as a `.` or
/// `..` component inside a `\\wsl.localhost\<name>\…` path. Every function of this crate that
/// takes a distribution name applies this check, so a name that passed it contains no path
/// separator, no quote, no whitespace, and no shell metacharacter (spec §13.1: names from the
/// system are untrusted text).
pub fn validate_distro_name(name: &str) -> Result<(), DistroNameError> {
    if name.is_empty() {
        return Err(DistroNameError::Empty);
    }
    if name.len() > MAX_DISTRO_NAME_LEN {
        return Err(DistroNameError::TooLong { len: name.len() });
    }
    if let Some(ch) =
        name.chars().find(|ch| !(ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-')))
    {
        return Err(DistroNameError::InvalidCharacter { ch });
    }
    if name.bytes().all(|b| b == b'.') {
        return Err(DistroNameError::DotsOnly);
    }
    Ok(())
}

/// True when two names denote the same distribution. WSL compares names without regard to
/// ASCII case (it refuses to register `ubuntu` next to `Ubuntu`).
pub(crate) fn same_distro(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_wsl_registers_are_accepted() {
        for name in ["Ubuntu", "Ubuntu-24.04", "docker-desktop", "my_distro.2", "a", "-x", "7"] {
            assert_eq!(validate_distro_name(name), Ok(()), "{name}");
        }
        assert_eq!(validate_distro_name(&"a".repeat(MAX_DISTRO_NAME_LEN)), Ok(()));
    }

    #[test]
    fn names_outside_the_wsl_rule_are_refused() {
        assert_eq!(validate_distro_name(""), Err(DistroNameError::Empty));
        assert_eq!(
            validate_distro_name(&"a".repeat(MAX_DISTRO_NAME_LEN + 1)),
            Err(DistroNameError::TooLong { len: MAX_DISTRO_NAME_LEN + 1 })
        );
        assert_eq!(validate_distro_name("."), Err(DistroNameError::DotsOnly));
        assert_eq!(validate_distro_name(".."), Err(DistroNameError::DotsOnly));
        let hostile = [
            ("Ubuntu; rm -rf ~", ';'),
            ("Ubuntu 24", ' '),
            ("a\\b", '\\'),
            ("a/b", '/'),
            ("a\"b", '"'),
            ("a'b", '\''),
            ("a\nb", '\n'),
            ("a\0b", '\0'),
            ("a$b", '$'),
            ("a`b", '`'),
            ("a%b", '%'),
            ("Übuntu", 'Ü'),
        ];
        for (name, ch) in hostile {
            assert_eq!(
                validate_distro_name(name),
                Err(DistroNameError::InvalidCharacter { ch }),
                "{name:?}"
            );
        }
    }

    #[test]
    fn distribution_names_compare_without_ascii_case() {
        assert!(same_distro("Ubuntu", "ubuntu"));
        assert!(!same_distro("Ubuntu", "Ubuntu-24.04"));
    }
}
