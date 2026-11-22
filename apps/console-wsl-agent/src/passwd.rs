//! The agent's user from `/etc/passwd` (spec §6.10: "The default shell is read from
//! `/etc/passwd` inside the distribution").
//!
//! The file is read directly, not through the C library's name service: the agent is a static
//! musl binary, and a WSL2 distribution's users are local accounts.

use std::io::Read;

/// The largest `/etc/passwd` read.
const MAX_PASSWD: u64 = 4 * 1024 * 1024;

/// One user's entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The login name.
    pub name: Vec<u8>,
    /// The home directory.
    pub home: Vec<u8>,
    /// The login shell; `/bin/sh` when the field is empty (POSIX).
    pub shell: Vec<u8>,
}

/// The entry of user ID `uid` in the text of a passwd file: the first line whose third field
/// is exactly `uid`. Lines that are not seven fields are skipped.
pub fn find(passwd: &[u8], uid: u32) -> Option<Entry> {
    let uid = uid.to_string();
    passwd.split(|byte| *byte == b'\n').find_map(|line| {
        let fields: Vec<&[u8]> = line.split(|byte| *byte == b':').collect();
        let [name, _, id, _, _, home, shell] = fields.as_slice() else { return None };
        if *id != uid.as_bytes() || name.is_empty() {
            return None;
        }
        let shell = if shell.is_empty() { b"/bin/sh".to_vec() } else { shell.to_vec() };
        Some(Entry { name: name.to_vec(), home: home.to_vec(), shell })
    })
}

/// The entry of `uid` in `/etc/passwd`.
pub fn lookup(uid: u32) -> Option<Entry> {
    let mut text = Vec::new();
    std::fs::File::open("/etc/passwd")
        .and_then(|file| file.take(MAX_PASSWD).read_to_end(&mut text))
        .ok()?;
    find(&text, uid)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWD: &[u8] = b"root:x:0:0:root:/root:/bin/bash\n\
        daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin\n\
        # a comment\n\
        broken:line\n\
        ada:x:1000:1000:Ada,,,:/home/ada:/usr/bin/zsh\n\
        empty:x:1001:1001::/home/empty:\n\
        ada2:x:10000:10000::/home/ada2:/bin/bash\n";

    #[test]
    fn the_user_is_found_by_exact_id() {
        let ada = find(PASSWD, 1000).unwrap();
        assert_eq!(ada.name, b"ada");
        assert_eq!(ada.home, b"/home/ada");
        assert_eq!(ada.shell, b"/usr/bin/zsh");
        assert_eq!(find(PASSWD, 10000).unwrap().name, b"ada2");
        assert_eq!(find(PASSWD, 100), None);
    }

    #[test]
    fn an_empty_shell_is_the_posix_shell() {
        assert_eq!(find(PASSWD, 1001).unwrap().shell, b"/bin/sh");
    }

    #[test]
    fn malformed_lines_are_skipped() {
        assert_eq!(find(b"x:1000\n:x:1000:1:::\n", 1000), None);
        assert_eq!(find(b"", 0), None);
    }
}
