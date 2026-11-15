//! The input side (spec §5.5: keys are encoded in the session host, "using ConPTY's
//! win32-input-mode where the console host requests it"; §4.6; §5.1 "programs ask the terminal
//! questions that must be answered"; §15.2 DA1/DA2, XTVERSION, DECRQM, kitty keyboard).

use std::io::Write;
use std::time::Duration;

use console_pty::conpty::ConptyApi;

use crate::harness::{
    Run, Script, TIMEOUT, Which, both_builds, brief, find, find_all, printable, record, spawn,
};

/// One key event in win32-input-mode: `CSI Vk ; Sc ; Uc ; Kd ; Cs ; Rc _`.
fn w32(vk: u16, sc: u16, uc: u16, down: bool, cs: u32) -> String {
    format!("\x1b[{vk};{sc};{uc};{};{cs};1_", u8::from(down))
}

/// Press and release of one key with `cs` held, wrapped in the modifier keys `mods`
/// (`(vk, sc, cs_while_down)`), as a terminal in win32-input-mode sends it.
fn press(mods: &[(u16, u16, u32)], vk: u16, sc: u16, uc: u16, cs: u32) -> String {
    let mut out = String::new();
    for (mvk, msc, mcs) in mods {
        out.push_str(&w32(*mvk, *msc, 0, true, *mcs));
    }
    out.push_str(&w32(vk, sc, uc, true, cs));
    out.push_str(&w32(vk, sc, uc, false, cs));
    for (mvk, msc, _) in mods.iter().rev() {
        out.push_str(&w32(*mvk, *msc, 0, false, 0));
    }
    out
}

const SHIFT: (u16, u16, u32) = (0x10, 0x2a, 0x10);
const CTRL: (u16, u16, u32) = (0x11, 0x1d, 0x08);
const ALT: (u16, u16, u32) = (0x12, 0x38, 0x02);
/// AltGr: Windows reports left Ctrl plus right Alt (an enhanced key).
const ALTGR: [(u16, u16, u32); 2] = [(0x11, 0x1d, 0x08), (0x12, 0x38, 0x109)];

/// `(name, plain VT bytes, win32-input-mode bytes or None)`.
fn keys() -> Vec<(&'static str, Vec<u8>, Option<String>)> {
    let k = |name, plain: &[u8], w: Option<String>| (name, plain.to_vec(), w);
    vec![
        k("a", b"a", Some(press(&[], 0x41, 0x1e, 97, 0))),
        k("Shift+a", b"A", Some(press(&[SHIFT], 0x41, 0x1e, 65, 0x10))),
        k("Enter", b"\r", Some(press(&[], 0x0d, 0x1c, 13, 0))),
        k("Esc", b"\x1b", Some(press(&[], 0x1b, 0x01, 27, 0))),
        k("Backspace", b"\x7f", Some(press(&[], 0x08, 0x0e, 8, 0))),
        k("Tab", b"\t", Some(press(&[], 0x09, 0x0f, 9, 0))),
        k("Shift+Tab", b"\x1b[Z", Some(press(&[SHIFT], 0x09, 0x0f, 9, 0x10))),
        k("Up", b"\x1b[A", Some(press(&[], 0x26, 0x48, 0, 0x100))),
        k("Ctrl+Up", b"\x1b[1;5A", Some(press(&[CTRL], 0x26, 0x48, 0, 0x108))),
        k("F1", b"\x1bOP", Some(press(&[], 0x70, 0x3b, 0, 0))),
        k("F5", b"\x1b[15~", Some(press(&[], 0x74, 0x3f, 0, 0))),
        k("Delete", b"\x1b[3~", Some(press(&[], 0x2e, 0x53, 0, 0x100))),
        k("Ctrl+Space", b"\x00", Some(press(&[CTRL], 0x20, 0x39, 0x20, 0x08))),
        k("Alt+a", b"\x1ba", Some(press(&[ALT], 0x41, 0x1e, 97, 0x02))),
        k("Ctrl+a", b"\x01", Some(press(&[CTRL], 0x41, 0x1e, 1, 0x08))),
        k("AltGr+q (German @)", b"@", Some(press(&ALTGR, 0x51, 0x10, 64, 0x09))),
        k("\u{e9} (French layout)", "\u{e9}".as_bytes(), Some(press(&[], 0x32, 0x03, 0xe9, 0))),
        k("focus in", b"\x1b[I", None),
        k("focus out", b"\x1b[O", None),
        k("bracketed paste", b"\x1b[200~pasted\r\ntext\x1b[201~", None),
        k("kitty Ctrl+a", b"\x1b[97;5u", None),
        k("kitty Esc", b"\x1b[27u", None),
        k("kitty Shift+Enter", b"\x1b[13;2u", None),
    ]
}

