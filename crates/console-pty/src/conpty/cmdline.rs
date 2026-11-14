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
    let path = effective_path(program);
    let Some(extension) = path.len().checked_sub(4).map(|at| &path[at..]) else {
        return false;
    };
    [".bat", ".cmd"].iter().any(|known| extension.iter().copied().eq(known.encode_utf16()))
}

/// Whether `program` is the Windows command interpreter: a file named `cmd.exe` (or `cmd`),
/// in any directory and any letter case. Its arguments are then quoted by
/// [`append_cmd_args`], because `cmd.exe` reads its command line by rules of its own.
pub(crate) fn is_cmd(program: &Path) -> bool {
    let path = effective_path(program);
    let name = path.rsplit(|&unit| unit == BACKSLASH || unit == b'/' as u16).next().unwrap_or(&[]);
    ["cmd.exe", "cmd"].iter().any(|known| name.iter().copied().eq(known.encode_utf16()))
}

/// `program` as Windows resolves its last component, in ASCII lower case: Win32 path
/// normalization drops trailing dots and spaces, except in verbatim paths (`\\?\…`).
fn effective_path(program: &Path) -> Vec<u16> {
    const DOT: u16 = b'.' as u16;
    const SPACE: u16 = b' ' as u16;
    let wide: Vec<u16> = program.as_os_str().encode_wide().collect();
    let verbatim = wide.starts_with(&[BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH]);
    let mut path = wide.as_slice();
    if !verbatim {
        while let [rest @ .., DOT | SPACE] = path {
            path = rest;
        }
    }
    path.iter()
        .map(|&unit| match u8::try_from(unit) {
            Ok(byte) => u16::from(byte.to_ascii_lowercase()),
            Err(_) => unit,
        })
        .collect()
}

/// Builds a NUL-terminated command line that `CommandLineToArgvW` and the MSVC runtime split
/// back into exactly `program` followed by `args`.
///
/// One program reads its command line differently and gets quoting of its own: `cmd.exe`
/// ([`is_cmd`], [`append_cmd_args`]). Batch scripts, which Windows hands to `cmd.exe`
/// implicitly, are refused before this is called ([`is_batch_script`]).
pub(crate) fn command_line(program: &Path, args: &[OsString]) -> Result<Vec<u16>, ConptyError> {
    let cmd = is_cmd(program);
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
    if cmd {
        append_cmd_args(&mut line, args)?;
    } else {
        for arg in args {
            line.push(b' ' as u16);
            append_arg(&mut line, arg)?;
        }
    }
    line.push(0);
    Ok(line)
}

/// What an argument of `cmd.exe` is, as far as building its command line goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmdSwitch {
    /// `/c`, `/k`, or `/r`: everything after it is the command to run.
    Run,
    /// Any other switch, such as `/d`, `/q`, or `/v:on`.
    Other,
}

/// Classifies an argument that comes before the command of `cmd.exe`: a switch is `/`, one
/// ASCII letter, and optionally `:` with letters or digits. Anything else is `None`,
/// including run-together forms such as `/d/c` or `/cdir`, which this adapter refuses rather
/// than guess where the command starts.
fn cmd_switch(arg: &[u16]) -> Option<CmdSwitch> {
    let ascii: Vec<u8> = arg.iter().map(|&unit| u8::try_from(unit).ok()).collect::<Option<_>>()?;
    let [b'/', letter, option @ ..] = ascii.as_slice() else {
        return None;
    };
    if !letter.is_ascii_alphabetic() {
        return None;
    }
    let runs_a_command = matches!(letter.to_ascii_lowercase(), b'c' | b'k' | b'r');
    match option {
        [] if runs_a_command => Some(CmdSwitch::Run),
        [] => Some(CmdSwitch::Other),
        [b':', value @ ..]
            if !runs_a_command
                && !value.is_empty()
                && value.iter().all(u8::is_ascii_alphanumeric) =>
        {
            Some(CmdSwitch::Other)
        }
        _ => None,
    }
}

