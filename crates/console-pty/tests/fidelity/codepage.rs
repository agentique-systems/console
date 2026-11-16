//! Console code pages (spec §5.8 MUST 4: every native Windows session runs with code page
//! 65001 for input and output; §13.3 "Encoding"; §15.2 "programs that change the code page").

use std::io::Write;
use std::time::Duration;

use console_pty::conpty::ConptyApi;

use crate::harness::{
    Capture, Script, TIMEOUT, Which, both_builds, brief, find, hex, printable, record, spawn,
};

const TEXT: &str = "h\u{e9}llo \u{2713} \u{65e5}\u{672c} \u{1f680}";

/// The `ocp` and `icp` values of every `<<INFO …>>` report in `out`, in order.
fn infos(out: &[u8]) -> Vec<(u32, u32)> {
    let text = String::from_utf8_lossy(out);
    text.split("<<INFO ")
        .skip(1)
        .filter_map(|info| {
            let field = |name: &str| -> Option<u32> {
                let at = info.find(name)? + name.len();
                info[at..].split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
            };
            Some((field("ocp=")?, field("icp=")?))
        })
        .collect()
}

/// What lies between two sentinels in `out`.
fn between<'a>(out: &'a [u8], a: &[u8], b: &[u8]) -> Option<&'a [u8]> {
    let start = find(out, a)? + a.len();
    let end = start + find(&out[start..], b)?;
    Some(&out[start..end])
}

/// The code pages a new session starts with, and that a code page set by one process holds for
/// every program started on the console afterwards (the "launcher" way to meet MUST 4).
fn initial_and_inherited(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.step("info").step("ocp:65001").step("icp:65001").step("x:info").write(b"<<END>>");
    let run = spawn(api, &script, 80, 24);
    run.cap.expect(b"<<END>>");
    let out = run.cap.snapshot();
    drop(run);
    let pages = infos(&out);
    record(
        which,
        "codepage-initial",
        &format!(
            "- a new session starts with (output, input) code pages {:?}\n\
             - a program started after another one set 65001 sees {:?}\n",
            pages.first(),
            pages.get(1),
        ),
    );
    assert_eq!(pages.len(), 2, "{}", printable(&out));
    assert_eq!(pages[1], (65001, 65001), "the code page belongs to the console, not the process");
}
both_builds!(initial_and_inherited_code_pages, super::initial_and_inherited);