/// The reports of the fixture from `from` on, condensed: `RF` bytes as text, key records as
/// `↓vk/sc/uc/cs` (key up `↑`), other records by name.
fn reports(run: &Run, from: usize) -> String {
    let out = run.cap.snapshot();
    let text = String::from_utf8_lossy(&out[from..]).into_owned();
    let mut seen = Vec::new();
    let mut rf = Vec::new();
    for part in text.split("<<").skip(1) {
        let report = part.split(">>").next().unwrap_or_default();
        if let Some(hex) = report.strip_prefix("RF ") {
            for pair in hex.as_bytes().chunks(2) {
                if let Ok(byte) = u8::from_str_radix(std::str::from_utf8(pair).unwrap_or("zz"), 16)
                {
                    rf.push(byte);
                }
            }
        } else if let Some(key) = report.strip_prefix("KEY ") {
            let field = |name: &str| {
                key.split(' ').find_map(|f| f.strip_prefix(name)).unwrap_or("?").to_owned()
            };
            let arrow = if field("d=") == "1" { "\u{2193}" } else { "\u{2191}" };
            let vk: u32 = field("vk=").parse().unwrap_or(0);
            let sc: u32 = field("sc=").parse().unwrap_or(0);
            let uc: u32 = field("uc=").parse().unwrap_or(0);
            seen.push(format!("{arrow}{vk:x}/{sc:x}/{uc:x}/{}", field("cs=")));
        } else if let Some(event) = report.strip_prefix("EV ") {
            seen.push(format!("[{event}]"));
        }
    }
    if !rf.is_empty() {
        seen.insert(0, format!("`{}`", printable(&rf)));
    }
    if seen.is_empty() { "nothing".to_owned() } else { seen.join(" ") }
}

/// Starts a fixture that reads its input the way `steps` say, and waits until it is ready.
fn reader(api: &ConptyApi, steps: &[&str]) -> (Run, usize) {
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001");
    for step in steps {
        script.step(*step);
    }
    script.write(b"<<READY>>").sleep(60_000);
    let run = spawn(api, &script, 80, 24);
    let ready = run.cap.expect(b"<<READY>>");
    run.cap.settle(Duration::from_millis(200), Duration::from_secs(2));
    (run, ready + 9)
}

/// Sends `bytes`, waits for the reports to settle, and returns them.
fn send(run: &mut Run, bytes: &[u8]) -> String {
    let from = run.cap.len();
    run.input.write_all(bytes).expect("write input");
    run.cap.settle(Duration::from_millis(300), Duration::from_secs(3));
    reports(run, from)
}

/// Every key of [`keys`], plain and in win32-input-mode, into a program reading input records
/// and into one reading VT input with `ReadFile`.
fn key_table(which: Which, api: &ConptyApi) {
    let keys = keys();
    let mut columns: Vec<Vec<String>> = Vec::new();
    for steps in [&["in:raw", "rk"][..], &["in:vt", "rf"][..]] {
        for win32 in [false, true] {
            let (mut run, _) = reader(api, steps);
            let mut column = Vec::new();
            for (_, plain, w) in &keys {
                let bytes = match (win32, w) {
                    (false, _) => plain.clone(),
                    (true, Some(w)) => w.clone().into_bytes(),
                    (true, None) => {
                        column.push("—".to_owned());
                        continue;
                    }
                };
                column.push(send(&mut run, &bytes));
            }
            drop(run);
            columns.push(column);
        }
    }
    let mut text = crate::probe::row(&[
        "key".into(),
        "plain VT → input records".into(),
        "win32-input-mode → input records".into(),
        "plain VT → VT input".into(),
        "win32-input-mode → VT input".into(),
    ]);
    text.push_str(&crate::probe::row(&vec!["---".to_owned(); 5]));
    for (i, (name, plain, _)) in keys.iter().enumerate() {
        let cells: Vec<String> = std::iter::once(format!("{name} (`{}`)", printable(plain)))
            .chain(columns.iter().map(|column| column[i].clone()))
            .collect();
        text.push_str(&crate::probe::row(&cells));
    }
    record(which, "input-keys", &text);
    crate::harness::assert_no_hosts_left();
}
both_builds!(keys_by_encoding, super::key_table);

