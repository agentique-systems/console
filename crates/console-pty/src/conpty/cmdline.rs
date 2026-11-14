//! Building the `CreateProcessW` command line and environment block (spec §6.6 "Launch Spec").

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

use super::ConptyError;

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;

/// Whether `CreateProcessW` would run `program` through `cmd.exe`: its name ends in `.bat` or
/// `.cmd`, in any letter case.
///
/// `cmd.exe` does not split its command line the way [`command_line`] quotes it, so an
/// argument such as `"&calc.exe` would run a second program. `ConptySession::spawn` therefore
/// refuses batch scripts with [`ConptyError::BatchScript`] (spec §13.2).
///
/// Win32 path normalization drops trailing dots and spaces from the last component, so
/// `x.bat. ` names `x.bat` and is recognized too. Verbatim paths (`\\?\…`) are not normalized
/// by Windows and are compared as they are.
pub(crate) fn is_batch_script(program: &Path) -> bool {
    const DOT: u16 = b'.' as u16;
    const SPACE: u16 = b' ' as u16;
    let wide: Vec<u16> = program.as_os_str().encode_wide().collect();
    let verbatim = wide.starts_with(&[BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH]);
    let mut name = wide.as_slice();
    if !verbatim {
        while let [rest @ .., DOT | SPACE] = name {
            name = rest;
        }
    }
    let Some(extension) = name.len().checked_sub(4).map(|at| &name[at..]) else {
        return false;
    };
    let lower = |unit: u16| match u8::try_from(unit) {
        Ok(byte) => u16::from(byte.to_ascii_lowercase()),
        Err(_) => unit,
    };
    [".bat", ".cmd"]
        .iter()
        .any(|known| extension.iter().map(|&unit| lower(unit)).eq(known.encode_utf16()))
}

/// Builds a NUL-terminated command line that `CommandLineToArgvW` and the MSVC runtime split
/// back into exactly `program` followed by `args`.
///
/// Programs that parse their command line differently (notably `cmd.exe /c`) need quoting of
/// their own; that belongs to the launch-spec layer above this crate. Batch scripts, which
/// Windows hands to `cmd.exe` implicitly, are refused before this is called
/// ([`is_batch_script`]).
pub(crate) fn command_line(program: &Path, args: &[OsString]) -> Result<Vec<u16>, ConptyError> {
    let program: Vec<u16> = program.as_os_str().encode_wide().collect();
    if program.contains(&0) {
        return Err(ConptyError::InvalidArgument("the program path contains a NUL character"));
    }
    if program.contains(&QUOTE) {
        // argv[0] is parsed without backslash escapes, so a quote cannot be represented.
        return Err(ConptyError::InvalidArgument("the program path contains a double quote"));
    }
    let mut line = Vec::with_capacity(program.len() + 3);
    line.push(QUOTE);
    line.extend_from_slice(&program);
    line.push(QUOTE);
    for arg in args {
        line.push(b' ' as u16);
        append_arg(&mut line, arg)?;
    }
    line.push(0);
    Ok(line)
}

/// Appends one argument using the MSVC runtime's quoting rules: backslashes are literal unless
/// they precede a double quote, in which case they are doubled and the quote is escaped.
fn append_arg(line: &mut Vec<u16>, arg: &OsStr) -> Result<(), ConptyError> {
    let arg: Vec<u16> = arg.encode_wide().collect();
    if arg.contains(&0) {
        return Err(ConptyError::InvalidArgument("an argument contains a NUL character"));
    }
    let needs_quotes = arg.is_empty()
        || arg.iter().any(|&c| matches!(c, 0x20 | 0x09 | 0x0A | 0x0B | 0x0D) || c == QUOTE);
    if !needs_quotes {
        line.extend_from_slice(&arg);
        return Ok(());
    }
    line.push(QUOTE);
    let mut backslashes = 0usize;
    for &c in &arg {
        if c == BACKSLASH {
            backslashes += 1;
            continue;
        }
        if c == QUOTE {
            // 2n+1 backslashes followed by a quote produce n backslashes and a literal quote.
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2 + 1));
        } else {
            line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
        }
        backslashes = 0;
        line.push(c);
    }
    // 2n backslashes before the closing quote produce n backslashes.
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
    line.push(QUOTE);
    Ok(())
}

