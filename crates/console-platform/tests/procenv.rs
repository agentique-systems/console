//! Contract tests for `console_platform::procenv` that run the same way on every platform
//! (spec §6.7 "Process environment and terminal identity", §3.4 `LaunchSpec.env_overrides`,
//! §14.1 "Platform adapters: environment capture").

use std::ffi::{OsStr, OsString};

use console_platform::procenv::{
    EnvBlock, EnvError, Marker, NameCase, SessionIdentity, check_override, parse_env0,
    session_environment,
};
use proptest::prelude::*;

fn pairs(block: &EnvBlock) -> Vec<(String, String)> {
    block
        .iter()
        .map(|(name, value)| {
            (name.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())
        })
        .collect()
}

fn owned(list: &[(&str, &str)]) -> Vec<(String, String)> {
    list.iter().map(|(name, value)| ((*name).to_owned(), (*value).to_owned())).collect()
}

/// Splits a `CreateProcessW` environment block into its records, checking its framing.
fn parse_windows_block(block: &[u16]) -> Vec<(String, String)> {
    assert!(block.len() >= 2, "a block is at least two NULs: {block:?}");
    assert_eq!(&block[block.len() - 2..], &[0, 0], "a block ends with a double NUL");
    if block.len() == 2 {
        return Vec::new();
    }
    let records = &block[..block.len() - 2];
    records
        .split(|unit| *unit == 0)
        .map(|record| {
            assert!(!record.is_empty(), "no empty record inside a block");
            // A name may start with `=` (`=C:`), so the separator is searched after it.
            let equals = 1 + record[1..]
                .iter()
                .position(|unit| *unit == u16::from(b'='))
                .expect("every record is NAME=value");
            (
                String::from_utf16(&record[..equals]).unwrap(),
                String::from_utf16(&record[equals + 1..]).unwrap(),
            )
        })
        .collect()
}

// --- EnvBlock (required test 1) -------------------------------------------------------------

#[test]
fn insensitive_block_treats_path_and_path_as_one_variable_and_keeps_the_first_spelling() {
    let mut block = EnvBlock::new(NameCase::Insensitive);
    block.set("Path", r"C:\first");
    block.set("PATH", r"C:\second");
    assert_eq!(block.len(), 1);
    assert_eq!(block.get("path"), Some(OsStr::new(r"C:\second")));
    assert_eq!(block.get("PATH"), Some(OsStr::new(r"C:\second")));
    assert_eq!(pairs(&block), owned(&[("Path", r"C:\second")]), "first spelling, last value");

    assert_eq!(block.remove("pAtH"), Some(OsString::from(r"C:\second")));
    assert!(block.is_empty());
    assert_eq!(block.remove("Path"), None);
    assert_eq!(block.get("Path"), None);
}

#[test]
fn sensitive_block_keeps_both_spellings() {
    let mut block = EnvBlock::new(NameCase::Sensitive);
    block.set("Path", "first");
    block.set("PATH", "second");
    assert_eq!(block.len(), 2);
    assert_eq!(block.get("Path"), Some(OsStr::new("first")));
    assert_eq!(block.get("PATH"), Some(OsStr::new("second")));
    assert_eq!(block.get("path"), None);
    assert_eq!(block.remove("PATH"), Some(OsString::from("second")));
    assert_eq!(pairs(&block), owned(&[("Path", "first")]));
}

#[test]
fn iteration_order_is_deterministic_and_sorted_under_the_comparison_rule() {
    let names = ["zeta", "Alpha", "_under", "beta", "PATH", "Zulu"];
    for case in [NameCase::Insensitive, NameCase::Sensitive] {
        let mut forward = EnvBlock::new(case);
        let mut backward = EnvBlock::new(case);
        for name in names {
            forward.set(name, "v");
        }
        for name in names.iter().rev() {
            backward.set(*name, "v");
        }
        assert_eq!(forward, backward);
        assert_eq!(pairs(&forward), pairs(&backward), "{case:?}");
        assert_eq!(forward.to_vec(), backward.to_vec());
        let order: Vec<String> = pairs(&forward).into_iter().map(|(name, _)| name).collect();
        let expected: &[&str] = match case {
            // Compared upper-cased, as Windows does: `_` (0x5F) sorts after the letters.
            NameCase::Insensitive => &["Alpha", "beta", "PATH", "zeta", "Zulu", "_under"],
            NameCase::Sensitive => &["Alpha", "PATH", "Zulu", "_under", "beta", "zeta"],
        };
        assert_eq!(order, expected, "{case:?}");
    }
}

