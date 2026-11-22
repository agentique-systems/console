//! Spike I on Linux (spec §19.2 "Spike I", §8.4, §8.5; `docs/progress/spikes/I.md`, Linux part):
//! text input and accessibility of the real window on the farm's X11 desktop, the cases of the
//! Windows spike where Linux has them.
//!
//! * **a11y-editor**: the input editor is an editable text to AT-SPI (role, Editable, Text
//!   interface with its text, caret and selection) and has the focus.
//! * **dead-altgr-de**, **altgr-pl**, **dead-altgr-sv**: dead keys and AltGr on the German,
//!   Polish and Swedish X layouts, in the editor and in a live cell (`read` in bash, then the
//!   line it got).
//! * **modifiers**: a right-side modifier works as its left twin in a live cell (Right Ctrl+C
//!   interrupts).
//! * **modifier-sides**: which side, AltGr, and the physical key reach a program (the patched
//!   `gpui_linux`): a program in the live cell asks for win32-input-mode, whose key records
//!   carry the scan code and the modifier keys by side; Right and Left Ctrl+A, AltGr+Q on the
//!   German layout (`@`, on the Q key), and AltGr released as `Multi_key` (Shift pressed after
//!   it, `lv3:ralt_switch_multikey`) leaving nothing held.
//! * **compose**: the Compose key's sequence `'` `e` gives é, in the editor and in a live cell,
//!   with nothing before it.
//! * **clipboard**, **primary**: CLIPBOARD copy and paste with another application; PRIMARY
//!   takes the editor's selection, and a middle click pastes PRIMARY in the editor and in a live
//!   cell (spec §8.4).
//! * **ime-ja**: Japanese through IBus with Mozc (XIM): the composition at the caret, the
//!   commit once, in the editor and in a live cell.
//! * **a11y-announce**: what AT-SPI announces while a live cell prints.

use std::process::{Child, Command, Stdio};

use super::desktop::output;
use super::driver::{Driver, pause, starting, wait_for, wait_until};
use super::x11::{SelectionOwner, X11};

/// Runs the cases; returns the failed checks.
pub(crate) fn run(d: &mut Driver) -> usize {
    // Without an input method first: the keyboard as X delivers it.
    if !open(d) {
        return d.finish();
    }
    editor_a11y(d);
    layouts(d);
    d.desktop.layout("us", None);
    modifiers(d);
    sides(d);
    clipboard(d);
    primary(d);
    announcements(d);
    // Then IBus with Mozc, started before the window, which connects to its XIM server when it
    // starts (XMODIFIERS).
    let closed = d.close();
    d.check("ime-ja", "the window closes for the input method's run", closed, "");
    let ibus = Ibus::start(d);
    match &ibus {
        Some(ibus) => {
            d.env.push(("XMODIFIERS".into(), "@im=ibus".into()));
            if open(d) {
                japanese(d, ibus);
            }
        }
        None => {
            d.check("ime-ja", "IBus with Mozc starts with its XIM server", false, "see the log");
        }
    }
    let failed = d.finish();
    drop(ibus);
    failed
}

/// Starts the window and waits for its bash notebook.
fn open(d: &mut Driver) -> bool {
    if !d.start() {
        d.check("I", "the window opens", false, "");
        return false;
    }
    let header = wait_for(180, || {
        let name = d.name_of("console.pane.header");
        (name.contains("bash") && !starting(&name)).then_some(name)
    });
    d.check("I", "a bash notebook opens", header.is_some(), d.name_of("console.pane.header"));
    header.is_some()
}

/// Empties the focused editor.
fn clear_editor(d: &Driver) {
    d.keys("ctrl+a");
    d.keys("BackSpace");
}

/// The editor's text.
fn editor(d: &Driver) -> String {
    d.editor_text(None).unwrap_or_default()
}

fn focus_editor(d: &Driver) -> bool {
    if !d.editor_focused(None)
        && let Some(editor) = d.by_id("console.input-editor")
    {
        d.click(&editor);
    }
    wait_until(10, || d.editor_focused(None))
}