/// When the build asks for win32-input-mode (`CSI ? 9001 h`) and focus reports, and whether
/// it ever asks again or turns them off: through input-mode changes of the child, a second
/// program on the console, a resize, and focus events.
fn win32_input_mode_requests(which: Which, api: &ConptyApi) {
    let mut script = Script::new();
    script.step("ocp:65001").step("icp:65001").write(b"<<S0>>");
    script.step("in:vt").sleep(300).write(b"<<S1-vt>>");
    script.step("in:raw").sleep(300).write(b"<<S2-raw>>");
    script.step("in:cooked").sleep(300).write(b"<<S3-cooked>>");
    script.step("x:in:vt|s:200").write(b"<<S4-after-second-program>>");
    script.sleep(1500).write(b"<<END>>");
    let mut run = spawn(api, &script, 80, 24);
    run.cap.expect(b"<<S4-after-second-program>>");
    run.session.resize(90, 30).expect("resize");
    if run.cap.wait_for(b"\x1b[6n", Duration::from_millis(600)).is_some() {
        run.input.write_all(b"\x1b[1;1R").expect("answer");
    }
    run.input.write_all(b"\x1b[I\x1b[O").expect("focus events");
    run.cap.wait_for(b"<<END>>", TIMEOUT);
    run.cap.settle(Duration::from_millis(300), Duration::from_secs(2));
    let out = run.cap.snapshot();
    drop(run);
    let mut text = String::new();
    for (name, seq) in [
        ("win32-input-mode on", &b"\x1b[?9001h"[..]),
        ("win32-input-mode off", b"\x1b[?9001l"),
        ("focus reports on", b"\x1b[?1004h"),
        ("focus reports off", b"\x1b[?1004l"),
        ("cursor-position request", b"\x1b[6n"),
        ("DA1 request", b"\x1b[c"),
    ] {
        let places: Vec<String> = find_all(&out, seq)
            .into_iter()
            .map(|at| {
                let sentinel = out[..at].windows(3).rposition(|w| w == b"<<S").map_or(
                    "before <<S0>>".to_owned(),
                    |s| {
                        let end = find(&out[s..], b">>").map_or(s + 3, |e| s + e + 2);
                        format!("after {}", printable(&out[s..end]))
                    },
                );
                format!("byte {at} ({sentinel})")
            })
            .collect();
        text.push_str(&format!(
            "- {name} `{}`: {}\n",
            printable(seq),
            if places.is_empty() { "never".to_owned() } else { places.join(", ") }
        ));
    }
    text.push_str(&format!("\nWhole stream: `{}`\n", brief(&out, 1500)));
    record(which, "input-win32-mode-requests", &text);
    let requests = find_all(&out, b"\x1b[?9001h");
    match which {
        Which::Pinned => assert_eq!(requests, [find(&out, b"\x1b[?9001h").unwrap_or(usize::MAX)]),
        Which::Inbox if crate::harness::inbox_findings_apply("in-box win32-input-mode") => {
            assert!(requests.is_empty(), "the in-box host of build 19045 never asks for it");
        }
        Which::Inbox => {}
    }
}
both_builds!(win32_mode_requests, super::win32_input_mode_requests);

/// Application cursor keys (DECCKM) set by a VT-input program: what does Up become?
fn application_cursor_keys(which: Which, api: &ConptyApi) {
    let mut text = String::new();
    for (label, mode) in
        [("set (`CSI ? 1 h`)", &b"\x1b[?1h"[..]), ("reset (`CSI ? 1 l`)", b"\x1b[?1l")]
    {
        let mut script = Script::new();
        script.step("ocp:65001").step("icp:65001").step("in:vt").step("rf").write(mode);
        script.write(b"<<READY>>").sleep(60_000);
        let mut run = spawn(api, &script, 80, 24);
        run.cap.expect(b"<<READY>>");
        run.cap.settle(Duration::from_millis(200), Duration::from_secs(2));
        let plain = send(&mut run, b"\x1b[A");
        let win32 = send(&mut run, press(&[], 0x26, 0x48, 0, 0x100).as_bytes());
        let passed = find(&run.cap.snapshot(), mode).is_some();
        drop(run);
        text.push_str(&format!(
            "- DECCKM {label}, passed through to the terminal: {passed}; Up as plain `CSI A` \
             reaches the program as {plain}; Up in win32-input-mode as {win32}\n"
        ));
    }
    record(which, "input-decckm", &text);
}
both_builds!(decckm, super::application_cursor_keys);