/// Output bytes under the default code page and under 65001: UTF-8 text, the same text through
/// `WriteConsoleW`, invalid UTF-8, and a UTF-8 character cut across two writes.
fn output_transcoding(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.write(b"<<A>>").write(TEXT.as_bytes()).write(b"<<B>>");
    script.step(format!("wcw:{}", hex(TEXT.as_bytes()))).write(b"<<C>>");
    script.step("ocp:65001").write(b"<<D>>").write(TEXT.as_bytes()).write(b"<<E>>");
    script.write(b"x\xc3(\xa0\xffy").write(b"<<F>>");
    script.write(b"h\xc3").write(b"\xa9llo").write(b"<<G>>");
    script.write(b"\xf0\x9f").sleep(200).write(b"\x9a\x80").write(b"<<H>>");
    script.write(b"<<END>>\r\n");
    let run = spawn(api, &script, 80, 24);
    run.cap.wait_for(b"<<END>>", TIMEOUT);
    run.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
    let out = run.cap.snapshot();
    drop(run);
    let seg = |a: &[u8], b: &[u8]| between(&out, a, b).map(<[u8]>::to_vec);
    let show = |bytes: &Option<Vec<u8>>| match bytes {
        Some(bytes) => format!("`{}` ({})", printable(bytes), hex(bytes)),
        None => format!("(sentinels missing; output `{}`)", brief(&out, 400)),
    };
    let default_utf8 = seg(b"<<A>>", b"<<B>>");
    let wide = seg(b"<<B>>", b"<<C>>");
    let utf8 = seg(b"<<D>>", b"<<E>>");
    let invalid = seg(b"<<E>>", b"<<F>>");
    let split = seg(b"<<F>>", b"<<G>>");
    let split_pause = seg(b"<<G>>", b"<<H>>");
    record(
        which,
        "codepage-output",
        &format!(
            "- UTF-8 bytes of `{TEXT}` written under the default code page: {}\n\
             - the same text through `WriteConsoleW` under the default code page: {}\n\
             - UTF-8 bytes under code page 65001: {}\n\
             - invalid UTF-8 `x C3 ( A0 FF y` under 65001: {}\n\
             - `h C3 | A9 llo` (a character cut across two writes) under 65001: {}\n\
             - `F0 9F | (200 ms) | 9A 80` (U+1F680 cut, with a pause) under 65001: {}\n",
            show(&default_utf8),
            show(&wide),
            show(&utf8),
            show(&invalid),
            show(&split),
            show(&split_pause),
        ),
    );
    // The in-box host paints frames, which may put cursor sequences between any two writes, so
    // in-box text is looked for, not compared.
    let holds = |segment: &Option<Vec<u8>>, text: &[u8]| match which {
        Which::Pinned => segment.as_deref() == Some(text),
        Which::Inbox => segment.as_deref().is_some_and(|s| find(s, text).is_some()),
    };
    if which == Which::Pinned || crate::harness::inbox_findings_apply("in-box code pages") {
        assert!(holds(&wide, TEXT.as_bytes()), "WriteConsoleW is code-page free");
        assert!(holds(&utf8, TEXT.as_bytes()), "UTF-8 under 65001 arrives unchanged");
        assert!(!holds(&default_utf8, TEXT.as_bytes()), "the OEM code page transcodes UTF-8");
    }
    if which == Which::Pinned {
        assert_eq!(split.as_deref(), Some("h\u{e9}llo".as_bytes()), "a cut character is joined");
        assert_eq!(split_pause.as_deref(), Some("\u{1f680}".as_bytes()));
        // Every byte of invalid UTF-8 becomes U+FFFD.
        assert_eq!(invalid.as_deref(), Some("x\u{fffd}(\u{fffd}\u{fffd}y".as_bytes()));
    }
}
both_builds!(output_code_pages, super::output_transcoding);

/// A program that switches the code page (as `chcp 437` or a legacy tool does) and exits: the
/// console keeps that code page for everything started afterwards.
fn program_switches_the_code_page(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001");
    script.step(format!("x:ocp:437|icp:437|w:{}|w:{}", hex(b"<<GC>>"), hex(b"\x82\x9a")));
    script
        .step("info")
        .write(b"<<A>>")
        .write("\u{e9}".as_bytes())
        .write(b"<<B>>")
        .write(b"<<END>>");
    let run = spawn(api, &script, 80, 24);
    run.cap.expect(b"<<END>>");
    let out = run.cap.snapshot();
    drop(run);
    let pages = infos(&out);
    let legacy = between(&out, b"<<GC>>", b"<<X-EXIT").map(<[u8]>::to_vec);
    let after = between(&out, b"<<A>>", b"<<B>>").map(<[u8]>::to_vec);
    record(
        which,
        "codepage-switch",
        &format!(
            "- bytes `82 9A` written by a program that switched to code page 437 arrive as: {}\n\
             - code pages after it exited: {:?}\n\
             - UTF-8 `\u{e9}` (C3 A9) written afterwards arrives as: {}\n",
            legacy.as_ref().map_or("(missing)".to_owned(), |b| format!("`{}`", printable(b))),
            pages.first(),
            after.as_ref().map_or("(missing)".to_owned(), |b| format!("`{}`", printable(b))),
        ),
    );
    assert_eq!(pages.first(), Some(&(437, 437)), "{}", printable(&out));
    let legacy = legacy.expect("the legacy program's output");
    assert!(find(&legacy, "\u{e9}\u{dc}".as_bytes()).is_some(), "{}", printable(&legacy));
    assert_ne!(after.as_deref(), Some("\u{e9}".as_bytes()), "437 now transcodes UTF-8");
}
both_builds!(switched_code_page, super::program_switches_the_code_page);