fn editor_a11y(d: &mut Driver) {
    let case = "a11y-editor";
    focus_editor(d);
    clear_editor(d);
    d.type_text("hello world");
    let editor_node = d.by_id("console.input-editor");
    let Some(node) = editor_node else {
        d.check(case, "the input editor is in the tree", false, "");
        return;
    };
    d.check(
        case,
        "the input editor has the keyboard focus (AT-SPI Focused)",
        node.focused(),
        d.focused_id(),
    );
    d.check(
        case,
        "it is editable text (Editable, the Text interface)",
        node.has(super::atspi::state::EDITABLE) && node.implements("Text"),
        format!("role {}, interfaces {:?}", node.role, node.interfaces),
    );
    d.check(case, "named for what it is", !node.name.is_empty(), &node.name);
    let text = d.text(&node).unwrap_or_default();
    d.check(case, "its text is what was typed", text == "hello world", &text);
    d.keys("End");
    pause(300);
    let (caret, _) = d.caret(&node);
    d.check(
        case,
        "the caret is after the last character (End)",
        caret == Some(11),
        format!("{caret:?}"),
    );
    d.keys("ctrl+shift+Left");
    pause(300);
    let (_, selection) = d.caret(&node);
    d.check(
        case,
        "a selection of the last word reads as 6..11",
        selection == Some((6, 11)),
        format!("{selection:?}"),
    );
    d.shot("i-a11y-editor");
    clear_editor(d);
}

/// Types `keys` (each a chord, or a list of keys held together) into the editor and into a
/// live cell (`read` in bash) under the X layout `layout`; checks that both got `expected`.
fn layout_case(d: &mut Driver, case: &str, layout: &str, keys: &[&[&str]], expected: &str) {
    if !d.desktop.layout(layout, None) {
        d.check(case, &format!("the {layout} layout is set (setxkbmap)"), false, "");
        return;
    }
    pause(800);
    focus_editor(d);
    clear_editor(d);
    for chord in keys {
        if chord.len() == 1 {
            d.keys(chord[0]);
        } else {
            d.desktop.hold(chord);
        }
    }
    pause(500);
    let typed = editor(d);
    d.check(case, &format!("editor: {expected}"), typed == expected, &typed);
    d.shot(&format!("i-{case}-editor"));
    clear_editor(d);
    // The live cell: the program reads one line and prints it back. The command is typed on
    // the US layout.
    d.desktop.layout("us", None);
    pause(500);
    let command = format!("read -r line; echo \"{case}:$line\"");
    d.type_text(&command);
    d.keys("Return");
    let live = wait_until(20, || d.header_of(None, &command).is_some_and(|h| h.is("running")));
    let live = live && wait_until(10, || !d.editor_focused(None));
    d.check(case, "the live cell has the keyboard", live, d.focused_id());
    d.desktop.layout(layout, None);
    pause(800);
    for chord in keys {
        if chord.len() == 1 {
            d.keys(chord[0]);
        } else {
            d.desktop.hold(chord);
        }
    }
    d.desktop.layout("us", None);
    pause(500);
    d.keys("Return");
    let header = wait_for(20, || d.header_of(None, &command).filter(|h| !h.busy()));
    let got = header.as_ref().and_then(|h| d.output_settled(None, &h.cell)).unwrap_or_default();
    let line = got
        .lines()
        .find_map(|l| l.strip_prefix(&format!("{case}:")))
        .unwrap_or_default()
        .to_owned();
    d.check(case, &format!("live cell: the program read {expected}"), line == expected, &got);
}

fn layouts(d: &mut Driver) {
    let altgr = "ISO_Level3_Shift";
    layout_case(
        d,
        "dead-altgr-de",
        "de",
        &[&["dead_circumflex"], &["e"], &["dead_acute"], &["a"], &[altgr, "q"], &[altgr, "e"]],
        "êá@€",
    );
    layout_case(
        d,
        "altgr-pl",
        "pl",
        &[&[altgr, "a"], &[altgr, "l"], &["Shift_L", altgr, "a"]],
        "ąłĄ",
    );
    layout_case(d, "dead-altgr-sv", "se", &[&["dead_diaeresis"], &["u"], &[altgr, "2"]], "ü@");
    // xdotool maps Multi_key to a spare key code for the press when the layout has none.
    layout_case(d, "compose", "us", &[&["Multi_key"], &["apostrophe"], &["e"]], "é");
}