#[test]
fn to_vec_matches_iter_and_native_case_is_the_platform_rule() {
    let mut block = EnvBlock::new(NameCase::NATIVE);
    block.set("B", "2");
    block.set("A", "1");
    let listed: Vec<(OsString, OsString)> =
        block.iter().map(|(name, value)| (name.to_os_string(), value.to_os_string())).collect();
    assert_eq!(block.to_vec(), listed);
    assert_eq!(block.case(), NameCase::NATIVE);
    let expected = if cfg!(windows) { NameCase::Insensitive } else { NameCase::Sensitive };
    assert_eq!(NameCase::NATIVE, expected);
}

#[test]
fn from_process_holds_the_process_environment() {
    let block = EnvBlock::from_process();
    assert_eq!(block.case(), NameCase::NATIVE);
    let (name, value) = std::env::vars_os().next().expect("the test process has an environment");
    if let Some(name) = name.to_str() {
        assert_eq!(block.get(name), Some(value.as_os_str()));
    }
    assert!(block.get("PATH").is_some(), "PATH (any spelling on Windows) is present");
}

// --- to_windows_block (required test 2) -----------------------------------------------------

#[test]
fn an_empty_block_is_exactly_two_nuls() {
    assert_eq!(EnvBlock::new(NameCase::Insensitive).to_windows_block(), vec![0u16, 0]);
    assert_eq!(EnvBlock::new(NameCase::Sensitive).to_windows_block(), vec![0u16, 0]);
}

#[test]
fn windows_block_is_sorted_case_insensitively_and_double_nul_terminated() {
    let mut block = EnvBlock::new(NameCase::Insensitive);
    for (name, value) in [
        ("zeta", "z"),
        ("Path", r"C:\WINDOWS\system32;C:\tools"),
        ("_under", "u"),
        ("ALPHA", "a=b"),
        ("beta", ""),
        ("Ünïcode", "smile 😀 ok"),
    ] {
        block.set(name, value);
    }
    let wide = block.to_windows_block();
    let expected: Vec<u16> =
        "ALPHA=a=b\0beta=\0Path=C:\\WINDOWS\\system32;C:\\tools\0zeta=z\0_under=u\0Ünïcode=smile 😀 ok\0\0"
            .encode_utf16()
            .collect();
    assert_eq!(wide, expected);
    assert_eq!(parse_windows_block(&wide), pairs(&block), "round trip, in iteration order");
}

#[test]
fn windows_block_of_a_sensitive_block_is_still_sorted_case_insensitively() {
    let mut block = EnvBlock::new(NameCase::Sensitive);
    for name in ["b", "PATH", "A", "Path", "a"] {
        block.set(name, name.to_lowercase());
    }
    let names: Vec<String> =
        parse_windows_block(&block.to_windows_block()).into_iter().map(|(name, _)| name).collect();
    assert_eq!(names, ["A", "a", "b", "PATH", "Path"]);
}

#[test]
fn windows_block_leaves_out_what_the_format_cannot_carry() {
    let mut block = EnvBlock::new(NameCase::Insensitive);
    block.set("GOOD", "1");
    block.set("", "empty name");
    block.set("A=B", "equals in name");
    block.set("NUL\0NAME", "x");
    block.set("NULVALUE", "x\0y");
    block.set("=C:", r"C:\work");
    assert_eq!(
        parse_windows_block(&block.to_windows_block()),
        owned(&[("=C:", r"C:\work"), ("GOOD", "1")]),
        "Windows' own drive variables keep their leading '='"
    );
}

// --- session_environment (required test 3) --------------------------------------------------

const IDENTITY: SessionIdentity<'static> =
    SessionIdentity { kernel_session_id: "0193-session", console_version: "0.1.0", channel: "dev" };

