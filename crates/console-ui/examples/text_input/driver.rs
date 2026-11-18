//! The Spike I driver (spec §19.2): runs every case in the EC2 desktop session and records the
//! evidence.
//!
//! Per case it starts `text_input app` (its own executable) with a fresh log, puts the window in
//! the foreground, switches the window's thread to the case's keyboard layout or input method
//! (`WM_INPUTLANGCHANGEREQUEST`, then `WM_IME_CONTROL` for the input method's mode), types with
//! `SendInput` scan codes so that the layout applies, takes screenshots while composing, and
//! checks the app's log and the window's UI Automation tree. Each case ends with a list of
//! checks (pass, fail, or information) written to `results.json` and printed as `CASE` lines.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::UI::Input::Ime::{
    IMC_SETCONVERSIONMODE, IMC_SETOPENSTATUS, ImmGetDefaultIMEWnd,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyboardLayoutList, HKL, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KLF_NOTELLSHELL,
    LoadKeyboardLayoutW, MAPVK_VK_TO_VSC, MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, GetForegroundWindow, GetWindowThreadProcessId,
    PostMessageW, SMTO_ABORTIFHUNG, SendMessageTimeoutW, SetForegroundWindow, WM_IME_CONTROL,
    WM_INPUTLANGCHANGEREQUEST,
};
use windows::core::HSTRING;

use crate::app::Area;
use crate::screen::{self, TopWindow};
use crate::uia::{self, Uia};

/// `WM_IME_CONTROL` commands that read the input method's state.
const IMC_GETCONVERSIONMODE: u32 = 0x0001;
const IMC_GETOPENSTATUS: u32 = 0x0005;

/// Conversion modes set before typing: Japanese Hiragana with romaji input, native mode for the
/// Chinese and Korean input methods.
const JAPANESE_HIRAGANA: u32 = 0x0001 | 0x0008 | 0x0010;
const NATIVE: u32 = 0x0001;

/// Time between two synthetic key events: long enough for the app to handle each.
const STEP: Duration = Duration::from_millis(40);

const US: &str = "00000409";
const GERMAN: &str = "00000407";
const POLISH_PROGRAMMERS: &str = "00000415";
const SWEDISH: &str = "0000041D";
const JAPANESE: &str = "00000411";
const CHINESE_SIMPLIFIED: &str = "00000804";
const KOREAN: &str = "00000412";

/// A key to press: a set-1 scan code (so that the active layout decides what it types), or a
/// virtual key for keys whose scan code is ambiguous (Pause, Num Lock, F13–F24, IME keys).
#[derive(Clone, Copy, Debug)]
enum Stroke {
    Scan(u16, bool),
    Vk(u16, bool),
}

const fn sc(code: u16) -> Stroke {
    Stroke::Scan(code, false)
}

const fn ext(code: u16) -> Stroke {
    Stroke::Scan(code, true)
}

const fn vk(code: u16) -> Stroke {
    Stroke::Vk(code, false)
}

const LSHIFT: Stroke = sc(0x2A);
const RSHIFT: Stroke = sc(0x36);
const LCTRL: Stroke = sc(0x1D);
const RCTRL: Stroke = ext(0x1D);
const LALT: Stroke = sc(0x38);
const RALT: Stroke = ext(0x38);
const LWIN: Stroke = ext(0x5B);
const RWIN: Stroke = ext(0x5C);
const ENTER: Stroke = sc(0x1C);
const KP_ENTER: Stroke = ext(0x1C);
const ESCAPE: Stroke = sc(0x01);
const SPACE: Stroke = sc(0x39);
const HOME: Stroke = ext(0x47);
const END: Stroke = ext(0x4F);
const LEFT: Stroke = ext(0x4B);
const KP_1: Stroke = sc(0x4F);
const KP_ADD: Stroke = sc(0x4E);
const NUM_LOCK: Stroke = Stroke::Vk(0x90, true);
const PAUSE: Stroke = vk(0x13);
const SCROLL_LOCK: Stroke = sc(0x46);
const PERIOD: Stroke = sc(0x34);
const F13: Stroke = vk(0x7C);
/// `VK_CONVERT` (変換): the Japanese reconversion key.
const CONVERT: Stroke = vk(0x1C);

/// Scan codes of the letters and space at their US positions.
fn letters(text: &str) -> Vec<Stroke> {
    text.chars()
        .filter_map(|c| {
            let code = match c {
                'a' => 0x1E,
                'b' => 0x30,
                'c' => 0x2E,
                'd' => 0x20,
                'e' => 0x12,
                'f' => 0x21,
                'g' => 0x22,
                'h' => 0x23,
                'i' => 0x17,
                'j' => 0x24,
                'k' => 0x25,
                'l' => 0x26,
                'm' => 0x32,
                'n' => 0x31,
                'o' => 0x18,
                'p' => 0x19,
                'q' => 0x10,
                'r' => 0x13,
                's' => 0x1F,
                't' => 0x14,
                'u' => 0x16,
                'v' => 0x2F,
                'w' => 0x11,
                'x' => 0x2D,
                'y' => 0x15,
                'z' => 0x2C,
                ' ' => 0x39,
                _ => return None,
            };
            Some(sc(code))
        })
        .collect()
}

/// Standard base64 (RFC 4648, with padding).
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let triple = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (index, byte)| acc | (u32::from(*byte) << (16 - 8 * index)));
        for index in 0..4 {
            if index <= chunk.len() {
                text.push(char::from(ALPHABET[((triple >> (18 - 6 * index)) & 0x3F) as usize]));
            } else {
                text.push('=');
            }
        }
    }
    text
}

fn key_input(stroke: Stroke, up: bool) -> INPUT {
    let (vk, scan, mut flags) = match stroke {
        Stroke::Scan(scan, extended) => {
            let flags = if extended {
                KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY
            } else {
                KEYEVENTF_SCANCODE
            };
            (VIRTUAL_KEY(0), scan, flags)
        }
        Stroke::Vk(vk, extended) => {
            // SAFETY: a plain value conversion on the calling thread's layout.
            let scan = unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } as u16;
            let flags = if extended { KEYEVENTF_EXTENDEDKEY } else { KEYBD_EVENT_FLAGS(0) };
            (VIRTUAL_KEY(vk), scan, flags)
        }
    };
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT { wVk: vk, wScan: scan, dwFlags: flags, time: 0, dwExtraInfo: 0 },
        },
    }
}

pub(crate) struct DriveArgs {
    out: PathBuf,
    only: Vec<String>,
}

pub(crate) fn parse_args(args: &[String]) -> Result<DriveArgs, String> {
    let mut parsed = DriveArgs { out: PathBuf::from("target/criterion/spike-i"), only: Vec::new() };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        match flag.as_str() {
            "--out" => parsed.out = PathBuf::from(value),
            "--only" => parsed.only = value.split(',').map(str::to_owned).collect(),
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    Ok(parsed)
}

// ---------------------------------------------------------------------------------------------
// Checks and outcomes

#[derive(Default)]
struct Checks {
    items: Vec<Value>,
    /// The case records behaviour without a pass/fail expectation.
    informational: bool,
}

impl Checks {
    fn check(&mut self, name: impl Into<String>, ok: bool, detail: Value) {
        self.items.push(json!({"check": name.into(), "ok": ok, "detail": detail}));
    }

    fn info(&mut self, name: impl Into<String>, detail: Value) {
        self.items.push(json!({"check": name.into(), "ok": null, "detail": detail}));
    }

    fn verdict(&self) -> &'static str {
        if self.items.iter().any(|item| item["ok"] == false) {
            "FAIL"
        } else if self.informational {
            "INFO"
        } else {
            "PASS"
        }
    }
}

struct Outcome {
    case: String,
    checks: Checks,
    evidence: Value,
}

impl Outcome {
    fn json(&self) -> Value {
        json!({
            "case": self.case,
            "verdict": self.checks.verdict(),
            "checks": self.checks.items,
            "evidence": self.evidence,
        })
    }