fn modifiers(d: &mut Driver) {
    let case = "modifiers";
    focus_editor(d);
    clear_editor(d);
    // A program that waits: Right Ctrl+C must interrupt it as Left Ctrl+C does.
    let command = "sleep 60";
    d.type_text(command);
    d.keys("Return");
    let live = wait_until(20, || d.header_of(None, command).is_some_and(|h| h.is("running")))
        && wait_until(10, || !d.editor_focused(None));
    d.check(case, "a program runs in the live cell", live, d.focused_id());
    d.desktop.hold(&["Control_R", "c"]);
    let ended = wait_for(20, || d.header_of(None, command).filter(|h| !h.busy()));
    d.check(
        case,
        "Right Ctrl+C in the live cell interrupts it, as Left Ctrl+C does",
        ended.is_some(),
        ended.map(|h| h.label).unwrap_or_default(),
    );
    // Right Shift types capitals in the editor.
    focus_editor(d);
    d.desktop.hold(&["Shift_R", "a"]);
    d.desktop.hold(&["Shift_L", "b"]);
    pause(300);
    let typed = editor(d);
    d.check(case, "Right and Left Shift both type capitals", typed == "AB", &typed);
    clear_editor(d);
}

/// A program that asks for win32-input-mode, as ConPTY's console host does, so that every key
/// reaches it as a `KEY_EVENT_RECORD` (`ESC [ vk ; scan ; char ; down ; state ; repeat _`); it
/// prints the records it read once an x arrives, as a record or as text.
const W32_KEYS: &str = r#"import os, select, sys, termios, time, tty
fd = sys.stdin.fileno()
old = termios.tcgetattr(fd)
tty.setraw(fd)
os.write(1, b"\x1b[?9001h")
time.sleep(0.3)
os.write(1, b"w32-ready\r\n")
data = b""
end = time.time() + 60
while time.time() < end and b";120;1;" not in data and b"x" not in data:
    if select.select([fd], [], [], 0.5)[0]:
        data += os.read(fd, 4096)
os.write(1, b"\x1b[?9001l")
termios.tcsetattr(fd, termios.TCSADRAIN, old)
for record in data.split(b"\x1b["):
    if record.endswith(b"_"):
        print("w32:" + record[:-1].decode())
"#;

/// `dwControlKeyState` bits.
const RIGHT_ALT_PRESSED: u32 = 0x1;
const RIGHT_CTRL_PRESSED: u32 = 0x4;
const LEFT_CTRL_PRESSED: u32 = 0x8;