fn login(case: NameCase) -> EnvBlock {
    let mut block = EnvBlock::new(case);
    for (name, value) in [
        ("PATH", "/usr/bin"),
        ("HOME", "/home/ada"),
        ("TERM", "dumb"),
        ("TERM_PROGRAM", "OtherTerminal"),
        ("TERM_PROGRAM_VERSION", "9.9"),
        ("COLORTERM", "24bit"),
        ("CONSOLE_KERNEL_SESSION_ID", "stale-session"),
        ("CONSOLE_INTERNAL_TOKEN", "secret"),
        ("CONSOLE_INTERNAL_", "secret"),
        ("CONSOLE_LOG", "trace"),
        ("CONSOLE_LOG_LEVEL", "debug"),
        ("CONSOLE_CROP_SOCKET", "/run/crop-of-another-session"),
        ("CONSOLE_CROP_TOKEN", "token-of-another-session"),
    ] {
        block.set(name, value);
    }
    block
}

/// `session_environment` for overrides that are valid.
fn session(login: EnvBlock, overrides: &[(String, String)]) -> EnvBlock {
    session_environment(login, &IDENTITY, overrides).expect("valid overrides")
}

#[test]
fn session_environment_sets_the_five_identity_variables() {
    for case in [NameCase::Sensitive, NameCase::Insensitive] {
        let env = session(login(case), &[]);
        assert_eq!(env.get("TERM"), Some(OsStr::new("xterm-256color")));
        assert_eq!(env.get("COLORTERM"), Some(OsStr::new("truecolor")));
        assert_eq!(env.get("TERM_PROGRAM"), Some(OsStr::new("Console")));
        assert_eq!(env.get("TERM_PROGRAM_VERSION"), Some(OsStr::new("0.1.0")));
        assert_eq!(env.get("CONSOLE_KERNEL_SESSION_ID"), Some(OsStr::new("0193-session")));
        assert_eq!(env.get("CONSOLE_CHANNEL"), Some(OsStr::new("dev")), "the daemon's channel");
        assert_eq!(env.get("PATH"), Some(OsStr::new("/usr/bin")), "login variables are kept");
        assert_eq!(env.get("HOME"), Some(OsStr::new("/home/ada")));
        assert_eq!(env.case(), case);
    }
}

#[test]
fn session_environment_sets_identity_on_an_empty_login_environment() {
    let env = session(EnvBlock::new(NameCase::Sensitive), &[]);
    assert_eq!(
        pairs(&env),
        owned(&[
            ("COLORTERM", "truecolor"),
            ("CONSOLE_CHANNEL", "dev"),
            ("CONSOLE_KERNEL_SESSION_ID", "0193-session"),
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Console"),
            ("TERM_PROGRAM_VERSION", "0.1.0"),
        ])
    );
}

#[test]
fn session_environment_removes_internal_variables() {
    for case in [NameCase::Sensitive, NameCase::Insensitive] {
        let env = session(login(case), &[]);
        for internal in
            ["CONSOLE_INTERNAL_TOKEN", "CONSOLE_INTERNAL_", "CONSOLE_LOG", "CONSOLE_LOG_LEVEL"]
        {
            assert_eq!(env.get(internal), None, "{internal} must not reach a session ({case:?})");
        }
    }
}

/// CROP variables belong to one session. What the daemon inherited from the session it was
/// started in must not be handed to another; the daemon sets fresh ones.
#[test]
fn session_environment_removes_inherited_crop_variables() {
    for case in [NameCase::Sensitive, NameCase::Insensitive] {
        let env = session(login(case), &[]);
        assert_eq!(env.get("CONSOLE_CROP_SOCKET"), None, "{case:?}");
        assert_eq!(env.get("CONSOLE_CROP_TOKEN"), None, "{case:?}");
        assert!(env.iter().all(|(name, _)| !name.to_string_lossy().starts_with("CONSOLE_CROP_")));

        // The fresh ones arrive like any other override and are kept.
        let fresh = owned(&[("CONSOLE_CROP_SOCKET", "/run/fresh"), ("CONSOLE_CROP_TOKEN", "new")]);
        let env = session(login(case), &fresh);
        assert_eq!(env.get("CONSOLE_CROP_SOCKET"), Some(OsStr::new("/run/fresh")));
        assert_eq!(env.get("CONSOLE_CROP_TOKEN"), Some(OsStr::new("new")));
    }
}