/// Appends the arguments of `cmd.exe` so that **nothing in them is read as command syntax**
/// (review finding 1 of WP M1-07; spec §13.2).
///
/// `cmd.exe` does not split its command line into arguments. It reads switches, and after
/// `/c` or `/k` takes the rest of the line as a command, in which `& | < > ( ) ^` join,
/// redirect, group, and escape, `%NAME%` and (with delayed expansion) `!NAME!` are replaced
/// by variables, and only double quotes switch those meanings off. The quoting of
/// [`append_arg`] does not help there: `a&b` stays bare, and `\"` does not escape a quote for
/// `cmd.exe`. So for this one program the arguments are understood as follows.
///
/// * Arguments before `/c`, `/k`, or `/r` must be plain switches ([`cmd_switch`]). Anything
///   else is refused with [`ConptyError::InvalidArgument`].
/// * The arguments after it are **the command and its arguments, one each**: `["/c", "prog",
///   "a b"]` runs `prog` with the single argument `a b`. Each is passed on literally. A caller
///   cannot hand `cmd.exe` a ready-made command string with operators in it; a compound
///   command belongs in a script.
///
/// How each of the characters is made harmless:
///
/// | Characters | Treatment |
/// |---|---|
/// | `& \| < > ( ) ^ @ , ; =`, white space, anything else outside `A-Z a-z 0-9 - . / : \ _` | the argument is wrapped in double quotes, inside which `cmd.exe` takes them literally |
/// | `"` | written as `""` inside the quoted argument (backslashes before it are doubled, for the program that finally parses the line), so the quoted state never ends early |
/// | `%` | **escaped**: written as `%%cd:~,%`. Quotes do not stop `%NAME%` from being expanded; the inserted `%cd:~,%` expands to nothing and splits the name. This needs command extensions, so `/e:ON` is added |
/// | `!` | **made inert**: `/v:OFF` is added, which turns delayed expansion off for this `cmd.exe` |
/// | CR, LF | **refused** with [`ConptyError::InvalidArgument`]: a line break ends the command, quoted or not |
///
/// `/e:ON` and `/v:OFF` are added only when an argument contains `%` or `!`, come after the
/// caller's switches, and therefore override a `/e:off` or `/v:on` of the caller. `/s` is
/// always added, and the whole command is wrapped in one more pair of quotes: with `/s`,
/// `cmd.exe` removes exactly that pair and nothing else.
///
/// This protects the line `cmd.exe` itself parses. Two things are beyond it. A batch script
/// that re-expands its parameters (`%1` in an unquoted position) can still misuse them; that
/// is the script's side of the bargain. And `""` for a quote is what current C runtimes,
/// Rust, and .NET programs understand; a program that splits its command line with the C
/// runtime of before 2008 (`msvcrt.dll`) or with `CommandLineToArgvW` reads an argument
/// with an embedded quote differently. Nothing is executed in either case that the caller
/// did not name.
fn append_cmd_args(line: &mut Vec<u16>, args: &[OsString]) -> Result<(), ConptyError> {
    const NOT_A_SWITCH: &str = "cmd.exe: only switches such as /d or /q may come before /c or \
                                /k, each as an argument of its own";
    let args: Vec<Vec<u16>> = args.iter().map(|arg| arg.encode_wide().collect()).collect();
    let mut command_at = None;
    for (index, arg) in args.iter().enumerate() {
        match cmd_switch(arg).ok_or(ConptyError::InvalidArgument(NOT_A_SWITCH))? {
            CmdSwitch::Other => {}
            CmdSwitch::Run => {
                command_at = Some(index);
                break;
            }
        }
    }
    let (switches, command) = match command_at {
        Some(index) => (&args[..index], Some((&args[index], &args[index + 1..]))),
        None => (&args[..], None),
    };
    for switch in switches {
        line.push(b' ' as u16);
        line.extend_from_slice(switch);
    }
    let Some((run, tokens)) = command else {
        return Ok(());
    };
    let contains = |wanted: u8| tokens.iter().flatten().any(|&unit| unit == u16::from(wanted));
    if contains(0) {
        return Err(ConptyError::InvalidArgument("an argument contains a NUL character"));
    }
    if contains(b'\r') || contains(b'\n') {
        return Err(ConptyError::InvalidArgument(
            "cmd.exe: an argument contains a line break, which cannot be passed through cmd.exe",
        ));
    }
    if contains(b'%') {
        line.extend(" /e:ON".encode_utf16());
    }
    if contains(b'!') {
        line.extend(" /v:OFF".encode_utf16());
    }
    line.extend(" /s ".encode_utf16());
    line.extend_from_slice(run);
    if tokens.is_empty() {
        return Ok(());
    }
    line.push(b' ' as u16);
    line.push(QUOTE);
    for (index, token) in tokens.iter().enumerate() {
        if index > 0 {
            line.push(b' ' as u16);
        }
        append_cmd_token(line, token);
    }
    line.push(QUOTE);
    Ok(())
}