fn sides(d: &mut Driver) {
    let case = "modifier-sides";
    let script = d.setup.data_dir.join("w32keys.py");
    if let Err(error) = std::fs::write(&script, W32_KEYS) {
        d.check(case, "the probe program is written", false, error.to_string());
        return;
    }
    focus_editor(d);
    clear_editor(d);
    let command = format!("python3 '{}'", script.display());
    d.type_text(&command);
    d.keys("Return");
    let ready = wait_until(20, || d.live_text(None).is_some_and(|t| t.contains("w32-ready")))
        && wait_until(10, || !d.editor_focused(None));
    d.check(case, "a program in the live cell asks for win32-input-mode", ready, d.focused_id());
    if !ready {
        d.shot("i-modifier-sides-failed");
        return;
    }
    // The keys by key code (XTEST), looked up in the keymap of the moment: xdotool would press
    // Control_L along with Control_R.
    let x = X11::connect();
    let press = |keysyms: &[u32]| {
        let Ok(x) = &x else { return false };
        let codes: Option<Vec<u8>> =
            keysyms.iter().map(|keysym| x.keycode(*keysym).ok().flatten()).collect();
        codes.is_some_and(|codes| x.hold_keycodes(&codes).is_ok())
    };
    const CONTROL_L: u32 = 0xffe3;
    const CONTROL_R: u32 = 0xffe4;
    const LEVEL3_SHIFT: u32 = 0xfe03;
    let mut pressed_all = press(&[CONTROL_R, u32::from(b'a')]);
    pressed_all &= press(&[CONTROL_L, u32::from(b'a')]);
    d.desktop.layout("de", None);
    pause(800);
    pressed_all &= press(&[LEVEL3_SHIFT, u32::from(b'q')]);
    d.desktop.layout("us", None);
    pause(500);
    // AltGr, then Shift; AltGr goes up first, as `Multi_key` on this option (key codes of the
    // farm's evdev keymap: Right Alt 108, Left Shift 50); then a plain A.
    let multikey = d.desktop.layout_options("us", "lv3:ralt_switch_multikey");
    pause(800);
    let sequence = [(true, 108), (true, 50), (false, 108), (false, 50)];
    pressed_all &= multikey && x.as_ref().is_ok_and(|x| x.fake_keys(&sequence).is_ok());
    pressed_all &= press(&[u32::from(b'a')]);
    d.desktop.layout_options("us", "");
    pause(500);
    d.keys("x");
    let header = wait_for(20, || d.header_of(None, &command).filter(|h| !h.busy()));
    d.check(case, "the keys are pressed by key code (XTEST)", pressed_all, "");
    let got = header.as_ref().and_then(|h| d.output_settled(None, &h.cell)).unwrap_or_default();
    // vk, scan, char, down, state, repeat.
    let records: Vec<Vec<u32>> = got
        .lines()
        .filter_map(|line| line.trim().strip_prefix("w32:"))
        .map(|record| record.split(';').filter_map(|field| field.parse().ok()).collect())
        .filter(|fields: &Vec<u32>| fields.len() == 6)
        .collect();
    let control = RIGHT_CTRL_PRESSED | LEFT_CTRL_PRESSED;
    let pressed = |scan: u32, state: u32, mask: u32| {
        records.iter().any(|r| r[1] == scan && r[3] == 1 && r[4] & mask == state)
    };
    let detail = format!("{} records: {got}", records.len());
    d.check(
        case,
        "Right Ctrl+A reaches the program as right Control (A's scan code 30)",
        pressed(30, RIGHT_CTRL_PRESSED, control),
        &detail,
    );
    d.check(
        case,
        "Left Ctrl+A reaches the program as left Control",
        pressed(30, LEFT_CTRL_PRESSED, control),
        &detail,
    );
    let altgr = LEFT_CTRL_PRESSED | RIGHT_ALT_PRESSED;
    let at = records
        .iter()
        .any(|r| r[1] == 16 && r[2] == u32::from(b'@') && r[3] == 1 && r[4] & altgr == altgr);
    d.check(
        case,
        "AltGr+Q on the German layout reaches the program as @ with AltGr on the Q key (scan \
         code 16)",
        at,
        &detail,
    );
    let plain_a = records.iter().any(|r| {
        r[1] == 30 && r[2] == u32::from(b'a') && r[3] == 1 && r[4] & (altgr | control) == 0
    });
    d.check(
        case,
        "AltGr released as Multi_key (Shift pressed after it) leaves nothing held: a plain A \
         after it carries no AltGr",
        plain_a,
        &detail,
    );
}

fn selection(name: &str) -> String {
    match X11::connect().and_then(|x| x.selection(name)) {
        Ok(Some(text)) => text,
        Ok(None) => "(no owner)".to_owned(),
        Err(error) => format!("(unreadable: {error:#})"),
    }
}

fn clipboard(d: &mut Driver) {
    let case = "clipboard";
    focus_editor(d);
    clear_editor(d);
    d.type_text("copy-from-console");
    d.keys("ctrl+a");
    d.keys("ctrl+c");
    let copied = wait_for(5, || Some(selection("CLIPBOARD")).filter(|t| t == "copy-from-console"));
    d.check(
        case,
        "Ctrl+C in the editor puts the selection on CLIPBOARD for other applications",
        copied.is_some(),
        selection("CLIPBOARD"),
    );
    clear_editor(d);
    let owner = SelectionOwner::new("CLIPBOARD", "pasted-from-outside");
    d.check(
        case,
        "another application owns CLIPBOARD",
        owner.is_ok(),
        owner.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default(),
    );
    d.keys("ctrl+v");
    let pasted = wait_until(5, || editor(d) == "pasted-from-outside");
    d.check(case, "Ctrl+V in the editor pastes another application's CLIPBOARD", pasted, editor(d));
    clear_editor(d);
    let command = "read -r line; echo \"clip:$line\"";
    d.type_text(command);
    d.keys("Return");
    let live = wait_until(20, || d.header_of(None, command).is_some_and(|h| h.is("running")))
        && wait_until(10, || !d.editor_focused(None));
    d.check(case, "a program reads a line in the live cell", live, d.focused_id());
    d.keys("ctrl+shift+v");
    pause(500);
    d.keys("Return");
    let header = wait_for(20, || d.header_of(None, command).filter(|h| !h.busy()));
    let got = header.as_ref().and_then(|h| d.output_settled(None, &h.cell)).unwrap_or_default();
    d.check(
        case,
        "Ctrl+Shift+V in the live cell pastes CLIPBOARD into the program",
        got.contains("clip:pasted-from-outside"),
        &got,
    );
    drop(owner);
}