    fn print(&self) {
        println!("CASE {} {}", self.case, self.checks.verdict());
        for item in &self.checks.items {
            let mark = match item["ok"].as_bool() {
                Some(true) => "ok  ",
                Some(false) => "FAIL",
                None => "info",
            };
            let mut detail = item["detail"].to_string();
            if detail.len() > 600 {
                let mut cut = 600;
                while !detail.is_char_boundary(cut) {
                    cut -= 1;
                }
                detail.truncate(cut);
                detail.push_str("...");
            }
            println!("  [{mark}] {}: {detail}", item["check"].as_str().unwrap_or(""));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Reading the app's log

fn of_kind<'a>(events: &'a [Value], kind: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
    events.iter().filter(move |event| event["kind"] == kind)
}

/// The live cell's key events that are not releases.
fn presses(events: &[Value]) -> Vec<&Value> {
    of_kind(events, "key_event").filter(|event| event["event"]["action"] != "RELEASE").collect()
}

fn press_summary(event: &Value) -> Value {
    json!({
        "key": event["event"]["key"],
        "action": event["event"]["action"],
        "text": event["event"]["text"],
        "mods": event["event"]["modifier_names"],
        "physical": event["event"]["physical"],
        "dead": event["dead"],
    })
}

fn has_mod(event: &Value, name: &str) -> bool {
    event["event"]["modifier_names"]
        .as_array()
        .is_some_and(|names| names.iter().any(|candidate| candidate == name))
}

fn editor_content(events: &[Value]) -> Option<String> {
    of_kind(events, "editor").last().and_then(|event| event["content"].as_str()).map(str::to_owned)
}

fn ime_ops<'a>(events: &'a [Value], area: Area, op: &'a str) -> Vec<&'a Value> {
    of_kind(events, "ime")
        .filter(|event| event["area"] == area.as_str() && event["op"] == op)
        .collect()
}

/// The composition after the last input-method call in `area`: the marked text, or empty after a
/// commit or a clear (`replace`, also with empty text).
fn composition_text(events: &[Value], area: Area) -> Option<&str> {
    of_kind(events, "ime")
        .filter(|event| event["area"] == area.as_str())
        .filter(|event| event["op"] == "mark" || event["op"] == "replace")
        .last()
        .map(|event| if event["op"] == "mark" { event["text"].as_str().unwrap_or("") } else { "" })
}

fn time(event: &Value) -> f64 {
    event["t"].as_f64().unwrap_or(0.0)
}

/// One expected key press of the live cell.
struct Expect {
    key: &'static str,
    /// Expected text; `None`: not checked.
    text: Option<&'static str>,
    has: &'static [&'static str],
    lacks: &'static [&'static str],
    physical: Option<&'static str>,
}

const fn expect(key: &'static str, text: Option<&'static str>) -> Expect {
    Expect { key, text, has: &[], lacks: &[], physical: None }
}

impl Expect {
    const fn with(mut self, has: &'static [&'static str], lacks: &'static [&'static str]) -> Self {
        self.has = has;
        self.lacks = lacks;
        self
    }

    const fn at(mut self, physical: &'static str) -> Self {
        self.physical = Some(physical);
        self
    }

    fn matches(&self, event: &Value) -> bool {
        event["event"]["key"] == self.key
            && self.text.is_none_or(|text| event["event"]["text"] == text)
            && self.has.iter().all(|name| has_mod(event, name))
            && !self.lacks.iter().any(|name| has_mod(event, name))
            && self.physical.is_none_or(|physical| event["event"]["physical"] == physical)
    }

    fn json(&self) -> Value {
        json!({
            "key": self.key,
            "text": self.text,
            "has": self.has,
            "lacks": self.lacks,
            "physical": self.physical,
        })
    }
}

fn check_presses(checks: &mut Checks, actual: &[&Value], expected: &[Expect]) {
    for (index, want) in expected.iter().enumerate() {
        let got = actual.get(index).copied();
        checks.check(
            format!("press {index}: {}", want.key),
            got.is_some_and(|event| want.matches(event)),
            json!({"expected": want.json(), "got": got.map(press_summary)}),
        );
    }
    if actual.len() > expected.len() {
        checks.info(
            "further presses",
            json!(
                actual[expected.len()..]
                    .iter()
                    .map(|event| press_summary(event))
                    .collect::<Vec<_>>()
            ),
        );
    }
}

/// Every press of the live cell is followed by exactly one release of the same key.
fn check_releases(checks: &mut Checks, events: &[Value]) {
    let mut open: Vec<String> = Vec::new();
    let mut unpaired = Vec::new();
    for event in of_kind(events, "key_event") {
        let key = format!("{}|{}", event["event"]["key"], event["event"]["physical"]);
        match event["event"]["action"].as_str() {
            Some("PRESS") => open.push(key),
            Some("RELEASE") => match open.iter().position(|candidate| *candidate == key) {
                Some(index) => {
                    open.remove(index);
                }
                None => unpaired.push(key),
            },
            _ => {}
        }
    }
    checks.check(
        "every press has one release",
        open.is_empty() && unpaired.is_empty(),
        json!({"pressed_never_released": open, "released_never_pressed": unpaired}),
    );
}

// ---------------------------------------------------------------------------------------------
// A running app

struct Session {
    name: String,
    child: Child,
    hwnd: HWND,
    log: PathBuf,
    out: PathBuf,
    scale: f64,
    shots: Vec<String>,
    notes: Vec<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The app is this driver's own child: stop it through the handle the driver holds.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Session {
    fn events(&self) -> Vec<Value> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn count(&self) -> usize {
        self.events().len()
    }

    fn since(&self, start: usize) -> Vec<Value> {
        let mut events = self.events();
        events.drain(..start.min(events.len()));
        events
    }