/// Appends one argument of a `cmd.exe` command (see [`append_cmd_args`]). It is left bare
/// only if every character is known to mean nothing to `cmd.exe`.
fn append_cmd_token(line: &mut Vec<u16>, token: &[u16]) {
    let harmless = |unit: u16| {
        u8::try_from(unit)
            .is_ok_and(|byte| byte.is_ascii_alphanumeric() || b"-./:\\_".contains(&byte))
    };
    // A bare trailing backslash is harmless here, but a script that quotes its parameter
    // (`"%~1"`) would turn it into an escaped quote for the next parser.
    let bare = !token.is_empty()
        && token.iter().all(|&unit| harmless(unit))
        && token.last() != Some(&BACKSLASH);
    if bare {
        line.extend_from_slice(token);
        return;
    }
    line.push(QUOTE);
    let mut backslashes = 0usize;
    for &unit in token {
        if unit == BACKSLASH {
            backslashes += 1;
        } else {
            if unit == QUOTE {
                // 2n backslashes, then `""`: n backslashes and a literal quote for the
                // program, and an even number of quotes for cmd.exe.
                line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
                line.push(QUOTE);
            } else if unit == u16::from(b'%') {
                line.extend("%%cd:~,".encode_utf16());
            }
            backslashes = 0;
        }
        line.push(unit);
    }
    // 2n backslashes before the closing quote produce n backslashes.
    line.extend(std::iter::repeat_n(BACKSLASH, backslashes));
    line.push(QUOTE);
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

    const CMD: &str = r"C:\Windows\System32\cmd.exe";

    /// The command line for `cmd.exe` with `args`, without the program and the NUL.
    fn cmd_tail(args: &[&str]) -> Result<String, ConptyError> {
        let args: Vec<OsString> = args.iter().map(|arg| os(arg)).collect();
        let line = command_line(Path::new(CMD), &args)?;
        let text = String::from_utf16(&line[..line.len() - 1]).expect("UTF-16");
        Ok(text.strip_prefix(&format!("\"{CMD}\"")).expect("the program comes first").to_owned())
    }

    #[test]
    fn the_command_interpreter_is_recognized_by_name() {
        for program in [
            CMD,
            r"C:\WINDOWS\SYSTEM32\CMD.EXE",
            r"C:\Windows\SysWOW64\Cmd.Exe",
            r"D:\tools\cmd",
            r"C:\Windows\System32\cmd.exe.",
            r"C:\Windows\System32\cmd.exe ",
            "C:/Windows/System32/cmd.exe",
            r"\\?\C:\Windows\System32\cmd.exe",
        ] {
            assert!(is_cmd(Path::new(program)), "{program:?}");
        }
        for program in [
            r"C:\Windows\System32\cmdkey.exe",
            r"C:\tools\mycmd.exe",
            r"C:\cmd.exe\prog.exe",
            r"C:\tools\cmd.com",
            r"C:\tools\run.cmd",
            r"\\?\C:\Windows\System32\cmd.exe.",
            "",
        ] {
            assert!(!is_cmd(Path::new(program)), "{program:?}");
        }
    }

    /// Review finding 1 of WP M1-07: what the old quoting did, and what is produced now.
    #[test]
    fn cmd_arguments_are_quoted_for_cmd() {
        // Bare where nothing can go wrong; `/s` and the outer quotes always.
        assert_eq!(cmd_tail(&["/d", "/c", "echo", "hello"]).unwrap(), r#" /d /s /c "echo hello""#);
        // Operators are quoted (they used to be emitted bare).
        assert_eq!(
            cmd_tail(&["/c", "prog", "a&b", "c|d", "<e>", "(f)", "g^h", "i j"]).unwrap(),
            r#" /s /c "prog "a&b" "c|d" "<e>" "(f)" "g^h" "i j"""#
        );
        // A quote is doubled (it used to become `\"`, which cmd.exe does not understand).
        assert_eq!(
            cmd_tail(&["/c", "prog", r#"x" & calc & "y"#]).unwrap(),
            r#" /s /c "prog "x"" & calc & ""y"""#
        );
        // Variables: `%` is escaped and needs extensions; `!` needs delayed expansion off.
        assert_eq!(
            cmd_tail(&["/d", "/c", "prog", "%OS%"]).unwrap(),
            r#" /d /e:ON /s /c "prog "%%cd:~,%OS%%cd:~,%"""#
        );
        assert_eq!(
            cmd_tail(&["/v:on", "/k", "prog", "!OS!"]).unwrap(),
            r#" /v:on /v:OFF /s /k "prog "!OS!"""#
        );
        // Backslashes: doubled before a quote and at the end of a quoted argument only.
        assert_eq!(
            cmd_tail(&["/c", r"C:\Program Files\x\p.exe", r"C:\dir\", r#"a\"b"#, r"c\d", ""])
                .unwrap(),
            r#" /s /c ""C:\Program Files\x\p.exe" "C:\dir\\" "a\\""b" c\d """"#
        );
        // Without a command there is nothing to quote.
        assert_eq!(cmd_tail(&[]).unwrap(), "");
        assert_eq!(cmd_tail(&["/d", "/q", "/t:0A"]).unwrap(), " /d /q /t:0A");
        assert_eq!(cmd_tail(&["/d", "/C"]).unwrap(), " /d /s /C");
    }

    #[test]
    fn what_cmd_cannot_carry_safely_is_refused() {
        // Something that is not a switch before the command.
        for args in [
            &["echo", "hi"][..],
            &["/d", "&calc", "/c", "x"],
            &["/d/c", "x"],
            &["/cecho", "hi"],
            &["/c:x", "y"],
            &["/v:", "/c", "x"],
            &["/v:on&calc", "/c", "x"],
            &["-c", "x"],
            &["", "/c", "x"],
        ] {
            assert!(
                matches!(cmd_tail(args), Err(ConptyError::InvalidArgument(why)) if why.contains("switches")),
                "{args:?}: {:?}",
                cmd_tail(args)
            );
        }
        // A line break ends the command whatever the quoting.
        for arg in ["a\nb", "a\rb", "\r\n"] {
            assert!(
                matches!(cmd_tail(&["/c", "prog", arg]), Err(ConptyError::InvalidArgument(why)) if why.contains("line break")),
                "{arg:?}"
            );
        }
        assert!(cmd_tail(&["/c", "prog", "a\0b"]).is_err());
        // The same characters are fine for every other program.
        command_line(Path::new(r"C:\a\b.exe"), &[os("a\nb"), os("echo"), os("&")]).unwrap();
    }

    /// What `cmd.exe` makes of the command string once it has removed the outer quotes:
    /// the positions that are outside every quoted region, and the string after `%`
    /// expansion (every `%cd:~,%` is nothing; any other `%name%` would be a variable).
    fn cmd_view(command: &str) -> (String, String) {
        let expanded = command.replace("%cd:~,%", "");
        let mut bare = String::new();
        let mut quoted = false;
        for character in command.chars() {
            if character == '"' {
                quoted = !quoted;
            } else if !quoted {
                bare.push(character);
            }
        }
        (bare, expanded)
    }

    /// Splits a command line by the documented rules of the C runtime since 2008, which
    /// Rust's and .NET's argument parsers share ("Parsing C command-line arguments"): white
    /// space separates arguments outside quotes; 2n backslashes before a quote are n
    /// backslashes and the quote delimits, 2n+1 are n backslashes and a literal quote; and
    /// inside a quoted part, `""` is a literal quote.
    ///
    /// `CommandLineToArgvW` is not used as the oracle here: it reads `""` the way the older
    /// runtime did (`"""""&"` gives `"&`, not `""&`), which is the limitation documented on
    /// `append_cmd_args`.
    fn crt_split(line: &str) -> Vec<OsString> {
        let chars: Vec<char> = line.chars().collect();
        let (mut args, mut current, mut started, mut quoted) =
            (Vec::new(), String::new(), false, false);
        let mut i = 0;
        while i < chars.len() {
            match chars[i] {
                '\\' => {
                    let run = chars[i..].iter().take_while(|&&c| c == '\\').count();
                    i += run;
                    started = true;
                    if chars.get(i) == Some(&'"') {
                        current.extend(std::iter::repeat_n('\\', run / 2));
                        if run % 2 == 1 {
                            current.push('"');
                            i += 1;
                        }
                    } else {
                        current.extend(std::iter::repeat_n('\\', run));
                    }
                }
                '"' => {
                    started = true;
                    if quoted && chars.get(i + 1) == Some(&'"') {
                        current.push('"');
                        i += 2;
                    } else {
                        quoted = !quoted;
                        i += 1;
                    }
                }
                ' ' | '\t' if !quoted => {
                    if started {
                        args.push(OsString::from(std::mem::take(&mut current)));
                        started = false;
                    }
                    i += 1;
                }
                other => {
                    current.push(other);
                    started = true;
                    i += 1;
                }
            }
        }
        if started {
            args.push(OsString::from(current));
        }
        args
    }

    #[test]
    fn the_reference_splitter_follows_the_documented_examples() {
        // The table of "Parsing C command-line arguments" (Microsoft Learn), without argv[0].
        let table: [(&str, &[&str]); 6] = [
            (r#""abc" d e"#, &["abc", "d", "e"]),
            (r#"a\\b d"e f"g h"#, &[r"a\\b", "de fg", "h"]),
            (r#"a\\\"b c d"#, &[r#"a\"b"#, "c", "d"]),
            (r#"a\\\\"b c" d e"#, &[r"a\\b c", "d", "e"]),
            (r#"a"b"" c d"#, &[r#"ab" c d"#]),
            (r#""" "a ""b"" c""#, &["", r#"a "b" c"#]),
        ];
        for (line, expected) in table {
            let expected: Vec<OsString> = expected.iter().map(|arg| os(arg)).collect();
            assert_eq!(crt_split(line), expected, "{line}");
        }
    }

    proptest! {
        /// Whatever the arguments are: outside quotes `cmd.exe` sees nothing but harmless
        /// characters and separating spaces, no `%` can pair up into a variable, and the
        /// program that finally splits the line gets the arguments back unchanged.
        #[test]
        fn cmd_command_lines_carry_arguments_literally(
            args in proptest::collection::vec(
                proptest::collection::vec(
                    prop_oneof![
                        6 => proptest::sample::select(
                            "&|<>()^%!\"\\ \t@,;=~'`*?$".chars().collect::<Vec<_>>()
                        ),
                        4 => proptest::char::range('a', 'f'),
                        1 => any::<char>().prop_filter(
                            "no NUL, CR, LF",
                            |c| !matches!(*c, '\0' | '\r' | '\n')
                        ),
                    ],
                    0..10,
                ),
                0..6,
            )
        ) {
            let args: Vec<String> = args.into_iter().map(|chars| chars.into_iter().collect()).collect();
            let mut all = vec!["/d", "/c", "prog"];
            all.extend(args.iter().map(String::as_str));
            let tail = cmd_tail(&all).unwrap();
            let has = |c: char| args.iter().any(|arg| arg.contains(c));
            let switches = format!(
                " /d{}{} /s /c \"",
                if has('%') { " /e:ON" } else { "" },
                if has('!') { " /v:OFF" } else { "" },
            );
            let command = tail
                .strip_prefix(&switches)
                .and_then(|rest| rest.strip_suffix('"'))
                .unwrap_or_else(|| panic!("unexpected shape: {tail}"));

            let (bare, expanded) = cmd_view(command);
            prop_assert!(
                bare.chars().all(|c| c.is_ascii_alphanumeric() || "-./:\\_ ".contains(c)),
                "outside quotes: {:?} in {}", bare, command
            );
            // Every `%` of an argument is followed by the splitter, so none can pair up.
            prop_assert_eq!(command.matches('%').count(), 3 * expanded.matches('%').count());
            prop_assert!(!command.replace("%%cd:~,%", "").contains('%'));

            // The program's own parser gets the arguments back unchanged.
            let mut expected = vec![os("prog")];
            expected.extend(args.iter().map(|arg| os(arg)));
            prop_assert_eq!(crt_split(&expanded), expected);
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
