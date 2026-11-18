//! [`EnvBlock`]: an ordered set of environment variables with an explicit name-comparison rule
//! (spec §6.7 "Environment").

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ffi::{OsStr, OsString};

/// How variable names compare inside an [`EnvBlock`] (spec §6.7).
///
/// Windows treats `Path` and `PATH` as one variable; POSIX systems treat them as two. The rule
/// is a value rather than a `cfg`, so both behaviours are testable on every host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameCase {
    /// Names are compared exactly (Linux, macOS, WSL2).
    Sensitive,
    /// Names are compared without regard to case (Windows).
    Insensitive,
}

impl NameCase {
    /// The rule of the operating system this crate was compiled for.
    pub const NATIVE: NameCase =
        if cfg!(windows) { NameCase::Insensitive } else { NameCase::Sensitive };
}

/// Map key of one variable. A block only ever holds keys of one kind.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Key {
    /// [`NameCase::Sensitive`]: the name itself.
    Exact(OsString),
    /// [`NameCase::Insensitive`]: the name as upper-cased UTF-16 code units.
    Folded(Vec<u16>),
}

/// An environment block (spec §6.7 "Environment").
///
/// Names compare case-insensitively on Windows and exactly elsewhere (see [`NameCase`]); the
/// spelling a variable was first set with is kept. Iteration order is deterministic: sorted by
/// name under the block's comparison rule.
///
/// The block is a plain container and accepts any name and value. Entries an operating system
/// cannot represent are left out by the conversions that feed a spawn
/// ([`to_windows_block`](EnvBlock::to_windows_block)).
///
/// Values can be secrets (tokens, passwords in a profile), so `Debug` shows the comparison
/// rule, the number of variables and their names — never a value.
#[derive(Clone, PartialEq, Eq)]
pub struct EnvBlock {
    case: NameCase,
    vars: BTreeMap<Key, (OsString, OsString)>,
}

impl std::fmt::Debug for EnvBlock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        /// The names of a block as a list.
        struct Names<'a>(&'a EnvBlock);
        impl std::fmt::Debug for Names<'_> {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_list().entries(self.0.vars.values().map(|(name, _)| name)).finish()
            }
        }
        f.debug_struct("EnvBlock")
            .field("case", &self.case)
            .field("len", &self.vars.len())
            .field("names", &Names(self))
            .finish()
    }
}

impl EnvBlock {
    /// Creates an empty block whose names compare by `case`.
    pub fn new(case: NameCase) -> EnvBlock {
        EnvBlock { case, vars: BTreeMap::new() }
    }

    /// The environment of the calling process, with the native comparison rule.
    ///
    /// This is the Linux default for sessions (spec §6.7: "inherited from the session/systemd
    /// user environment") and the fallback a caller can use when a login-shell capture fails.
    pub fn from_process() -> EnvBlock {
        let mut block = EnvBlock::new(NameCase::NATIVE);
        for (name, value) in std::env::vars_os() {
            block.set(name, value);
        }
        block
    }

    /// The comparison rule of this block.
    pub fn case(&self) -> NameCase {
        self.case
    }

    /// Number of variables.
    pub fn len(&self) -> usize {
        self.vars.len()
    }

    /// Whether the block holds no variable.
    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }

    /// The value of `name`, if set.
    pub fn get(&self, name: &str) -> Option<&OsStr> {
        self.vars.get(&self.key(OsStr::new(name))).map(|(_, value)| value.as_os_str())
    }

    /// Sets `name` to `value`. If the variable already exists (under the block's comparison
    /// rule) its value is replaced and its first spelling is kept.
    pub fn set(&mut self, name: impl Into<OsString>, value: impl Into<OsString>) {
        let name = name.into();
        let value = value.into();
        let key = self.key(&name);
        match self.vars.entry(key) {
            Entry::Occupied(mut entry) => entry.get_mut().1 = value,
            Entry::Vacant(entry) => {
                entry.insert((name, value));
            }
        }
    }

    /// Removes `name` and returns its value, if it was set.
    pub fn remove(&mut self, name: &str) -> Option<OsString> {
        self.vars.remove(&self.key(OsStr::new(name))).map(|(_, value)| value)
    }

    /// Removes every variable whose name satisfies `remove`.
    pub(crate) fn remove_where(&mut self, mut remove: impl FnMut(&OsStr) -> bool) {
        self.vars.retain(|_, (name, _)| !remove(name));
    }

    /// All variables as `(name, value)`, sorted by name under the block's comparison rule.
    pub fn iter(&self) -> impl Iterator<Item = (&OsStr, &OsStr)> {
        self.vars.values().map(|(name, value)| (name.as_os_str(), value.as_os_str()))
    }

    /// All variables as owned pairs, in [`iter`](EnvBlock::iter) order (for
    /// `Command::env_clear().envs(..)` on POSIX systems).
    pub fn to_vec(&self) -> Vec<(OsString, OsString)> {
        self.vars.values().cloned().collect()
    }

    /// The block as `CreateProcessW` expects it with `CREATE_UNICODE_ENVIRONMENT` (spec §6.7):
    /// UTF-16 `NAME=value` records, each NUL-terminated, sorted case-insensitively by name, and
    /// closed by one more NUL. An empty block is exactly two NULs.
    ///
    /// Entries the format cannot carry are left out: an empty name, a NUL in the name or the
    /// value, or a `=` in the name after its first character (Windows itself uses names such as
    /// `=C:`). In a [`NameCase::Sensitive`] block, names that differ only by case are all
    /// emitted, in exact-name order; Windows will then use one of them.
    pub fn to_windows_block(&self) -> Vec<u16> {
        let mut records: Vec<(Vec<u16>, Vec<u16>, Vec<u16>)> = self
            .vars
            .values()
            .map(|(name, value)| (to_wide(name), to_wide(value)))
            .filter(|(name, value)| windows_representable(name, value))
            .map(|(name, value)| (fold(&name), name, value))
            .collect();
        let skipped = self.vars.len() - records.len();
        if skipped > 0 {
            tracing::warn!(skipped, "variables that a Windows environment block cannot carry");
        }
        records.sort();

        let mut block = Vec::new();
        for (_, name, value) in &records {
            block.extend_from_slice(name);
            block.push(u16::from(b'='));
            block.extend_from_slice(value);
            block.push(0);
        }
        if records.is_empty() {
            block.push(0);
        }
        block.push(0);
        block
    }

    fn key(&self, name: &OsStr) -> Key {
        match self.case {
            NameCase::Sensitive => Key::Exact(name.to_os_string()),
            NameCase::Insensitive => Key::Folded(fold(&to_wide(name))),
        }
    }
}

