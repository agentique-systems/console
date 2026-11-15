//! What a build emits on its own (spec §5.8 MUST 3: ConPTY's start-up sequences are transport
//! noise that never becomes run output), and how it repaints: at start-up, after a resize,
//! for console-API output, when the child exits, and when the pseudoconsole is closed.

use std::io::Write;
use std::time::{Duration, Instant};

use console_pty::conpty::ConptyApi;

use crate::harness::{
    Script, TIMEOUT, Which, both_builds, brief, find, find_all, hex, ms, printable, record, spawn,
};

/// Start-up: a child that never touches its console, and everything before a child's first
/// byte, with and without the child first switching the code pages to UTF-8.
fn startup(which: Which, api: &ConptyApi) {
    let mut idle = Script::new();
    idle.sleep(3000);
    let run = spawn(api, &idle, 80, 24);
    if which == Which::Pinned {
        run.cap.wait_for(console_pty::pin::STARTUP_NOISE, TIMEOUT);
    }
    run.cap.settle(Duration::from_millis(1000), Duration::from_secs(3));
    let idle_out = run.cap.snapshot();
    drop(run);

    let mut first = Script::new();
    first.write(b"<<FIRST>>");
    let run = spawn(api, &first, 80, 24);
    let at = run.cap.expect(b"<<FIRST>>");
    let latency = run.cap.arrival(at).map(|t| t.duration_since(run.cap.started));
    let before_first = run.cap.snapshot()[..at].to_vec();
    drop(run);

    let mut utf8 = Script::new();
    utf8.step("ocp:65001").step("icp:65001").write(b"<<FIRST>>");
    let run = spawn(api, &utf8, 80, 24);
    let at = run.cap.expect(b"<<FIRST>>");
    let before_first_utf8 = run.cap.snapshot()[..at].to_vec();
    drop(run);

    record(
        which,
        "noise-startup",
        &format!(
            "- child that never touches its console (1 s quiet): `{}`\n\
             - everything before the child's first byte: `{}` (first byte after {})\n\
             - the same after the child set code pages 65001: `{}`\n",
            printable(&idle_out),
            printable(&before_first),
            latency.map_or_else(|| "?".to_owned(), ms),
            printable(&before_first_utf8),
        ),
    );
    match which {
        Which::Pinned => {
            let noise = console_pty::pin::STARTUP_NOISE;
            assert_eq!(printable(&idle_out), printable(noise));
            assert_eq!(printable(&before_first), printable(noise));
            assert_eq!(printable(&before_first_utf8), printable(noise));
        }
        Which::Inbox if !crate::harness::inbox_findings_apply("in-box start-up output") => {}
        // Nothing until the first frame is painted.
        Which::Inbox => assert_eq!(printable(&idle_out), ""),
    }
}
both_builds!(startup_sequences, super::startup);

/// What a build emits when the terminal is resized, with five lines of text on the screen:
/// for a child that sleeps, a child blocked reading console input records, and a child that
/// reads with `ENABLE_VIRTUAL_TERMINAL_INPUT`; each time once without and once with an answer
/// to a cursor-position request.
fn resize_repaint(which: Which, api: &ConptyApi) {
    let mut text = String::new();
    let mut requests_seen = 0;
    for (state, steps) in [
        ("child sleeping", &["s:20000"][..]),
        ("child reading input records", &["in:raw", "rk", "s:20000"][..]),
        ("child reading VT input", &["in:vt", "rf", "s:20000"][..]),
    ] {
        let mut script = Script::new();
        script.step("ocp:65001").step("icp:65001");
        for i in 1..=5 {
            script.write(format!("line {i} of the screen\r\n").as_bytes());
        }
        script.write(b"<<READY>>");
        for step in steps {
            script.step(*step);
        }
        let mut run = spawn(api, &script, 80, 24);
        run.cap.expect(b"<<READY>>");
        run.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
        for (cols, rows, answer) in
            [(100u16, 30u16, false), (60, 20, false), (90, 25, true), (80, 24, true)]
        {
            let from = run.cap.len();
            let started = Instant::now();
            run.session.resize(cols, rows).expect("resize");
            let asked = run.cap.wait_for_from(b"\x1b[6n", from, Duration::from_millis(600));
            if asked.is_some() && answer {
                run.input.write_all(b"\x1b[1;1R").expect("answer the cursor-position request");
            }
            run.cap.settle(Duration::from_millis(400), Duration::from_secs(3));
            let emitted = run.cap.snapshot()[from..].to_vec();
            requests_seen += usize::from(asked.is_some());
            text.push_str(&format!(
                "- {state}, resize to {cols}x{rows} ({}): {} bytes in {}: `{}`\n",
                if answer { "a CSI 6 n is answered" } else { "nothing answered" },
                emitted.len(),
                ms(started.elapsed()),
                brief(&emitted, 300),
            ));
        }
        drop(run);
    }
    record(which, "noise-resize", &text);
    if which == Which::Inbox && crate::harness::inbox_findings_apply("in-box resize output") {
        assert_eq!(requests_seen, 0, "the in-box host never asks for the cursor position");
    }
}
both_builds!(resize, super::resize_repaint);