#[test]
fn removed_variables_are_matched_under_the_blocks_comparison_rule() {
    let mut windows = EnvBlock::new(NameCase::Insensitive);
    windows.set("Console_Internal_Token", "secret");
    windows.set("console_log", "trace");
    windows.set("Console_Crop_Token", "stale");
    let env = session(windows, &[]);
    assert_eq!(env.get("CONSOLE_INTERNAL_TOKEN"), None);
    assert_eq!(env.get("CONSOLE_LOG"), None);
    assert_eq!(env.get("CONSOLE_CROP_TOKEN"), None);

    // On a case-sensitive system these are different, unrelated variables.
    let mut posix = EnvBlock::new(NameCase::Sensitive);
    posix.set("console_internal_token", "not ours");
    posix.set("console_crop_token", "not ours either");
    let env = session(posix, &[]);
    assert_eq!(env.get("console_internal_token"), Some(OsStr::new("not ours")));
    assert_eq!(env.get("console_crop_token"), Some(OsStr::new("not ours either")));
}

#[test]
fn overrides_win_over_login_and_identity_values() {
    let overrides = owned(&[
        ("PATH", "/override/bin"),
        ("TERM", "xterm-kitty"),
        ("CONSOLE_KERNEL_SESSION_ID", "chosen"),
        ("NEW_VARIABLE", "multi\nline = value"),
        ("EMPTY", ""),
        ("NEW_VARIABLE", "last one wins"),
    ]);
    let env = session(login(NameCase::Sensitive), &overrides);
    assert_eq!(env.get("PATH"), Some(OsStr::new("/override/bin")));
    assert_eq!(env.get("TERM"), Some(OsStr::new("xterm-kitty")));
    assert_eq!(env.get("CONSOLE_KERNEL_SESSION_ID"), Some(OsStr::new("chosen")));
    assert_eq!(env.get("NEW_VARIABLE"), Some(OsStr::new("last one wins")));
    assert_eq!(env.get("EMPTY"), Some(OsStr::new("")));
    assert_eq!(env.get("COLORTERM"), Some(OsStr::new("truecolor")), "untouched identity stays");
}

#[test]
fn overrides_on_windows_replace_a_variable_whatever_its_spelling() {
    let mut login = EnvBlock::new(NameCase::Insensitive);
    login.set("Path", r"C:\WINDOWS");
    let env = session(login, &owned(&[("PATH", r"C:\mine")]));
    assert_eq!(env.get("Path"), Some(OsStr::new(r"C:\mine")));
    assert_eq!(pairs(&env).iter().filter(|(name, _)| name.eq_ignore_ascii_case("path")).count(), 1);
}

#[test]
fn invalid_override_names_are_rejected() {
    let overrides = owned(&[
        ("", "empty name"),
        ("A=B", "equals"),
        ("=LEADING", "equals"),
        ("NUL\0NAME", "nul"),
        ("NUL_VALUE", "a\0b"),
        ("GOOD", "kept"),
    ]);
    // The whole Launch Spec is refused, wherever the invalid override stands in it.
    let error = session_environment(login(NameCase::Sensitive), &IDENTITY, &overrides)
        .expect_err("a spec with invalid overrides starts no session");
    assert!(matches!(error, EnvError::InvalidOverride { .. }), "{error}");
    let last = owned(&[("GOOD", "kept"), ("ALSO_GOOD", "kept"), ("", "empty name")]);
    let error = session_environment(login(NameCase::Sensitive), &IDENTITY, &last)
        .expect_err("invalid override in last place");
    assert!(matches!(error, EnvError::InvalidOverride { .. }), "{error}");

    // Each invalid override alone is refused, and the error names it (cut at `=` or NUL).
    let reported_names = ["", "A", "", "NUL", "NUL_VALUE"];
    for ((name, value), reported) in overrides[..5].iter().zip(reported_names) {
        for error in [
            check_override(name, value).expect_err("rejected"),
            session_environment(
                login(NameCase::Sensitive),
                &IDENTITY,
                &[(name.clone(), value.clone())],
            )
            .expect_err("rejected"),
        ] {
            assert!(
                matches!(&error, EnvError::InvalidOverride { name, .. } if name == reported),
                "{error}"
            );
        }
    }
    assert!(check_override("GOOD", "kept").is_ok());
    assert!(check_override("ünïcode name with spaces", "= is fine in a value").is_ok());
    assert_eq!(
        session(login(NameCase::Sensitive), &overrides[5..]).get("GOOD"),
        Some(OsStr::new("kept"))
    );
}