fn primary(d: &mut Driver) {
    let case = "primary";
    focus_editor(d);
    clear_editor(d);
    d.type_text("primary-from-console");
    d.keys("shift+Home");
    let selected =
        wait_for(5, || Some(selection("PRIMARY")).filter(|t| t == "primary-from-console"));
    d.check(
        case,
        "a selection in the editor becomes PRIMARY for other applications",
        selected.is_some(),
        selection("PRIMARY"),
    );
    clear_editor(d);
    let owner = SelectionOwner::new("PRIMARY", "middle-from-outside");
    d.check(
        case,
        "another application owns PRIMARY",
        owner.is_ok(),
        owner.as_ref().err().map(|e| format!("{e:#}")).unwrap_or_default(),
    );
    if let Some((x, y)) = d.by_id("console.input-editor").and_then(|e| d.point_of(&e)) {
        d.desktop.middle_click(x, y);
    }
    let pasted = wait_until(5, || editor(d).contains("middle-from-outside"));
    d.check(case, "a middle click in the editor pastes PRIMARY", pasted, editor(d));
    clear_editor(d);
    let command = "read -r line; echo \"primary:$line\"";
    d.type_text(command);
    d.keys("Return");
    let live = wait_until(20, || d.header_of(None, command).is_some_and(|h| h.is("running")))
        && wait_until(10, || !d.editor_focused(None));
    d.check(case, "a program reads a line in the live cell", live, d.focused_id());
    if let Some((x, y)) = d.live_screens(None).into_iter().next().and_then(|s| d.point_of(&s)) {
        d.desktop.middle_click(x, y);
    }
    pause(500);
    d.keys("Return");
    let header = wait_for(20, || d.header_of(None, command).filter(|h| !h.busy()));
    let got = header.as_ref().and_then(|h| d.output_settled(None, &h.cell)).unwrap_or_default();
    d.check(
        case,
        "a middle click in the live cell pastes PRIMARY into the program",
        got.contains("primary:middle-from-outside"),
        &got,
    );
    d.shot("i-primary");
    drop(owner);
}

/// IBus with Mozc, started for this run: `ibus-daemon` with its XIM server, the Mozc engine
/// selected. Ended on drop.
struct Ibus {
    daemon: Child,
}