/// Whether `NAME=value` can be one record of a Windows environment block.
fn windows_representable(name: &[u16], value: &[u16]) -> bool {
    !name.is_empty()
        && !name.contains(&0)
        && !value.contains(&0)
        && !name[1..].contains(&u16::from(b'='))
}

/// `text` as UTF-16 code units.
#[cfg(windows)]
pub(crate) fn to_wide(text: &OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    text.encode_wide().collect()
}

/// `text` as UTF-16 code units. Bytes that are not UTF-8 (possible in POSIX environments) map to
/// the lone surrogates U+DC80..=U+DCFF, so distinct names stay distinct.
#[cfg(not(windows))]
pub(crate) fn to_wide(text: &OsStr) -> Vec<u16> {
    let mut wide = Vec::with_capacity(text.len());
    for chunk in text.as_encoded_bytes().utf8_chunks() {
        wide.extend(chunk.valid().encode_utf16());
        wide.extend(chunk.invalid().iter().map(|byte| 0xDC00 | u16::from(*byte)));
    }
    wide
}

/// Upper-cases every code unit of `name` (see [`fold_unit`]).
pub(crate) fn fold(name: &[u16]) -> Vec<u16> {
    name.iter().copied().map(fold_unit).collect()
}

/// Upper-cases one UTF-16 code unit the way Windows compares environment names: unit by unit,
/// without locale, and only where the upper-case form is again a single unit (so `ß` stays `ß`).
///
/// Windows uses its own table (`RtlUpcaseUnicodeChar`); this follows Unicode simple upper-casing,
/// which agrees with it for ASCII and for the letters found in real variable names.
pub(crate) fn fold_unit(unit: u16) -> u16 {
    if let Ok(ascii) = u8::try_from(unit)
        && ascii.is_ascii()
    {
        return u16::from(ascii.to_ascii_uppercase());
    }
    // `None` for surrogate halves: they have no case.
    let Some(ch) = char::from_u32(u32::from(unit)) else { return unit };
    let mut upper = ch.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(single), None) => u16::try_from(u32::from(single)).unwrap_or(unit),
        _ => unit,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fold_unit_is_per_unit_and_locale_free() {
        assert_eq!(fold_unit(u16::from(b'a')), u16::from(b'A'));
        assert_eq!(fold_unit(u16::from(b'Z')), u16::from(b'Z'));
        assert_eq!(fold_unit(u16::from(b'_')), u16::from(b'_'));
        assert_eq!(fold_unit(0x00E9), 0x00C9, "é -> É");
        assert_eq!(fold_unit(0x00DF), 0x00DF, "ß has no single-unit upper case");
        assert_eq!(fold_unit(0xD83D), 0xD83D, "surrogate halves are left alone");
    }

    #[test]
    fn representable_allows_a_leading_equals_only() {
        let w = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert!(windows_representable(&w("=C:"), &w("C:\\x")));
        assert!(windows_representable(&w("A"), &w("")));
        assert!(!windows_representable(&w(""), &w("x")));
        assert!(!windows_representable(&w("A=B"), &w("x")));
        assert!(!windows_representable(&w("A\0"), &w("x")));
        assert!(!windows_representable(&w("A"), &w("x\0y")));
    }
}