/// A caller that passes `KEY=secret` as the name gets an error, and the error — which the
/// caller will log — holds the key but not the secret, however it is formatted.
#[test]
fn a_rejected_override_never_shows_a_value() {
    let cases = [
        ("API_KEY=hunter2-secret", "ignored-value-secret"),
        ("API_KEY\0hunter2-secret", "ignored-value-secret"),
        ("API_KEY", "value\0with-secret"),
        ("", "empty-name-secret"),
    ];
    for (name, value) in cases {
        let error = check_override(name, value).expect_err("rejected");
        for shown in [error.to_string(), format!("{error:?}")] {
            assert!(!shown.contains("secret"), "{shown}");
        }
    }
    let error = check_override("API_KEY=hunter2-secret", "v").expect_err("rejected");
    assert!(error.to_string().contains("API_KEY"), "{error}");

    let long = "N".repeat(10_000);
    let error = check_override(&format!("{long}=x"), "v").expect_err("rejected");
    assert!(
        error.to_string().len() < 200,
        "a name in an error is capped: {}",
        error.to_string().len()
    );
}

// --- Debug output shows names and counts, never values ----------------------------------------

#[test]
fn debug_output_of_a_block_shows_names_and_counts_only() {
    for case in [NameCase::Sensitive, NameCase::Insensitive] {
        let mut block = EnvBlock::new(case);
        block.set("GITHUB_TOKEN", "ghp_secret-value");
        block.set("PATH", "/usr/bin:secret-dir");
        for shown in [format!("{block:?}"), format!("{block:#?}")] {
            assert!(!shown.contains("secret"), "{shown}");
            assert!(shown.contains("GITHUB_TOKEN") && shown.contains("PATH"), "{shown}");
            assert!(shown.contains("len: 2"), "{shown}");
        }
        let env = session(block, &owned(&[("OVERRIDE", "override-secret")]));
        assert!(!format!("{env:?}").contains("secret"));
    }
    let login = console_platform::procenv::LoginEnv::new(Default::default());
    assert!(format!("{login:?}").starts_with("LoginEnv"));
}

// --- parse_env0 (required test 7) -----------------------------------------------------------

const BEGIN: &[u8] = b"__BEGIN_4f2a__";
const END: &[u8] = b"__END_4f2a__";

fn framed(noise_before: &[u8], records: &[u8], noise_after: &[u8]) -> Vec<u8> {
    [noise_before, BEGIN, records, END, noise_after].concat()
}

#[test]
fn parse_env0_keeps_newlines_and_equals_signs_in_values() {
    let output = framed(b"", b"MULTI=line one\nline two\n\0EQ=a=b==c\0EMPTY=\0PATH=/bin\0", b"");
    let vars = parse_env0(&output, BEGIN, END).expect("parse");
    let expected: Vec<(OsString, OsString)> =
        [("MULTI", "line one\nline two\n"), ("EQ", "a=b==c"), ("EMPTY", ""), ("PATH", "/bin")]
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect();
    assert_eq!(vars, expected, "records keep the order they were printed in");
}

#[test]
fn parse_env0_ignores_noise_outside_the_markers() {
    let output = framed(
        b"Last login: today\nFAKE=before\0motd \xff\n",
        b"A=1\0B=2\0",
        b"\nFAKE=after\0logout\n__END_4f2a__ again",
    );
    let vars = parse_env0(&output, BEGIN, END).expect("parse");
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0], (OsString::from("A"), OsString::from("1")));
    assert_eq!(vars[1], (OsString::from("B"), OsString::from("2")));
}

#[test]
fn parse_env0_skips_records_that_are_not_variables() {
    let output = framed(b"", b"A=1\0no equals sign\0=empty name\0\0B=2", b"");
    let vars = parse_env0(&output, BEGIN, END).expect("parse");
    let names: Vec<_> = vars.iter().map(|(name, _)| name.to_string_lossy().into_owned()).collect();
    assert_eq!(names, ["A", "B"], "a last record without a NUL terminator still counts");
}