impl Ibus {
    fn start(d: &Driver) -> Option<Ibus> {
        // Mozc comes up in direct input unless told otherwise (`active_on_launch`), in the
        // builder user's own configuration: the builder is disposable.
        if let Some(home) = std::env::var_os("HOME") {
            let dir = std::path::Path::new(&home).join(".config").join("mozc");
            let config = "engines {\n  name : \"mozc-jp\"\n  longname : \"Mozc\"\n  \
                          layout : \"default\"\n  layout_variant : \"\"\n  layout_option : \"\"\n  \
                          rank : 80\n}\nactive_on_launch: True\n";
            let written = std::fs::create_dir_all(&dir)
                .and_then(|()| std::fs::write(dir.join("ibus_config.textproto"), config));
            if let Err(error) = written {
                d.log(format!("Mozc's configuration: {error}"));
            }
        }
        let log = d.setup.out.join("logs").join("ibus.log");
        let file = std::fs::File::create(&log).ok()?;
        let daemon = Command::new("ibus-daemon")
            .args(["--replace", "--xim", "--panel", "disable"])
            .stdin(Stdio::null())
            .stdout(file.try_clone().ok()?)
            .stderr(file)
            .spawn();
        let daemon = match daemon {
            Ok(daemon) => daemon,
            Err(error) => {
                d.log(format!("ibus-daemon: {error}"));
                return None;
            }
        };
        let ibus = Ibus { daemon };
        let engines =
            wait_for(30, || output("ibus", &["list-engine"]).filter(|list| list.contains("mozc")));
        d.log(format!(
            "IBus engines: {}",
            engines
                .as_deref()
                .unwrap_or("(none)")
                .split_whitespace()
                .filter(|w| w.contains("mozc"))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        engines.as_ref()?;
        // The window finds the input method through its XIM server, once, when it starts.
        let xim = wait_for(30, || {
            X11::connect()
                .and_then(|x| x.xim_servers())
                .ok()
                .filter(|servers| servers.iter().any(|s| s.contains("ibus")))
        });
        d.log(format!("XIM servers: {xim:?}"));
        xim?;
        Some(ibus)
    }

    /// Selects `engine` (`mozc-jp`, or none: `xkb:us::eng`); true when IBus then names it as
    /// its engine (`ibus engine` exits with 1 here even when it switched).
    fn engine(&self, name: &str) -> bool {
        super::desktop::run("ibus", &["engine", name]);
        wait_until(5, || output("ibus", &["engine"]).is_some_and(|now| now.trim() == name))
    }
}

impl Drop for Ibus {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
    }
}

fn japanese(d: &mut Driver, ibus: &Ibus) {
    let case = "ime-ja";
    focus_editor(d);
    clear_editor(d);
    let engine = ["mozc-jp"].into_iter().find(|engine| ibus.engine(engine));
    d.check(
        case,
        "the Mozc engine is selected",
        engine.is_some(),
        output("ibus", &["engine"]).unwrap_or_default(),
    );
    pause(1000);
    // Mozc in direct input types letters as they are: switch it to Hiragana (Hankaku/Zenkaku),
    // as a person does.
    d.type_text("a");
    pause(500);
    if editor(d) == "a" {
        d.log("Mozc is in direct input: Hankaku/Zenkaku");
        clear_editor(d);
        d.keys("Zenkaku_Hankaku");
        pause(500);
    } else {
        d.keys("Escape");
        clear_editor(d);
    }
    d.type_text("nihon");
    pause(800);
    let composing = editor(d);
    d.shot("i-ime-ja-composing");
    d.check(case, "the composition is not committed while typing (nothing in the editor's text yet, or the preedit)", !composing.contains("nihon"), &composing);
    d.keys("space");
    pause(800);
    d.shot("i-ime-ja-candidates");
    d.keys("Return");
    pause(800);
    let committed = editor(d);
    d.check(
        case,
        "editor: Space converts, Enter commits 日本 once",
        committed == "日本",
        &committed,
    );
    clear_editor(d);
    let command = "read -r line; echo \"ja:$line\"";
    ibus.engine("xkb:us::eng");
    pause(500);
    d.type_text(command);
    d.keys("Return");
    let live = wait_until(20, || d.header_of(None, command).is_some_and(|h| h.is("running")))
        && wait_until(10, || !d.editor_focused(None));
    d.check(case, "a program reads a line in the live cell", live, d.focused_id());
    if let Some(engine) = engine {
        ibus.engine(engine);
    }
    pause(1000);
    d.type_text("nihon");
    pause(500);
    d.shot("i-ime-ja-live-composing");
    d.keys("space");
    pause(500);
    d.keys("Return");
    pause(800);
    ibus.engine("xkb:us::eng");
    pause(500);
    d.keys("Return");
    let header = wait_for(20, || d.header_of(None, command).filter(|h| !h.busy()));
    let got = header.as_ref().and_then(|h| d.output_settled(None, &h.cell)).unwrap_or_default();
    d.check(
        case,
        "live cell: the program read 日本 once",
        got.lines().any(|l| l == "ja:日本"),
        &got,
    );
}

fn announcements(d: &mut Driver) {
    let case = "a11y-announce";
    let listener = match d.atspi.listen("Announcement") {
        Ok(listener) => listener,
        Err(error) => {
            d.check(
                case,
                "AT-SPI announcement events can be listened to",
                false,
                format!("{error:#}"),
            );
            return;
        }
    };
    focus_editor(d);
    let command = "for i in 1 2 3 4 5 6; do echo announce-$i; sleep 0.5; done";
    d.type_text(command);
    d.keys("Return");
    wait_for(30, || d.header_of(None, command).filter(|h| !h.busy()));
    pause(1500);
    let heard: Vec<(String, i32, String)> = listener.try_iter().collect();
    d.log(format!("AT-SPI announcements while a live cell printed: {heard:?}"));
    let polite: Vec<&(String, i32, String)> =
        heard.iter().filter(|(_, level, _)| *level == 1).collect();
    d.checks.known(
        case,
        "a live cell's new output is announced politely (spec §8.5): the window has no live region",
        !polite.is_empty(),
        format!("{} announcement(s): {heard:?}", heard.len()),
    );
}