/// Builds a Unicode environment block (`NAME=value\0…\0\0`) from an explicit variable list.
///
/// Names are compared case-insensitively, as Windows does: when a name occurs more than once
/// the last value wins. The block is sorted by upper-cased name, which is the order Windows
/// itself keeps.
pub(crate) fn environment_block(vars: &[(OsString, OsString)]) -> Result<Vec<u16>, ConptyError> {
    let mut entries: Vec<(String, Vec<u16>)> = Vec::with_capacity(vars.len());
    for (name, value) in vars {
        let name_w: Vec<u16> = name.encode_wide().collect();
        let value_w: Vec<u16> = value.encode_wide().collect();
        if name_w.is_empty() {
            return Err(ConptyError::InvalidArgument("an environment variable name is empty"));
        }
        if name_w.contains(&0) || value_w.contains(&0) {
            return Err(ConptyError::InvalidArgument(
                "an environment variable contains a NUL character",
            ));
        }
        // A leading '=' is allowed: Windows keeps per-drive directories in names like "=C:".
        if name_w[1..].contains(&(b'=' as u16)) {
            return Err(ConptyError::InvalidArgument("an environment variable name contains '='"));
        }
        let key = name.to_string_lossy().to_uppercase();
        let mut entry = name_w;
        entry.push(b'=' as u16);
        entry.extend_from_slice(&value_w);
        entry.push(0);
        match entries.iter_mut().find(|(k, _)| *k == key) {
            Some(existing) => existing.1 = entry,
            None => entries.push((key, entry)),
        }
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut block: Vec<u16> = entries.into_iter().flat_map(|(_, entry)| entry).collect();
    if block.is_empty() {
        // An empty block still needs its own terminator in addition to the final one.
        block.push(0);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStringExt;

    use proptest::prelude::*;
    use windows::Win32::Foundation::{HLOCAL, LocalFree};
    use windows::Win32::UI::Shell::CommandLineToArgvW;
    use windows::core::PCWSTR;

    use super::*;

    /// Splits a command line the way Windows does.
    fn split(line: &[u16]) -> Vec<OsString> {
        assert_eq!(line.last(), Some(&0));
        let mut count = 0i32;
        // SAFETY: `line` is NUL-terminated and `count` is a valid out-pointer.
        let argv = unsafe { CommandLineToArgvW(PCWSTR(line.as_ptr()), &mut count) };
        assert!(!argv.is_null());
        let mut out = Vec::new();
        for i in 0..count as usize {
            // SAFETY: `argv` points to `count` valid NUL-terminated strings.
            let arg = unsafe { (*argv.add(i)).as_wide() };
            out.push(OsString::from_wide(arg));
        }
        // SAFETY: `argv` was allocated by CommandLineToArgvW with LocalAlloc and is freed once.
        unsafe { LocalFree(Some(HLOCAL(argv.cast()))) };
        out
    }

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn plain_arguments_are_not_quoted() {
        let line = command_line(Path::new(r"C:\a\b.exe"), &[os("x"), os(r"y\z")]).unwrap();
        assert_eq!(line, utf16("\"C:\\a\\b.exe\" x y\\z\0"));
    }

    #[test]
    fn tricky_arguments_round_trip() {
        let args = [
            os(""),
            os("a b"),
            os(r#"say "hi""#),
            os(r"trailing\"),
            os(r"trailing space\ "),
            os(r#"\\"quoted\\""#),
            os("tab\there"),
            os("line\nbreak"),
            os(r"C:\Program Files\x\"),
            os("ünï©ødé 🚀"),
        ];
        let program = Path::new(r"C:\Program Files\app dir\app.exe");
        let line = command_line(program, &args).unwrap();
        let mut expected = vec![program.as_os_str().to_os_string()];
        expected.extend(args.iter().cloned());
        assert_eq!(split(&line), expected);
    }

    /// Review follow-up 4 (WP M1-07): everything Windows would hand to `cmd.exe` is detected.
    #[test]
    fn batch_scripts_are_recognized_by_extension() {
        for script in [
            r"C:\a\run.bat",
            r"C:\a\run.cmd",
            r"C:\a\RUN.BAT",
            r"C:\a\Run.CmD",
            r"C:\a b\run it.bat",
            // Win32 drops trailing dots and spaces, so these name `run.bat` as well.
            r"C:\a\run.bat.",
            r"C:\a\run.bat ",
            r"C:\a\run.cmd. . ",
            r"\\?\C:\a\run.bat",
            ".bat",
        ] {
            assert!(is_batch_script(Path::new(script)), "{script:?}");
        }
        for program in [
            r"C:\a\run.exe",
            r"C:\a\run.bat.exe",
            r"C:\a\run.batch",
            r"C:\a\run.cmdx",
            r"C:\a\runbat",
            r"C:\a\bat",
            r"C:\a.bat\run.exe",
            r"C:\a\run.com",
            // Verbatim paths are taken literally: this names a file called `run.bat.`.
            r"\\?\C:\a\run.bat.",
            "",
        ] {
            assert!(!is_batch_script(Path::new(program)), "{program:?}");
        }
    }

    #[test]
    fn nul_and_quote_in_program_are_rejected() {
        assert!(command_line(Path::new("C:\\a\0b.exe"), &[]).is_err());
        assert!(command_line(Path::new("C:\\a\"b.exe"), &[]).is_err());
        assert!(command_line(Path::new("C:\\a.exe"), &[os("x\0y")]).is_err());
    }

    proptest! {
        /// Whatever the arguments are, Windows splits the command line back into them.
        #[test]
        fn command_line_round_trips(
            args in proptest::collection::vec(
                proptest::collection::vec(
                    prop_oneof![
                        4 => Just('\\'),
                        4 => Just('"'),
                        2 => Just(' '),
                        1 => Just('\t'),
                        6 => proptest::char::range('!', '~'),
                        1 => any::<char>().prop_filter("no NUL", |c| *c != '\0'),
                    ],
                    0..12,
                ),
                0..6,
            )
        ) {
            let args: Vec<OsString> =
                args.into_iter().map(|chars| OsString::from(chars.into_iter().collect::<String>())).collect();
            let program = Path::new(r"C:\dir with space\prog.exe");
            let line = command_line(program, &args).unwrap();
            let mut expected = vec![program.as_os_str().to_os_string()];
            expected.extend(args.iter().cloned());
            prop_assert_eq!(split(&line), expected);
        }
    }

    #[test]
    fn environment_block_is_sorted_and_double_terminated() {
        let block =
            environment_block(&[(os("b"), os("2")), (os("A"), os("1")), (os("=C:"), os("C:\\x"))])
                .unwrap();
        assert_eq!(block, utf16("=C:=C:\\x\0A=1\0b=2\0\0"));
    }

    #[test]
    fn environment_block_last_value_wins_case_insensitively() {
        let block = environment_block(&[(os("Path"), os("one")), (os("PATH"), os("two"))]).unwrap();
        assert_eq!(block, utf16("PATH=two\0\0"));
    }

    #[test]
    fn empty_environment_block_has_two_terminators() {
        assert_eq!(environment_block(&[]).unwrap(), vec![0, 0]);
    }

    #[test]
    fn invalid_environment_entries_are_rejected() {
        assert!(environment_block(&[(os(""), os("x"))]).is_err());
        assert!(environment_block(&[(os("A=B"), os("x"))]).is_err());
        assert!(environment_block(&[(os("A\0"), os("x"))]).is_err());
        assert!(environment_block(&[(os("A"), os("x\0y"))]).is_err());
    }
}