#[test]
fn parse_env0_reports_a_missing_marker() {
    let no_begin = [b"A=1\0".as_slice(), END].concat();
    let error = parse_env0(&no_begin, BEGIN, END).expect_err("no begin marker");
    assert!(matches!(error, EnvError::MissingMarker(Marker::Begin)), "{error}");

    let no_end = [BEGIN, b"A=1\0".as_slice()].concat();
    let error = parse_env0(&no_end, BEGIN, END).expect_err("no end marker");
    assert!(matches!(error, EnvError::MissingMarker(Marker::End)), "{error}");

    let end_first = [END, b"A=1\0".as_slice(), BEGIN].concat();
    let error = parse_env0(&end_first, BEGIN, END).expect_err("end before begin");
    assert!(matches!(error, EnvError::MissingMarker(Marker::End)), "{error}");

    let error = parse_env0(b"", BEGIN, END).expect_err("empty output");
    assert!(matches!(error, EnvError::MissingMarker(Marker::Begin)), "{error}");

    let output = framed(b"", b"A=1\0", b"");
    assert!(matches!(parse_env0(&output, b"", END), Err(EnvError::MissingMarker(Marker::Begin))));
    assert!(matches!(parse_env0(&output, BEGIN, b""), Err(EnvError::MissingMarker(Marker::End))));
}

#[test]
fn parse_env0_accepts_an_empty_environment() {
    assert_eq!(parse_env0(&framed(b"x", b"", b"y"), BEGIN, END).expect("parse"), Vec::new());
}

/// POSIX environments are bytes, not text: nothing may be lost or replaced.
#[cfg(unix)]
#[test]
fn parse_env0_keeps_non_utf8_bytes() {
    use std::os::unix::ffi::OsStrExt;
    let output = framed(b"", b"LATIN1=caf\xe9\0\xffNAME=\x80\x81=\xfe\0", b"");
    let vars = parse_env0(&output, BEGIN, END).expect("parse");
    assert_eq!(vars.len(), 2);
    assert_eq!(vars[0].0.as_bytes(), b"LATIN1");
    assert_eq!(vars[0].1.as_bytes(), b"caf\xe9");
    assert_eq!(vars[1].0.as_bytes(), b"\xffNAME");
    assert_eq!(vars[1].1.as_bytes(), b"\x80\x81=\xfe");

    // The same bytes survive a block and stay distinct variables.
    let mut block = EnvBlock::new(NameCase::Sensitive);
    for (name, value) in vars {
        block.set(name, value);
    }
    block.set(OsStr::from_bytes(b"\xfeNAME"), "other");
    assert_eq!(block.len(), 3);
    let listed = block.to_vec();
    assert!(
        listed.iter().any(|(n, v)| n.as_bytes() == b"\xffNAME" && v.as_bytes() == b"\x80\x81=\xfe")
    );
}

/// On Windows the parser only serves tests; bytes that are not UTF-8 are replaced, not dropped.
#[cfg(windows)]
#[test]
fn parse_env0_replaces_non_utf8_bytes_on_windows() {
    let output = framed(b"", b"LATIN1=caf\xe9\0", b"");
    let vars = parse_env0(&output, BEGIN, END).expect("parse");
    assert_eq!(vars, [(OsString::from("LATIN1"), OsString::from("caf\u{fffd}"))]);
}

// --- properties ------------------------------------------------------------------------------

/// One step of the `EnvBlock` state machine.
#[derive(Debug, Clone)]
enum Op {
    Set(String, String),
    Remove(String),
}

fn op() -> impl Strategy<Value = Op> {
    // A tiny alphabet, so that names collide exactly and by case.
    let name = "[aAbB_]{1,3}";
    prop_oneof![
        3 => (name, "[a-z]{0,3}").prop_map(|(name, value)| Op::Set(name, value)),
        1 => name.prop_map(Op::Remove),
    ]
}

/// The reference model: a list scanned with the comparison rule spelled out.
fn same_name(case: NameCase, a: &str, b: &str) -> bool {
    match case {
        NameCase::Sensitive => a == b,
        NameCase::Insensitive => a.eq_ignore_ascii_case(b),
    }
}