/// What makes a build ask for the cursor position (`CSI 6 n`) after a resize, and what that
/// costs a program: the fixture of the M0-04 measurements (which saw a request after every
/// resize), and this suite's fixture making one console call about 800 ms after the resize.
/// One resize per fresh session.
fn resize_request_trigger(which: Which, api: &ConptyApi) {
    let old_fixture = std::path::PathBuf::from(env!("CARGO_BIN_EXE_conpty-fixture"));
    let variants: Vec<(&str, Option<&[&str]>, bool)> = vec![
        (
            "M0-04 fixture `watch` (calls GetConsoleScreenBufferInfo on the size event), answered",
            None,
            true,
        ),
        ("no console call after the resize", Some(&["s:20000"]), false),
        ("`WriteFile` of text after the resize", Some(&["s:1500", "w:78", "s:20000"]), false),
        ("`WriteConsoleW` of text after the resize", Some(&["s:1500", "wcw:78", "s:20000"]), false),
        (
            "`SetConsoleCursorPosition` after the resize",
            Some(&["s:1500", "cur:0:0", "s:20000"]),
            false,
        ),
        (
            "`GetConsoleScreenBufferInfo` (the `info` step) after the resize, not answered",
            Some(&["s:1500", "info", "s:20000"]),
            false,
        ),
        (
            "`GetConsoleScreenBufferInfo` (the `info` step) after the resize, answered",
            Some(&["s:1500", "info", "s:20000"]),
            true,
        ),
        ("`GetConsoleScreenBufferInfo` at start-up, no resize", Some(&["info", "s:20000"]), false),
    ];
    let mut text = String::new();
    let mut asked_for = Vec::new();
    for (label, steps, answer) in variants {
        let mut run = match steps {
            None => {
                let mut cfg = console_pty::conpty::SpawnConfig::new(&old_fixture);
                cfg.args = vec!["watch".into()];
                let (session, reader, input) =
                    console_pty::conpty::ConptySession::spawn(api, &cfg).expect("spawn");
                crate::harness::Run::from_parts(session, reader, input)
            }
            Some(steps) => {
                let mut script = Script::new();
                for step in steps {
                    script.step(*step);
                }
                spawn(api, &script, 80, 24)
            }
        };
        std::thread::sleep(Duration::from_millis(500));
        run.cap.settle(Duration::from_millis(200), Duration::from_secs(2));
        let from = run.cap.len();
        let resized = Instant::now();
        if !label.contains("no resize") {
            run.session.resize(100, 30).expect("resize");
        }
        let asked = run.cap.wait_for_from(b"\x1b[6n", from, Duration::from_millis(2500));
        let asked_at = asked.and_then(|at| run.cap.arrival(at));
        if asked.is_some() && answer {
            run.input.write_all(b"\x1b[1;1R").expect("answer");
        }
        let info = run.cap.wait_for_from(b"<<INFO", from, Duration::from_millis(3000));
        let info_at = info.and_then(|at| run.cap.arrival(at));
        run.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
        let emitted = run.cap.snapshot()[from..].to_vec();
        drop(run);
        let blocked = match (asked_at, info_at) {
            (Some(asked), Some(info)) => {
                format!(
                    "; the call returned {} after the request",
                    ms(info.saturating_duration_since(asked))
                )
            }
            _ => String::new(),
        };
        asked_for.push((label, asked.is_some()));
        text.push_str(&format!(
            "- {label}: cursor-position request: {}{blocked}; emitted `{}`\n",
            asked_at.map_or("none".to_owned(), |at| format!(
                "yes, {} after the resize",
                ms(at.saturating_duration_since(resized))
            )),
            brief(&emitted, 160)
        ));
    }
    record(which, "noise-resize-trigger", &text);
    if which == Which::Pinned {
        // Only a program asking for the cursor position after a resize makes the pinned build
        // ask the terminal.
        for (label, asked) in asked_for {
            let expected =
                label.contains("GetConsoleScreenBufferInfo") && !label.contains("no resize");
            assert_eq!(asked, expected, "{label}");
        }
    }
}
both_builds!(resize_trigger, super::resize_request_trigger);