    fn wait_for(&self, timeout: Duration, wanted: impl Fn(&Value) -> bool) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(event) = self.events().into_iter().find(|event| wanted(event)) {
                return Some(event);
            }
            if Instant::now() >= deadline {
                return None;
            }
            sleep(Duration::from_millis(100));
        }
    }

    /// Waits until the log has not grown for 400 ms (at most 6 s).
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(6);
        let length = || fs::metadata(&self.log).map(|meta| meta.len()).unwrap_or(0);
        let mut last = length();
        let mut stable_since = Instant::now();
        while Instant::now() < deadline {
            sleep(Duration::from_millis(100));
            let now = length();
            if now != last {
                last = now;
                stable_since = Instant::now();
            } else if stable_since.elapsed() >= Duration::from_millis(400) {
                return;
            }
        }
    }

    fn send(&mut self, stroke: Stroke, up: bool) {
        let inputs = [key_input(stroke, up)];
        // SAFETY: one fully initialised keyboard INPUT and its size.
        let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
        if sent != 1 {
            self.notes.push(format!("SendInput refused {stroke:?} up={up}"));
        }
        sleep(STEP);
    }

    fn tap(&mut self, stroke: Stroke) {
        self.send(stroke, false);
        self.send(stroke, true);
    }

    fn chord(&mut self, modifiers: &[Stroke], key: Stroke) {
        for modifier in modifiers {
            self.send(*modifier, false);
        }
        self.tap(key);
        for modifier in modifiers.iter().rev() {
            self.send(*modifier, true);
        }
    }

    fn type_strokes(&mut self, strokes: &[Stroke]) {
        for stroke in strokes {
            self.tap(*stroke);
        }
    }

    /// Saves a PNG of the desktop, and the same PNG as base64 in `<name>-<step>-png.json`: the
    /// remote run uploads only JSON files under `target/criterion` (`docs/infra/remote.md`).
    fn screenshot(&mut self, step: &str) -> String {
        let file = format!("{}-{step}.png", self.name);
        let path = self.out.join(&file);
        let saved = screen::screenshot(&path).and_then(|()| {
            let bytes = fs::read(&path).map_err(|error| error.to_string())?;
            let wrapped = json!({"file": file, "png_base64": base64(&bytes)});
            fs::write(self.out.join(format!("{}-{step}-png.json", self.name)), wrapped.to_string())
                .map_err(|error| error.to_string())
        });
        match saved {
            Ok(()) => {
                self.shots.push(file.clone());
                file
            }
            Err(error) => {
                self.notes.push(format!("screenshot {step}: {error}"));
                String::new()
            }
        }
    }

    fn is_foreground(&self) -> bool {
        // SAFETY: a plain query.
        unsafe { GetForegroundWindow() == self.hwnd }
    }

    /// Makes the app's window the foreground window, so that `SendInput` reaches it.
    fn bring_to_front(&mut self) -> bool {
        if self.is_foreground() {
            return true;
        }
        // SAFETY: window-manager calls with this session's window and process.
        unsafe {
            let _ = AllowSetForegroundWindow(self.child.id());
            let _ = SetForegroundWindow(self.hwnd);
        }
        sleep(Duration::from_millis(200));
        if self.is_foreground() {
            return true;
        }
        // Holding Alt lifts the foreground lock for the duration of the call.
        let alt = Stroke::Vk(0x12, false);
        self.send(alt, false);
        // SAFETY: as above.
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        self.send(alt, true);
        sleep(Duration::from_millis(200));
        if self.is_foreground() {
            return true;
        }
        // SAFETY: attaches this thread's input to the foreground thread for one call and
        // detaches it again.
        unsafe {
            let foreground = GetForegroundWindow();
            let thread = GetWindowThreadProcessId(foreground, None);
            let own = GetCurrentThreadId();
            let _ = AttachThreadInput(own, thread, true);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = BringWindowToTop(self.hwnd);
            let _ = AttachThreadInput(own, thread, false);
        }
        sleep(Duration::from_millis(200));
        self.is_foreground()
    }

    /// Activates a keyboard layout or input method for the app's window thread, as the language
    /// bar does.
    /// Asks the window's thread to activate a layout (`WM_INPUTLANGCHANGEREQUEST`).
    fn request_layout(&mut self, klid: &str) -> Result<HKL, String> {
        // SAFETY: loads (or finds) a layout by KLID; the string outlives the call.
        let layout = unsafe { LoadKeyboardLayoutW(&HSTRING::from(klid), KLF_NOTELLSHELL) }
            .map_err(|error| format!("LoadKeyboardLayout {klid}: {error}"))?;
        // SAFETY: posts the standard request to the window; its default window procedure
        // activates the layout for the window's thread.
        unsafe {
            PostMessageW(
                Some(self.hwnd),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(layout.0 as isize),
            )
        }
        .map_err(|error| format!("WM_INPUTLANGCHANGEREQUEST: {error}"))?;
        Ok(layout)
    }

    fn set_layout(&mut self, klid: &str, ready_klid: &str) -> Result<Value, String> {
        if ready_klid.eq_ignore_ascii_case(klid) {
            return Ok(json!({"klid": klid, "switched": "already active"}));
        }
        let layout = self.request_layout(klid)?;
        let changed = self.wait_for(Duration::from_secs(5), |event| {
            event["kind"] == "layout"
                && event["klid"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(klid))
        });
        if changed.is_none() {
            return Err(format!("the app's thread did not switch to {klid}"));
        }
        Ok(json!({"klid": klid, "hkl": format!("{:08X}", layout.0 as usize), "switched": true}))
    }

    /// Opens the input method and sets its conversion mode, then reads both back.
    fn set_ime(&mut self, conversion: u32) -> Value {
        // SAFETY: returns the default IME window of the app's window thread.
        let ime = unsafe { ImmGetDefaultIMEWnd(self.hwnd) };
        let control = |command: u32, value: isize| -> Option<usize> {
            let mut result = 0usize;
            // SAFETY: a documented IME control message with a timeout; the result slot is
            // owned here.
            let sent = unsafe {
                SendMessageTimeoutW(
                    ime,
                    WM_IME_CONTROL,
                    WPARAM(command as usize),
                    LPARAM(value),
                    SMTO_ABORTIFHUNG,
                    1000,
                    Some(&raw mut result),
                )
            };
            (sent.0 != 0).then_some(result)
        };
        let set_open = control(IMC_SETOPENSTATUS, 1);
        let set_mode = control(IMC_SETCONVERSIONMODE, conversion as isize);
        sleep(Duration::from_millis(300));
        let open = control(IMC_GETOPENSTATUS, 0);
        let mode = control(IMC_GETCONVERSIONMODE, 0);
        json!({
            "ime_window": format!("0x{:X}", ime.0 as usize),
            "set_open": set_open,
            "set_mode": set_mode,
            "open": open,
            "conversion": mode.map(|mode| format!("0x{mode:X}")),
        })
    }

    /// The caret rectangle in screen pixels, from the last `bounds_for_range` answer in `area`.
    fn caret_on_screen(&self, events: &[Value], area: Area) -> Option<[f64; 4]> {
        let bounds =
            ime_ops(events, area, "bounds_for_range").last().map(|event| &event["bounds"])?;
        let [x, y, w, h] = [0, 1, 2, 3].map(|index| bounds[index].as_f64().unwrap_or(0.0));
        let (left, top) = screen::client_origin(self.hwnd);
        let s = self.scale;
        Some([
            f64::from(left) + x * s,
            f64::from(top) + y * s,
            f64::from(left) + (x + w) * s,
            f64::from(top) + (y + h) * s,
        ])
    }

    fn evidence(&self, extra: Value) -> Value {
        json!({
            "log": self.log.file_name().map(|name| name.to_string_lossy().into_owned()),
            "screenshots": self.shots,
            "notes": self.notes,
            "data": extra,
        })
    }
}

/// Candidate windows near the caret: a new visible window that is not the app's, whose top-left
/// corner is within 250 px horizontally and from 60 px above to 150 px below the caret.
fn candidates_near(caret: Option<[f64; 4]>, windows: &[TopWindow], app: HWND) -> Value {
    let mut found = Vec::new();
    let mut near = false;
    for window in windows.iter().filter(|window| window.hwnd != app.0 as isize) {
        let (dx, dy) = match caret {
            Some(caret) => {
                (f64::from(window.rect[0]) - caret[0], f64::from(window.rect[1]) - caret[3])
            }
            None => (f64::NAN, f64::NAN),
        };
        let close = dx.abs() <= 250.0 && (-60.0..=150.0).contains(&dy);
        near |= close;
        let mut entry = window.json();
        entry["dx_from_caret"] = json!(dx);
        entry["dy_below_caret"] = json!(dy);
        entry["near_caret"] = json!(close);
        found.push(entry);
    }
    json!({"caret": caret, "near": near, "windows": found})
}

// ---------------------------------------------------------------------------------------------
// The driver

struct Driver {
    out: PathBuf,
    exe: PathBuf,
    uia: Option<Uia>,
}

impl Driver {
    fn launch(&self, name: &str, area: Area, klid: &str) -> Result<Session, String> {
        self.launch_with(name, area, klid, &[])
    }