proptest! {
    #[test]
    fn env_block_behaves_like_a_list_scanned_by_name(
        insensitive in any::<bool>(),
        ops in proptest::collection::vec(op(), 0..40),
    ) {
        let case = if insensitive { NameCase::Insensitive } else { NameCase::Sensitive };
        let mut block = EnvBlock::new(case);
        let mut model: Vec<(String, String)> = Vec::new();
        for op in &ops {
            match op {
                Op::Set(name, value) => {
                    block.set(name, value);
                    match model.iter_mut().find(|(existing, _)| same_name(case, existing, name)) {
                        Some(entry) => entry.1.clone_from(value),
                        None => model.push((name.clone(), value.clone())),
                    }
                }
                Op::Remove(name) => {
                    let position = model.iter().position(|(existing, _)| same_name(case, existing, name));
                    let expected = position.map(|index| OsString::from(model.remove(index).1));
                    prop_assert_eq!(block.remove(name), expected);
                }
            }
            prop_assert_eq!(block.len(), model.len());
        }
        for (name, value) in &model {
            prop_assert_eq!(block.get(name), Some(OsStr::new(value)));
        }
        // Same content (first spelling, last value), in sorted order.
        let sort_key = |name: &str| match case {
            NameCase::Sensitive => name.to_owned(),
            NameCase::Insensitive => name.to_ascii_uppercase(),
        };
        model.sort_by_key(|(name, _)| sort_key(name));
        prop_assert_eq!(pairs(&block), model);
    }

    #[test]
    fn windows_block_round_trips(
        vars in proptest::collection::btree_map("[A-Za-z_][A-Za-z0-9_()]{0,8}", "[^\\x00]{0,16}", 0..12)
    ) {
        let mut block = EnvBlock::new(NameCase::Insensitive);
        for (name, value) in &vars {
            block.set(name, value);
        }
        let wide = block.to_windows_block();
        let parsed = parse_windows_block(&wide);
        prop_assert_eq!(&parsed, &pairs(&block));
        let upper: Vec<String> = parsed.iter().map(|(name, _)| name.to_ascii_uppercase()).collect();
        prop_assert!(upper.windows(2).all(|pair| pair[0] < pair[1]), "sorted, one record per name");
        prop_assert_eq!(wide.iter().filter(|unit| **unit == 0).count(), parsed.len().max(1) + 1);
    }

    #[test]
    fn parse_env0_round_trips_what_env_0_prints(
        vars in proptest::collection::vec(("[^=\\x00]{1,8}", "[^\\x00]{0,16}"), 0..10),
        noise_before in "[^_]{0,20}",
        noise_after in "[^_]{0,20}",
    ) {
        let mut records = Vec::new();
        for (name, value) in &vars {
            records.extend_from_slice(format!("{name}={value}\0").as_bytes());
        }
        let output = framed(noise_before.as_bytes(), &records, noise_after.as_bytes());
        let parsed = parse_env0(&output, BEGIN, END).expect("parse");
        let expected: Vec<(OsString, OsString)> =
            vars.iter().map(|(name, value)| (OsString::from(name), OsString::from(value))).collect();
        prop_assert_eq!(parsed, expected);
    }

    #[test]
    fn session_environment_always_ends_with_identity_then_overrides(
        login_vars in proptest::collection::vec(("[A-Z_]{1,12}", "[a-z]{0,4}"), 0..12),
        overrides in proptest::collection::vec(("[A-Z_=]{0,6}", "[a-z]{0,4}"), 0..6),
    ) {
        let mut login = EnvBlock::new(NameCase::Sensitive);
        for (name, value) in &login_vars {
            login.set(name, value);
        }
        let result = session_environment(login, &IDENTITY, &overrides);
        let all_valid = overrides.iter().all(|(name, value)| check_override(name, value).is_ok());
        prop_assert_eq!(result.is_ok(), all_valid, "one invalid override refuses the whole spec");
        let Ok(env) = result else { return Ok(()) };
        let last_override = |name: &str| {
            overrides.iter().rev().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        };
        for (name, identity) in [
            ("TERM", "xterm-256color"),
            ("COLORTERM", "truecolor"),
            ("TERM_PROGRAM", "Console"),
            ("TERM_PROGRAM_VERSION", "0.1.0"),
            ("CONSOLE_KERNEL_SESSION_ID", "0193-session"),
            ("CONSOLE_CHANNEL", "dev"),
        ] {
            prop_assert_eq!(env.get(name), Some(OsStr::new(last_override(name).unwrap_or(identity))));
        }
        for (name, _) in env.iter() {
            let name = name.to_str().expect("generated names are ASCII");
            let removed = name.starts_with("CONSOLE_INTERNAL_")
                || name.starts_with("CONSOLE_CROP_")
                || name == "CONSOLE_LOG"
                || name == "CONSOLE_LOG_LEVEL";
            prop_assert!(!removed || last_override(name).is_some(), "{name} must be removed");
            prop_assert!(!name.is_empty() && !name.contains('='));
        }
    }
}