/// The reports of a reading fixture: `ReadFile` bytes, or key-down characters.
fn reads(cap: &Capture, from: usize) -> (Vec<u8>, Vec<u32>) {
    let out = cap.snapshot();
    let text = String::from_utf8_lossy(&out[from..]).into_owned();
    let mut bytes = Vec::new();
    let mut units = Vec::new();
    for part in text.split("<<").skip(1) {
        let report = part.split(">>").next().unwrap_or_default();
        if let Some(hex_text) = report.strip_prefix("RF ") {
            for pair in hex_text.as_bytes().chunks(2) {
                if let Ok(byte) = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("zz"), 16)
                {
                    bytes.push(byte);
                }
            }
        } else if report.starts_with("KEY d=1 ")
            && let Some(uc) = report.split(" uc=").nth(1).and_then(|r| r.split(' ').next())
        {
            units.push(uc.parse().unwrap_or(u32::MAX));
        }
    }
    (bytes, units)
}

/// UTF-8 text typed into the session: what a program reads with `ReadFile` under code page
/// 65001 and under the default code page, in raw and in line mode, and as input records.
fn input_encoding(which: Which, api: &ConptyApi) {
    let typed = format!("a{TEXT}\r");
    let mut text = String::new();
    let mut seen_by: Vec<(&str, Vec<u8>, Vec<u32>)> = Vec::new();
    for (label, steps) in [
        ("ReadFile, raw, code page 65001", &["icp:65001", "in:raw", "rf"][..]),
        ("ReadFile, raw, default code page", &["in:raw", "rf"][..]),
        ("ReadFile, line mode, code page 65001", &["icp:65001", "in:cooked", "rf"][..]),
        ("ReadFile, VT input, code page 65001", &["icp:65001", "in:vt", "rf"][..]),
        ("ReadConsoleInputW, raw", &["in:raw", "rk"][..]),
    ] {
        let mut script = Script::new();
        script.step("ocp:65001");
        for step in steps {
            script.step(*step);
        }
        script.write(b"<<READY>>").sleep(20_000);
        let mut run = spawn(api, &script, 80, 24);
        let from = run.cap.expect(b"<<READY>>");
        std::thread::sleep(Duration::from_millis(100));
        run.input.write_all(typed.as_bytes()).expect("type");
        run.cap.settle(Duration::from_millis(400), Duration::from_secs(3));
        let (bytes, units) = reads(&run.cap, from);
        drop(run);
        let seen = if label.starts_with("ReadConsoleInputW") {
            format!("UTF-16 units of key-down records: {units:x?}")
        } else {
            format!("`{}` ({})", printable(&bytes), hex(&bytes))
        };
        text.push_str(&format!("- {label}: {seen}\n"));
        seen_by.push((label, bytes, units));
    }
    record(
        which,
        "codepage-input",
        &format!("Typed (UTF-8 on the input pipe): `{}`\n\n{text}", printable(typed.as_bytes())),
    );
    let get = |label: &str| seen_by.iter().find(|(l, _, _)| *l == label).cloned();
    let (_, raw, _) = get("ReadFile, raw, code page 65001").expect("raw");
    let (_, line, _) = get("ReadFile, line mode, code page 65001").expect("line");
    let (_, _, units) = get("ReadConsoleInputW, raw").expect("records");
    match which {
        Which::Pinned => {
            // Exact, except that in raw and VT-input mode a character outside the Basic
            // Multilingual Plane (a UTF-16 surrogate pair) becomes two U+FFFD.
            let bmp_only = typed.replace('\u{1f680}', "\u{fffd}\u{fffd}");
            assert_eq!(printable(&raw), printable(bmp_only.as_bytes()));
            assert_eq!(printable(&line), printable(format!("{typed}\n").as_bytes()));
            let want: Vec<u32> = typed.encode_utf16().map(u32::from).collect();
            assert_eq!(units, want, "input records carry every UTF-16 unit");
        }
        Which::Inbox if crate::harness::inbox_findings_apply("in-box UTF-8 input") => {
            // Every non-ASCII character is read as a NUL byte.
            assert!(raw.contains(&0) && !raw.contains(&0xc3), "{}", printable(&raw));
        }
        Which::Inbox => {}
    }
}
both_builds!(input_code_pages, super::input_encoding);