/// `(name, query, the reply a terminal sends)`.
fn queries() -> Vec<(&'static str, &'static [u8], &'static [u8])> {
    vec![
        ("DA1", b"\x1b[c", b"\x1b[?61;4;6;7;14;21;22;23;24;28;32;42c"),
        ("DA2", b"\x1b[>c", b"\x1b[>0;10;1c"),
        ("DSR cursor position", b"\x1b[6n", b"\x1b[5;10R"),
        ("DSR status", b"\x1b[5n", b"\x1b[0n"),
        ("DECRQM 2026", b"\x1b[?2026$p", b"\x1b[?2026;2$y"),
        ("XTVERSION", b"\x1b[>0q", b"\x1bP>|Console 0.1\x1b\\"),
        ("kitty keyboard query", b"\x1b[?u", b"\x1b[?0u"),
        ("OSC 10 colour query", b"\x1b]10;?\x1b\\", b"\x1b]10;rgb:ffff/ffff/ffff\x1b\\"),
        ("DECRQSS SGR", b"\x1bP$qm\x1b\\", b"\x1bP1$r0m\x1b\\"),
        ("XTGETTCAP TN", b"\x1bP+q544e\x1b\\", b"\x1bP1+r544e=436f6e736f6c65\x1b\\"),
        (
            "kitty graphics query",
            b"\x1b_Gi=33,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\",
            b"\x1b_Gi=33;OK\x1b\\",
        ),
    ]
}

/// A program in VT-input mode asks a question: does the question reach the terminal, does the
/// build answer it itself, and does the terminal's answer reach the program?
fn query_replies(which: Which, api: &ConptyApi) {
    let mut text = crate::probe::row(&[
        "query".into(),
        "reaches the terminal".into(),
        "answered by the build itself".into(),
        "terminal's reply reaches the program as".into(),
    ]);
    text.push_str(&crate::probe::row(&vec!["---".to_owned(); 4]));
    let mut cases: Vec<(String, &[u8], &[u8], bool)> =
        queries().into_iter().map(|(n, q, r)| (n.to_owned(), q, r, true)).collect();
    cases.push((
        "DA1, the build's own start-up DA1 left unanswered".into(),
        b"\x1b[c",
        b"\x1b[?61;4c",
        false,
    ));
    for (name, query, reply, answer_startup) in cases {
        let mut script = Script::new();
        script.step("ocp:65001").step("icp:65001").step("in:vt").step("rf");
        script.write(b"<<READY>>").sleep(800).write(&[b"<<A>>", query, b"<<B>>"].concat());
        script.sleep(60_000);
        let mut run = spawn(api, &script, 80, 24);
        // A terminal answers the build's start-up DA1 request (the pinned build sends one).
        if answer_startup && run.cap.wait_for(b"\x1b[c", Duration::from_millis(500)).is_some() {
            run.input.write_all(b"\x1b[?61;4;6;7;14;21;22;23;24;28;32;42c").expect("answer");
        }
        let ready = run.cap.expect(b"<<READY>>");
        run.cap.expect(b"<<B>>");
        let out = run.cap.snapshot();
        let a = find(&out, b"<<A>>").expect("A");
        let b = find(&out, b"<<B>>").expect("B");
        let reached = if out[a + 5..b] == *query {
            "yes, in place".to_owned()
        } else if find(&out, query).is_some() {
            "yes, elsewhere".to_owned()
        } else {
            format!("no (between the sentinels: `{}`)", brief(&out[a + 5..b], 60))
        };
        run.cap.settle(Duration::from_millis(500), Duration::from_secs(2));
        let own = reports(&run, ready);
        let from = run.cap.len();
        run.input.write_all(reply).expect("reply");
        run.cap.settle(Duration::from_millis(500), Duration::from_secs(2));
        let delivered = reports(&run, from);
        drop(run);
        text.push_str(&crate::probe::row(&[
            format!("{name} `{}`", printable(query)),
            reached,
            own,
            format!("{delivered} (sent `{}`)", printable(reply)),
        ]));
    }
    record(which, "input-queries", &text);
}
both_builds!(queries_and_replies, super::query_replies);