    fn launch_with(
        &self,
        name: &str,
        area: Area,
        klid: &str,
        app_args: &[&str],
    ) -> Result<Session, String> {
        let log = self.out.join(format!("{name}-log.json"));
        let _ = fs::remove_file(&log);
        let child = Command::new(&self.exe)
            .arg("app")
            .arg("--log")
            .arg(&log)
            .args(["--focus", area.as_str(), "--exit-after", "180"])
            .args(app_args)
            .spawn()
            .map_err(|error| format!("cannot start the app: {error}"))?;
        let pid = child.id();
        let mut session = Session {
            name: name.to_owned(),
            child,
            hwnd: HWND::default(),
            log,
            out: self.out.clone(),
            scale: 1.0,
            shots: Vec::new(),
            notes: Vec::new(),
        };
        let ready = session
            .wait_for(Duration::from_secs(40), |event| event["kind"] == "ready")
            .ok_or("the app did not report ready")?;
        session.scale = ready["scale"].as_f64().unwrap_or(1.0);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let window = screen::top_level_windows()
                .into_iter()
                .find(|window| window.pid == pid && window.visible && window.title == "Spike I");
            if let Some(window) = window {
                session.hwnd = HWND(window.hwnd as *mut core::ffi::c_void);
                break;
            }
            if Instant::now() >= deadline {
                return Err("the app's window did not appear".into());
            }
            sleep(Duration::from_millis(100));
        }
        if !session.bring_to_front() {
            return Err("the app's window could not be brought to the foreground".into());
        }
        let ready_klid = ready["klid"].as_str().unwrap_or("").to_owned();
        let layout = session.set_layout(klid, &ready_klid)?;
        session.notes.push(format!("layout {layout}"));
        session.settle();
        Ok(session)
    }

    fn environment(&self) -> Value {
        // SAFETY: the first call returns the count, the second fills a buffer of that size.
        let layouts = unsafe {
            let count = GetKeyboardLayoutList(None);
            let mut list = vec![HKL::default(); usize::try_from(count).unwrap_or(0)];
            let filled = GetKeyboardLayoutList(Some(list.as_mut_slice()));
            list.truncate(usize::try_from(filled).unwrap_or(0));
            list.iter().map(|layout| format!("{:08X}", layout.0 as usize)).collect::<Vec<_>>()
        };
        let windows_version = Command::new("cmd")
            .args(["/c", "ver"])
            .output()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default();
        json!({
            "user": std::env::var("USERNAME").unwrap_or_default(),
            "computer": std::env::var("COMPUTERNAME").unwrap_or_default(),
            "windows": windows_version,
            "driver_layouts": layouts,
            "uia": self.uia.is_some(),
        })
    }
}

type CaseFn = fn(&Driver) -> Result<Outcome, String>;

fn named(name: &'static str, run: CaseFn) -> (&'static str, CaseFn) {
    (name, run)
}

fn cases() -> Vec<(&'static str, CaseFn)> {
    vec![
        named("a11y-editor", case_a11y_editor),
        named("a11y-live-region", case_a11y_live_region),
        named("keys-us-live", case_keys_us),
        named("dead-altgr-de-live", |d: &Driver| case_layout(d, &GERMAN_CASE, Area::Live)),
        named("dead-altgr-de-editor", |d: &Driver| case_layout(d, &GERMAN_CASE, Area::Editor)),
        named("altgr-pl-live", |d: &Driver| case_layout(d, &POLISH_CASE, Area::Live)),
        named("altgr-pl-editor", |d: &Driver| case_layout(d, &POLISH_CASE, Area::Editor)),
        named("dead-altgr-sv-live", |d: &Driver| case_layout(d, &SWEDISH_CASE, Area::Live)),
        named("dead-altgr-sv-editor", |d: &Driver| case_layout(d, &SWEDISH_CASE, Area::Editor)),
        named("ime-ja-editor", |d: &Driver| case_ime(d, &JAPANESE_CASE, Area::Editor, false)),
        named("ime-ja-live", |d: &Driver| case_ime(d, &JAPANESE_CASE, Area::Live, false)),
        named("ime-ja-escape-editor", |d: &Driver| case_ime(d, &JAPANESE_CASE, Area::Editor, true)),
        named("ime-ja-escape-live", |d: &Driver| case_ime(d, &JAPANESE_CASE, Area::Live, true)),
        named("ime-zh-editor", |d: &Driver| case_ime(d, &CHINESE_CASE, Area::Editor, false)),
        named("ime-zh-live", |d: &Driver| case_ime(d, &CHINESE_CASE, Area::Live, false)),
        named("ime-zh-escape-editor", |d: &Driver| case_ime(d, &CHINESE_CASE, Area::Editor, true)),
        named("ime-ko-editor", |d: &Driver| case_ime(d, &KOREAN_CASE, Area::Editor, false)),
        named("ime-ko-live", |d: &Driver| case_ime(d, &KOREAN_CASE, Area::Live, false)),
        named("ime-ko-escape-editor", |d: &Driver| case_ime(d, &KOREAN_CASE, Area::Editor, true)),
        named("ime-ja-reconvert-editor", case_reconvert),
        named("emoji-panel-editor", case_emoji_panel),
        named("emoji-panel-editor-caret", case_emoji_panel_caret),
        named("emoji-panel-editor-uia", case_emoji_panel_uia),
        named("voice-typing-editor", case_voice_typing),
        named("ref-notepad-ime-ja-escape", case_ref_ja_escape),
        named("ref-notepad-ime-ko-escape", case_ref_ko_escape),
        named("ref-notepad-emoji", case_ref_emoji),
        named("ref-notepad-reconvert", case_ref_reconvert),
    ]
}