/// Output through the console API instead of VT: `WriteConsoleW`, `SetConsoleCursorPosition`,
/// `SetConsoleTitleW`, and a write while VT processing is off. What VT does each become?
fn console_api_output(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001").write(b"<<L0>>");
    script.step(format!("wcw:{}", hex("h\u{e9}llo w\u{f6}rld \u{2713}".as_bytes())));
    script.write(b"<<L1>>").step("cur:10:5").write(b"<<L2>>");
    script.step(format!("title:{}", hex("legacy title".as_bytes())));
    script.write(b"<<L3>>").step("vt:0");
    script.write(b"<<L4>>");
    script.write(b"\x1b[1mbold?\x1b[m");
    script.write(b"<<L5>>").sleep(300).write(b"<<END>>\r\n");
    let run = spawn(api, &script, 80, 24);
    run.cap.wait_for(b"<<END>>", TIMEOUT);
    run.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
    let out = run.cap.snapshot();
    drop(run);
    let between = |a: &[u8], b: &[u8]| -> String {
        match (find(&out, a), find(&out, b)) {
            (Some(x), Some(y)) if y >= x + a.len() => {
                format!("`{}`", brief(&out[x + a.len()..y], 200))
            }
            _ => {
                format!("(sentinels out of order or missing; whole output: `{}`)", brief(&out, 600))
            }
        }
    };
    record(
        which,
        "noise-console-api",
        &format!(
            "- `WriteConsoleW(\"h\u{e9}llo w\u{f6}rld \u{2713}\")`: {}\n\
             - `SetConsoleCursorPosition(10, 5)`: {}\n\
             - `SetConsoleTitleW(\"legacy title\")`: {}\n\
             - `SetConsoleMode` without VT processing: {}\n\
             - `ESC[1m bold? ESC[m` written without VT processing: {}\n",
            between(b"<<L0>>", b"<<L1>>"),
            between(b"<<L1>>", b"<<L2>>"),
            between(b"<<L2>>", b"<<L3>>"),
            between(b"<<L3>>", b"<<L4>>"),
            between(b"<<L4>>", b"<<L5>>"),
        ),
    );
}
both_builds!(console_api, super::console_api_output);

/// What a build emits when the child exits by itself, when a second program on the same
/// console starts and ends, and when the pseudoconsole is closed.
fn exit_and_close(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001").write(b"<<BEFORE-GC>>");
    script.step(format!("x:w:{}", hex(b"<<GC>>")));
    script.write(b"<<AFTER-GC>>").write(b"<<BYE>>");
    let mut run = spawn(api, &script, 80, 24);
    run.cap.expect(b"<<BYE>>");
    let exit = run.session.wait(TIMEOUT).expect("wait");
    run.cap.settle(Duration::from_millis(700), Duration::from_secs(3));
    let at_exit = run.cap.len();
    let out = run.cap.snapshot();
    run.session.close().expect("close");
    let eof = run.cap.wait_eof(TIMEOUT);
    let all = run.cap.snapshot();
    drop(run);
    let after = |marker: &[u8], until: usize| -> String {
        find(&out, marker).map_or_else(
            || "(sentinel missing)".to_owned(),
            |at| format!("`{}`", brief(&out[at + marker.len()..until.max(at + marker.len())], 200)),
        )
    };
    let gc_at = find(&out, b"<<GC>>").unwrap_or(0);
    let after_gc_at = find(&out, b"<<AFTER-GC>>").unwrap_or(out.len());
    record(
        which,
        "noise-exit-close",
        &format!(
            "- around a second program on the console: before it `{}`; after it `{}`\n\
             - after the child exited (exit code {exit:?}), within 700 ms: {}\n\
             - after `ClosePseudoConsole`, until the end of the stream (reached: {eof}): `{}`\n\
             - titles (`OSC 0`/`OSC 2`) in the whole stream: {}\n",
            brief(&out[find(&out, b"<<BEFORE-GC>>").map_or(0, |at| at + 13)..gc_at], 200),
            brief(&out[(gc_at + 6).min(out.len())..after_gc_at.max(gc_at + 6).min(out.len())], 200),
            after(b"<<BYE>>", at_exit),
            brief(&all[at_exit..], 200),
            find_all(&all, b"\x1b]0;").len() + find_all(&all, b"\x1b]2;").len(),
        ),
    );
    assert!(eof, "{} build: the stream did not end after close", which.name());
    if which == Which::Pinned {
        // Nothing when the child exits; focus reports and win32-input-mode off at close.
        let bye = find(&out, b"<<BYE>>").expect("BYE") + 7;
        assert_eq!(printable(&out[bye..at_exit]), "");
        assert_eq!(printable(&all[at_exit..]), "\\e[?1004l\\e[?9001l");
    }
}
both_builds!(exit_close, super::exit_and_close);