pub(crate) fn run(args: DriveArgs) -> Result<(), String> {
    fs::create_dir_all(&args.out).map_err(|error| format!("{}: {error}", args.out.display()))?;
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let uia = match Uia::new() {
        Ok(uia) => Some(uia),
        Err(error) => {
            println!("UIA unavailable: {error}");
            None
        }
    };
    let driver = Driver { out: args.out.clone(), exe, uia };
    let environment = driver.environment();
    println!("ENV {environment}");
    let mut results = Vec::new();
    let mut summary = Vec::new();
    for (name, case) in cases() {
        if !args.only.is_empty()
            && !args.only.iter().any(|prefix| name.starts_with(prefix.as_str()))
        {
            continue;
        }
        println!("--- {name}");
        let started = Instant::now();
        let outcome = case(&driver).unwrap_or_else(|error| {
            let mut checks = Checks::default();
            checks.check("case ran", false, json!(error));
            Outcome { case: name.to_owned(), checks, evidence: Value::Null }
        });
        outcome.print();
        println!("  ({:.1} s)", started.elapsed().as_secs_f64());
        summary.push(format!("{name}: {}", outcome.checks.verdict()));
        results.push(outcome.json());
        let report = json!({"environment": environment, "results": results});
        let text = serde_json::to_string_pretty(&report).unwrap_or_default();
        fs::write(args.out.join("results.json"), text).map_err(|error| error.to_string())?;
    }
    println!("SPIKE-I SUMMARY");
    for line in &summary {
        println!("  {line}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Cases: accessibility

fn case_a11y_editor(driver: &Driver) -> Result<Outcome, String> {
    let uia = driver.uia.as_ref().ok_or("UI Automation is unavailable")?;
    let mut session = driver.launch("a11y-editor", Area::Editor, US)?;
    session.type_strokes(&letters("hello world"));
    for _ in 0..5 {
        session.chord(&[LSHIFT], LEFT);
    }
    session.settle();
    // The first UI Automation request activates GPUI's tree; it is built on the next frame.
    let _ = uia.root(session.hwnd);
    sleep(Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(8);
    let editor = loop {
        if let Some(editor) = uia.find(session.hwnd, "editor") {
            break Some(editor);
        }
        if Instant::now() >= deadline {
            break None;
        }
        sleep(Duration::from_millis(250));
    };
    let tree = uia.dump(session.hwnd).unwrap_or_default();
    let tree_file = "a11y-editor-tree.json";
    let _ = fs::write(
        driver.out.join(tree_file),
        serde_json::to_string_pretty(&tree).unwrap_or_default(),
    );
    let mut checks = Checks::default();
    checks.check(
        "window is the tree root",
        tree.first()
            .is_some_and(|root| root["name"].as_str().is_some_and(|n| n.contains("Spike I"))),
        tree.first().cloned().unwrap_or(Value::Null),
    );
    let Some(editor) = editor else {
        checks.check("editor element found (AutomationId editor)", false, json!(tree));
        return Ok(Outcome {
            case: "a11y-editor".into(),
            checks,
            evidence: session.evidence(json!({})),
        });
    };
    let described = uia::describe(&editor);
    let selected = uia.text_state(&editor);
    session.tap(END);
    session.settle();
    sleep(Duration::from_millis(500));
    let caret = uia.text_state(&editor);
    checks.check("control type Edit", described["control_type"] == 50004, described.clone());
    checks.check(
        "name is the label",
        described["name"] == "Input editor",
        described["name"].clone(),
    );
    checks.check("has keyboard focus", described["focused"] == true, described["focused"].clone());
    checks.check(
        "Value pattern: text",
        selected["value"] == "hello world",
        selected["value"].clone(),
    );
    checks.check("Text pattern available", selected["text_pattern"] == true, selected.clone());
    checks.check(
        "Text pattern: document text",
        selected["document"] == "hello world",
        selected["document"].clone(),
    );
    let selection = &selected["selections"][0];
    checks.check(
        "Text pattern: selection 6..11 \"world\"",
        selection["start"] == 6 && selection["end"] == 11 && selection["text"] == "world",
        selected["selections"].clone(),
    );
    let caret_range = &caret["selections"][0];
    checks.check(
        "Text pattern: caret at 11 after End",
        caret_range["start"] == 11 && caret_range["end"] == 11,
        caret["selections"].clone(),
    );
    let announcer = tree.iter().find(|node| node["automation_id"] == "announcement");
    checks.check(
        "live region node is Polite",
        announcer.is_some_and(|node| node["live_setting"] == 1),
        announcer.cloned().unwrap_or(Value::Null),
    );
    checks.info("tree size", json!({"nodes": tree.len(), "file": tree_file}));
    let evidence = session.evidence(json!({"editor": described}));
    Ok(Outcome { case: "a11y-editor".into(), checks, evidence })
}

fn case_a11y_live_region(driver: &Driver) -> Result<Outcome, String> {
    let uia = driver.uia.as_ref().ok_or("UI Automation is unavailable")?;
    let mut session = driver.launch("a11y-live-region", Area::Live, US)?;
    let watch = uia.watch_live_regions(session.hwnd)?;
    sleep(Duration::from_millis(1500));
    let start = session.count();
    let typing_start = watch.elapsed_ms();
    let typed = "abcdefghijklmnopqrstuvwxyzabcd";
    session.type_strokes(&letters(typed));
    let typing_end = watch.elapsed_ms();
    sleep(Duration::from_millis(3000));
    session.settle();
    let events = session.since(start);
    let announcements: Vec<&Value> = of_kind(&events, "announce").collect();
    let gaps: Vec<f64> =
        announcements.windows(2).map(|pair| time(pair[1]) - time(pair[0])).collect();
    let received: Vec<Value> = watch
        .events()
        .into_iter()
        .filter(|event| event["t_ms"].as_f64().unwrap_or(0.0) >= typing_start)
        .collect();
    let mut checks = Checks::default();
    let interval = 1000.0;
    let span = typing_end - typing_start;
    let allowed = (span / interval).ceil() + 1.0;
    checks.check(
        "app announcements rate-limited (gap >= 0.95 s, count <= span/interval + 1)",
        gaps.iter().all(|gap| *gap >= interval * 0.95) && announcements.len() as f64 <= allowed,
        json!({"announcements": announcements.len(), "gaps_ms": gaps, "typing_ms": span, "allowed": allowed}),
    );
    checks.check(
        "UIA LiveRegionChanged received",
        !received.is_empty(),
        json!({"received": received.len()}),
    );
    checks.check(
        "no more UIA events than announcements",
        received.len() <= announcements.len(),
        json!({"uia": received.len(), "app": announcements.len()}),
    );
    checks.check(
        "events come from a Polite region",
        !received.is_empty() && received.iter().all(|event| event["live_setting"] == 1),
        json!(received),
    );
    checks.check(
        "last announcement ends with the last output",
        received
            .last()
            .is_some_and(|event| event["name"].as_str().is_some_and(|name| name.ends_with("abcd"))),
        received.last().cloned().unwrap_or(Value::Null),
    );
    drop(watch);
    let evidence = session.evidence(json!({
        "app_announcements": announcements.iter().map(|event| json!({"t": event["t"], "text": event["text"]})).collect::<Vec<_>>(),
        "uia_events": received,
    }));
    Ok(Outcome { case: "a11y-live-region".into(), checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Cases: key location and modifier side

fn case_keys_us(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("keys-us-live", Area::Live, US)?;
    let start = session.count();
    let a = sc(0x1E);
    for modifier in [LSHIFT, RSHIFT, LCTRL, RCTRL, LALT, RALT] {
        session.chord(&[modifier], a);
    }
    session.chord(&[LWIN], F13);
    session.chord(&[RWIN], F13);
    session.tap(ENTER);
    session.tap(KP_ENTER);
    session.tap(KP_1);
    session.tap(NUM_LOCK);
    session.settle();
    session.tap(KP_1);
    session.tap(KP_ADD);
    session.tap(NUM_LOCK);
    for code in 0x7Cu16..=0x87 {
        session.tap(vk(code));
    }
    session.tap(PAUSE);
    session.tap(SCROLL_LOCK);
    session.tap(SCROLL_LOCK);
    session.settle();
    let events = session.since(start);
    let presses = presses(&events);
    let mut checks = Checks::default();
    let expected = [
        expect("Char(a)", Some("A")).with(&["ShiftLeft"], &["ShiftRight"]).at("0x04"),
        expect("Char(a)", Some("A")).with(&["ShiftRight"], &["ShiftLeft"]).at("0x04"),
        expect("Char(a)", Some("")).with(&["CtrlLeft"], &["CtrlRight", "AltGr"]),
        expect("Char(a)", Some("")).with(&["CtrlRight"], &["CtrlLeft", "AltGr"]),
        expect("Char(a)", None).with(&["AltLeft"], &["AltRight", "AltGr"]),
        expect("Char(a)", None).with(&["AltRight"], &["AltLeft", "AltGr"]),
        expect("F13", Some("")).with(&["SuperLeft"], &["SuperRight"]).at("0x68"),
        expect("F13", Some("")).with(&["SuperRight"], &["SuperLeft"]).at("0x68"),
        expect("Named(Enter)", Some("")).at("0x28"),
        expect("Named(KeypadEnter)", Some("")).at("0x58"),
    ];
    check_presses(&mut checks, &presses[..presses.len().min(expected.len())], &expected);
    let keypad: Vec<Value> = presses
        .iter()
        .filter(|event| event["event"]["physical"] == "0x59")
        .map(|event| press_summary(event))
        .collect();
    checks.check(
        "keypad 1 with Num Lock on: Keypad1, text 1",
        presses.iter().any(|event| {
            event["event"]["key"] == "Named(Keypad1)"
                && event["event"]["text"] == "1"
                && has_mod(event, "NumLock")
        }),
        json!(keypad),
    );
    checks.check(
        "keypad 1 with Num Lock off: KeypadEnd, no text",
        presses.iter().any(|event| {
            event["event"]["key"] == "Named(KeypadEnd)"
                && event["event"]["text"] == ""
                && !has_mod(event, "NumLock")
        }),
        json!(keypad),
    );
    checks.check(
        "keypad +: KeypadAdd",
        presses.iter().any(|event| {
            event["event"]["key"] == "Named(KeypadAdd)" && event["event"]["physical"] == "0x57"
        }),
        json!(
            presses
                .iter()
                .filter(|e| e["event"]["physical"] == "0x57")
                .map(|e| press_summary(e))
                .collect::<Vec<_>>()
        ),
    );
    for number in 13u16..=24 {
        let name = format!("F{number}");
        let usage = format!("0x{:02X}", 0x68 + number - 13);
        let found: Vec<Value> = presses
            .iter()
            .filter(|event| event["event"]["key"] == name.as_str())
            .map(|event| press_summary(event))
            .collect();
        checks.check(
            format!("{name} delivered as Function({number})"),
            found.iter().any(|event| event["physical"] == usage.as_str()),
            json!({"expected_physical": usage, "got": found}),
        );
    }
    for (name, code) in [("Pause", "0x13"), ("Scroll Lock", "0x91"), ("Num Lock", "0x90")] {
        let native = of_kind(&events, "native_key").any(|e| e["vk"] == code && e["up"] == false);
        let gpui = of_kind(&events, "gpui_key_down").any(|e| e["native"]["vk"] == code);
        checks.info(
            format!("{name}: GPUI key-down delivered"),
            json!({"native_key_down_seen": native, "gpui_key_down": gpui}),
        );
    }
    let compared: Vec<&Value> =
        of_kind(&events, "gpui_key_down").filter(|event| !event["patched"].is_null()).collect();
    let disagreements: Vec<Value> = compared
        .iter()
        .filter(|event| {
            ["vk", "scan", "ext"].iter().any(|field| event["patched"][field] != event["hooked"][field])
        })
        .map(|event| json!({"key": event["key"], "hooked": event["hooked"], "patched": event["patched"]}))
        .collect();
    if compared.is_empty() {
        checks.info("patched gpui_windows key message", json!("not active in this build"));
    } else {
        checks.check(
            "patched gpui_windows key message equals the hook's",
            disagreements.is_empty(),
            json!({"compared": compared.len(), "disagreements": disagreements}),
        );
    }
    check_releases(&mut checks, &events);
    let modifier_changes: Vec<Value> =
        of_kind(&events, "modifiers_changed").map(|event| event["sides"].clone()).collect();
    checks.info("modifier-only changes (sides from GetKeyState)", json!(modifier_changes));
    let gpui_view: Vec<Value> = of_kind(&events, "gpui_key_down")
        .map(|event| json!({"key": event["key"], "gpui": event["gpui_modifiers"], "native": event["native"]}))
        .collect();
    let evidence = session.evidence(json!({"gpui_key_downs": gpui_view}));
    Ok(Outcome { case: "keys-us-live".into(), checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Cases: dead keys and AltGr

struct LayoutCase {
    name: &'static str,
    klid: &'static str,
    /// (modifiers held, key) in order.
    steps: &'static [(&'static [Stroke], Stroke)],
    live: &'static [Expect],
    /// What the editor must contain after the steps (a prefix: the last chord of a case may
    /// type something on top).
    editor: &'static str,
}

const GERMAN_CASE: LayoutCase = LayoutCase {
    name: "dead-altgr-de",
    klid: GERMAN,
    steps: &[
        (&[], sc(0x29)),
        (&[], sc(0x12)),
        (&[], sc(0x0D)),
        (&[], sc(0x1E)),
        (&[RALT], sc(0x10)),
        (&[RALT], sc(0x12)),
        (&[LCTRL, LALT], sc(0x10)),
    ],
    live: &[
        expect("Char(^)", Some("")),
        expect("Char(e)", Some("ê")),
        expect("Char(´)", Some("")),
        expect("Char(a)", Some("á")),
        expect("Char(q)", Some("@")).with(&["AltGr"], &["CtrlLeft", "AltRight", "AltLeft"]),
        expect("Char(e)", Some("€")).with(&["AltGr"], &["CtrlLeft", "AltRight", "AltLeft"]),
        expect("Char(q)", None).with(&["CtrlLeft", "AltLeft"], &["AltGr"]),
    ],
    editor: "êá@€",
};

const POLISH_CASE: LayoutCase = LayoutCase {
    name: "altgr-pl",
    klid: POLISH_PROGRAMMERS,
    steps: &[(&[RALT], sc(0x1E)), (&[RALT], sc(0x26)), (&[LSHIFT, RALT], sc(0x1E))],
    live: &[
        expect("Char(a)", Some("ą")).with(&["AltGr"], &["CtrlLeft", "AltRight"]),
        expect("Char(l)", Some("ł")).with(&["AltGr"], &["CtrlLeft", "AltRight"]),
        expect("Char(a)", Some("Ą")).with(&["AltGr", "ShiftLeft"], &["CtrlLeft", "AltRight"]),
    ],
    editor: "ąłĄ",
};

const SWEDISH_CASE: LayoutCase = LayoutCase {
    name: "dead-altgr-sv",
    klid: SWEDISH,
    steps: &[(&[], sc(0x1B)), (&[], sc(0x16)), (&[RALT], sc(0x03))],
    live: &[
        expect("Char(¨)", Some("")),
        expect("Char(u)", Some("ü")),
        expect("Char(2)", Some("@")).with(&["AltGr"], &["CtrlLeft", "AltRight"]),
    ],
    editor: "ü@",
};

fn case_layout(driver: &Driver, case: &LayoutCase, area: Area) -> Result<Outcome, String> {
    let name = format!("{}-{}", case.name, area.as_str());
    let mut session = driver.launch(&name, area, case.klid)?;
    let start = session.count();
    for (modifiers, key) in case.steps {
        session.chord(modifiers, *key);
    }
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    match area {
        Area::Live => {
            let presses = presses(&events);
            check_presses(&mut checks, &presses, case.live);
            check_releases(&mut checks, &events);
            let texts: Vec<&Value> = of_kind(&events, "text_event").collect();
            checks.check("no text without a key", texts.is_empty(), json!(texts));
        }
        Area::Editor => {
            let content = editor_content(&events).unwrap_or_default();
            checks.check(
                format!("editor text starts with {:?}", case.editor),
                content.starts_with(case.editor),
                json!(content),
            );
        }
    }
    let gpui_view: Vec<Value> = of_kind(&events, "gpui_key_down")
        .map(|event| {
            json!({
                "key": event["key"],
                "key_char": event["key_char"],
                "gpui": event["gpui_modifiers"],
                "prefer_character_input": event["prefer_character_input"],
                "sides": event["sides"],
            })
        })
        .collect();
    checks.info("GPUI's view of the keys (G7: AltGr as control+alt)", json!(gpui_view));
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: name, checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Cases: input methods

struct ImeCase {
    name: &'static str,
    klid: &'static str,
    conversion: u32,
    typing: &'static str,
    /// The key that converts the composition, if the input method needs one before the commit.
    convert: Option<Stroke>,
    commit: Stroke,
    /// Text the composition must show before conversion (empty: any).
    composing: &'static str,
    /// Text the composition must show after conversion.
    converted: Option<&'static str>,
    committed: &'static str,
    /// Whether the input method shows a candidate window for this input.
    candidates: bool,
    /// The input method commits the composition on Escape (the Korean IME does, in every
    /// application: compare the Notepad reference case); the others cancel it.
    escape_commits: bool,
}

const JAPANESE_CASE: ImeCase = ImeCase {
    name: "ime-ja",
    klid: JAPANESE,
    conversion: JAPANESE_HIRAGANA,
    typing: "nihon",
    convert: Some(SPACE),
    commit: ENTER,
    composing: "にほ",
    converted: Some("日本"),
    committed: "日本",
    candidates: true,
    escape_commits: false,
};

const CHINESE_CASE: ImeCase = ImeCase {
    name: "ime-zh",
    klid: CHINESE_SIMPLIFIED,
    conversion: NATIVE,
    typing: "zhongguo",
    convert: None,
    commit: SPACE,
    composing: "",
    converted: None,
    committed: "中国",
    candidates: true,
    escape_commits: false,
};

const KOREAN_CASE: ImeCase = ImeCase {
    name: "ime-ko",
    klid: KOREAN,
    conversion: NATIVE,
    typing: "gks",
    convert: None,
    commit: ENTER,
    composing: "한",
    converted: None,
    committed: "한",
    candidates: false,
    escape_commits: true,
};

fn case_ime(driver: &Driver, case: &ImeCase, area: Area, escape: bool) -> Result<Outcome, String> {
    let name = format!("{}{}-{}", case.name, if escape { "-escape" } else { "" }, area.as_str());
    let mut session = driver.launch(&name, area, case.klid)?;
    let ime = session.set_ime(case.conversion);
    session.settle();
    let start = session.count();
    let before = screen::top_level_windows();
    session.type_strokes(&letters(case.typing));
    session.settle();
    sleep(Duration::from_millis(400));
    session.screenshot("composing");
    let composing_windows = screen::new_or_moved(&before, &screen::top_level_windows());
    let mut converted_windows = Vec::new();
    if !escape && let Some(convert) = case.convert {
        session.tap(convert);
        session.settle();
        sleep(Duration::from_millis(600));
        session.screenshot("converted");
        converted_windows = screen::new_or_moved(&before, &screen::top_level_windows());
    }
    let composing_events = session.since(start);
    let caret = session.caret_on_screen(&composing_events, area);
    session.tap(if escape { ESCAPE } else { case.commit });
    session.settle();
    sleep(Duration::from_millis(300));
    // The Japanese IME's first Escape closes its prediction list and keeps the composition (as
    // in Notepad, see the reference case); a second Escape cancels it.
    let mut escapes = u32::from(escape);
    if escape && !case.escape_commits {
        let events = session.since(start);
        if composition_text(&events, area).is_some_and(|text| !text.is_empty()) {
            session.screenshot("after-first-escape");
            session.tap(ESCAPE);
            session.settle();
            sleep(Duration::from_millis(300));
            escapes += 1;
        }
    }
    session.screenshot("after");
    let events = session.since(start);

    let mut checks = Checks::default();
    checks.check("input method open", ime["open"] == 1, ime.clone());
    let marks: Vec<&Value> = ime_ops(&events, area, "mark");
    let mark_texts: Vec<&str> = marks.iter().filter_map(|event| event["text"].as_str()).collect();
    checks.check(
        format!("composition shown as marked text (contains {:?})", case.composing),
        mark_texts.iter().any(|text| !text.is_empty() && text.contains(case.composing)),
        json!(mark_texts),
    );
    if !escape && let Some(converted) = case.converted {
        checks.check(
            format!("conversion shown as marked text ({converted})"),
            mark_texts.iter().any(|text| text.contains(converted)),
            json!(mark_texts),
        );
    }
    let commits: Vec<&str> = ime_ops(&events, area, "replace")
        .iter()
        .filter_map(|event| event["text"].as_str())
        .filter(|text| !text.is_empty())
        .collect();
    let texts: Vec<&str> =
        of_kind(&events, "text_event").filter_map(|event| event["text"].as_str()).collect();
    if escape && case.escape_commits {
        checks.check(
            format!("Escape commits {:?} once (the input method's own behaviour)", case.committed),
            commits == [case.committed],
            json!(commits),
        );
    } else if escape {
        checks.info("Escape presses until the composition ended", json!(escapes));
        checks.check("nothing committed", commits.is_empty(), json!(commits));
        checks.check(
            "composition cleared (at most two Escapes)",
            composition_text(&events, area).is_some_and(str::is_empty),
            json!(composition_text(&events, area)),
        );
        match area {
            Area::Editor => {
                let content = editor_content(&events).unwrap_or_default();
                checks.check("editor empty", content.is_empty(), json!(content));
            }
            Area::Live => checks.check("no text sent", texts.is_empty(), json!(texts)),
        }
    } else {
        checks.check(
            format!("committed exactly {:?}, once", case.committed),
            commits == [case.committed],
            json!(commits),
        );
        match area {
            Area::Editor => {
                let content = editor_content(&events).unwrap_or_default();
                checks.check(
                    format!("editor text is {:?}", case.committed),
                    content == case.committed,
                    json!(content),
                );
            }
            Area::Live => checks.check(
                format!("one text input {:?}", case.committed),
                texts == [case.committed],
                json!(texts),
            ),
        }
    }
    // No key of the composition reaches the key path: nothing between the first marked text
    // and the end of the composition (commit or clear).
    let first_mark = marks.first().map(|event| time(event));
    let end = ime_ops(&events, area, "replace")
        .last()
        .map(|event| time(event))
        .into_iter()
        .chain(marks.last().map(|event| time(event)))
        .fold(0.0_f64, f64::max);
    let inside =
        |event: &&Value| first_mark.is_some_and(|first| time(event) > first && time(event) < end);
    let leaked_downs: Vec<Value> = of_kind(&events, "gpui_key_down")
        .filter(|event| event["area"] == area.as_str())
        .filter(inside)
        .map(|event| json!({"key": event["key"], "native": event["native"]}))
        .collect();
    checks.check(
        "no GPUI key-down during the composition",
        leaked_downs.is_empty(),
        json!(leaked_downs),
    );
    if area == Area::Live {
        let leaked_events: Vec<Value> =
            of_kind(&events, "key_event").filter(inside).map(press_summary).collect();
        checks.check(
            "no live-cell key event during the composition",
            leaked_events.is_empty(),
            json!(leaked_events),
        );
        let orphans: Vec<Value> = of_kind(&events, "orphan_release")
            .map(|event| json!({"key": event["key"], "native": event["native"]}))
            .collect();
        checks.info("releases of keys the input method consumed (dropped)", json!(orphans));
        let order: Vec<Value> = events
            .iter()
            .filter(|event| event["kind"] == "text_event" || event["kind"] == "key_event")
            .map(|event| {
                if event["kind"] == "text_event" {
                    json!({"text": event["text"]})
                } else {
                    press_summary(event)
                }
            })
            .collect();
        checks.info("what the live cell sent, in order", json!(order));
    }
    if case.candidates && !escape {
        let windows =
            if converted_windows.is_empty() { &composing_windows } else { &converted_windows };
        let placement = candidates_near(caret, windows, session.hwnd);
        checks.check("candidate window placed at the caret", placement["near"] == true, placement);
    } else {
        checks.info(
            "windows that appeared while composing",
            json!(composing_windows.iter().map(TopWindow::json).collect::<Vec<_>>()),
        );
    }
    let bounds_queries = ime_ops(&events, area, "bounds_for_range").len();
    checks.info("bounds_for_range calls", json!(bounds_queries));
    let evidence = session.evidence(json!({"ime_state": ime, "caret_screen": caret}));
    Ok(Outcome { case: name, checks, evidence })
}

fn case_reconvert(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("ime-ja-reconvert-editor", Area::Editor, JAPANESE)?;
    let ime = session.set_ime(JAPANESE_HIRAGANA);
    session.type_strokes(&letters("nihon"));
    session.tap(SPACE);
    session.tap(ENTER);
    session.settle();
    let committed = editor_content(&session.events()).unwrap_or_default();
    let start = session.count();
    session.chord(&[LSHIFT], HOME);
    session.settle();
    let before = screen::top_level_windows();
    session.tap(CONVERT);
    session.settle();
    sleep(Duration::from_millis(700));
    session.screenshot("reconvert");
    let appeared = screen::new_or_moved(&before, &screen::top_level_windows());
    session.tap(ESCAPE);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.check(
        "text committed first",
        committed == "日本",
        json!({"committed": committed, "ime": ime}),
    );
    let marks: Vec<&str> = ime_ops(&events, Area::Editor, "mark")
        .iter()
        .filter_map(|event| event["text"].as_str())
        .collect();
    checks.check(
        "reconversion started (selected text becomes a composition)",
        marks.iter().any(|text| !text.is_empty()),
        json!({"marks": marks, "text_for_range_calls": ime_ops(&events, Area::Editor, "text_for_range").len()}),
    );
    checks.info(
        "windows that appeared",
        json!(appeared.iter().map(TopWindow::json).collect::<Vec<_>>()),
    );
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "ime-ja-reconvert-editor".into(), checks, evidence })
}

fn case_emoji_panel(driver: &Driver) -> Result<Outcome, String> {
    emoji_panel(driver, "emoji-panel-editor", &[], false)
}

/// The app keeps a Win32 system caret at the text caret (GPUI creates none).
fn case_emoji_panel_caret(driver: &Driver) -> Result<Outcome, String> {
    emoji_panel(driver, "emoji-panel-editor-caret", &["--system-caret", "on"], false)
}

/// A UI Automation client has activated GPUI's accessibility tree before Win+. (GPUI builds
/// the tree only once a client asks).
fn case_emoji_panel_uia(driver: &Driver) -> Result<Outcome, String> {
    emoji_panel(driver, "emoji-panel-editor-uia", &[], true)
}

fn emoji_panel(
    driver: &Driver,
    name: &str,
    app_args: &[&str],
    activate_uia: bool,
) -> Result<Outcome, String> {
    let mut session = driver.launch_with(name, Area::Editor, US, app_args)?;
    if activate_uia && let Some(uia) = driver.uia.as_ref() {
        let _ = uia.root(session.hwnd);
        sleep(Duration::from_millis(1500));
        let editor = uia.find(session.hwnd, "editor").map(|editor| uia::describe(&editor));
        session.notes.push(format!("editor before Win+.: {}", json!(editor)));
    }
    let start = session.count();
    let before = screen::top_level_windows();
    session.chord(&[LWIN], PERIOD);
    // The panel's first start on a fresh desktop is slow.
    sleep(Duration::from_millis(6000));
    session.screenshot("open");
    let appeared = screen::new_or_moved(&before, &screen::top_level_windows());
    session.tap(ENTER);
    session.settle();
    sleep(Duration::from_millis(2000));
    session.screenshot("after");
    session.tap(ESCAPE);
    session.settle();
    let events = session.since(start);
    let content = editor_content(&events).unwrap_or_default();
    let mut checks = Checks::default();
    checks.check(
        "an emoji reached the editor",
        content.chars().any(|c| u32::from(c) >= 0x2000),
        json!({"content": content, "replace_calls": ime_ops(&events, Area::Editor, "replace").iter().map(|e| e["text"].clone()).collect::<Vec<_>>()}),
    );
    checks.info(
        "windows that appeared",
        json!(appeared.iter().map(TopWindow::json).collect::<Vec<_>>()),
    );
    let foreground_after = session.is_foreground();
    checks.info("app still in the foreground", json!(foreground_after));
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: name.into(), checks, evidence })
}

fn case_voice_typing(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("voice-typing-editor", Area::Editor, US)?;
    let start = session.count();
    let before = screen::top_level_windows();
    session.chord(&[LWIN], sc(0x23));
    sleep(Duration::from_millis(3000));
    session.screenshot("open");
    let appeared = screen::new_or_moved(&before, &screen::top_level_windows());
    session.tap(ESCAPE);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks { informational: true, ..Checks::default() };
    checks.info(
        "windows that appeared (the EC2 desktop has no microphone)",
        json!(appeared.iter().map(TopWindow::json).collect::<Vec<_>>()),
    );
    checks.info("editor text", json!(editor_content(&events)));
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "voice-typing-editor".into(), checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Reference cases: the same keys in Notepad (the in-box Win32 edit control, which input methods
// reach the same way: IMM32 through Windows' TSF compatibility layer). They tell an input
// method's or the desktop's own behaviour from a GPUI gap.

const NOTEPAD: &str = r"C:\Windows\System32\notepad.exe";

/// Control types of a reference application's text area: Edit (classic) or Document (RichEdit).
const TEXT_AREAS: [i32; 2] = [50004, 50030];

impl Driver {
    fn launch_notepad(&self, name: &str, klid: &str) -> Result<Session, String> {
        let child = Command::new(NOTEPAD)
            .spawn()
            .map_err(|error| format!("cannot start Notepad: {error}"))?;
        let pid = child.id();
        let mut session = Session {
            name: name.to_owned(),
            child,
            hwnd: HWND::default(),
            log: self.out.join(format!("{name}-none.json")),
            out: self.out.clone(),
            scale: 1.0,
            shots: Vec::new(),
            notes: Vec::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let window = screen::top_level_windows()
                .into_iter()
                .find(|window| window.pid == pid && window.visible && !window.title.is_empty());
            if let Some(window) = window {
                session.notes.push(format!("window {}", window.json()));
                session.hwnd = HWND(window.hwnd as *mut core::ffi::c_void);
                break;
            }
            if Instant::now() >= deadline {
                return Err("Notepad's window did not appear".into());
            }
            sleep(Duration::from_millis(100));
        }
        sleep(Duration::from_millis(500));
        if !session.bring_to_front() {
            return Err("Notepad could not be brought to the foreground".into());
        }
        if !klid.eq_ignore_ascii_case(US) {
            session.request_layout(klid)?;
            sleep(Duration::from_millis(1000));
        }
        Ok(session)
    }

    fn notepad_text(&self, session: &Session) -> Value {
        let Some(uia) = self.uia.as_ref() else {
            return json!("UI Automation is unavailable");
        };
        match uia.first_of_type(session.hwnd, &TEXT_AREAS) {
            Some(area) => uia.text_state(&area),
            None => json!("no text area found"),
        }
    }
}

fn reference_outcome(case: &str, driver: &Driver, session: &Session, what: &str) -> Outcome {
    let mut checks = Checks { informational: true, ..Checks::default() };
    checks.info(what, driver.notepad_text(session));
    Outcome { case: case.into(), checks, evidence: session.evidence(json!({})) }
}

fn case_ref_ja_escape(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch_notepad("ref-notepad-ime-ja-escape", JAPANESE)?;
    let ime = session.set_ime(JAPANESE_HIRAGANA);
    session.type_strokes(&letters("nihon"));
    sleep(Duration::from_millis(600));
    session.screenshot("composing");
    session.tap(ESCAPE);
    sleep(Duration::from_millis(600));
    session.screenshot("after-first-escape");
    // If the composition survived the first Escape, Enter commits it.
    session.tap(ENTER);
    sleep(Duration::from_millis(600));
    session.notes.push(format!("ime {ime}"));
    let what =
        "text after n-i-h-o-n, Escape, Enter (にほ… present: one Escape kept the composition)";
    Ok(reference_outcome("ref-notepad-ime-ja-escape", driver, &session, what))
}

fn case_ref_ko_escape(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch_notepad("ref-notepad-ime-ko-escape", KOREAN)?;
    let ime = session.set_ime(NATIVE);
    session.type_strokes(&letters("gks"));
    sleep(Duration::from_millis(600));
    session.tap(ESCAPE);
    sleep(Duration::from_millis(600));
    session.notes.push(format!("ime {ime}"));
    let what = "text after g-k-s, Escape (한 present: Escape commits)";
    Ok(reference_outcome("ref-notepad-ime-ko-escape", driver, &session, what))
}

fn case_ref_emoji(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch_notepad("ref-notepad-emoji", US)?;
    session.chord(&[LWIN], PERIOD);
    sleep(Duration::from_millis(6000));
    session.screenshot("open");
    session.tap(ENTER);
    sleep(Duration::from_millis(2000));
    session.screenshot("after");
    session.tap(ESCAPE);
    sleep(Duration::from_millis(500));
    Ok(reference_outcome("ref-notepad-emoji", driver, &session, "text after Win+., Enter"))
}

fn case_ref_reconvert(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch_notepad("ref-notepad-reconvert", JAPANESE)?;
    let ime = session.set_ime(JAPANESE_HIRAGANA);
    session.type_strokes(&letters("nihon"));
    session.tap(SPACE);
    session.tap(ENTER);
    sleep(Duration::from_millis(500));
    session.chord(&[LSHIFT], HOME);
    session.tap(CONVERT);
    sleep(Duration::from_millis(1000));
    session.screenshot("reconvert");
    session.tap(ESCAPE);
    session.notes.push(format!("ime {ime}"));
    let what = "text after 日本, Shift+Home, Convert (see the screenshot for a candidate list)";
    Ok(reference_outcome("ref-notepad-reconvert", driver, &session, what))
}
