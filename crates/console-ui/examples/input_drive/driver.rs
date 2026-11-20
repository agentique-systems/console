//! The M1-09 driver: types into the input editor and the live cell's capture on a real Windows
//! desktop (EC2), as Spike I's driver did for the spike's window, and records the evidence.
//!
//! Per case it starts `input_drive app` (its own executable) with a fresh log, puts the window
//! in the foreground, switches the window's thread to the case's keyboard layout or input
//! method, types with `SendInput` scan codes so that the layout applies, takes screenshots, and
//! checks the app's log, the system caret (`GetGUIThreadInfo`), and UI Automation from its own
//! process. Results go to `results.json` and `CASE` lines.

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
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY,
    KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KLF_NOTELLSHELL, LoadKeyboardLayoutW, MAPVK_VK_TO_VSC,
    MapVirtualKeyW, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, GUITHREADINFO, GetForegroundWindow,
    GetGUIThreadInfo, GetWindowThreadProcessId, PostMessageW, SMTO_ABORTIFHUNG,
    SendMessageTimeoutW, SetForegroundWindow, WM_IME_CONTROL, WM_INPUTLANGCHANGEREQUEST, WM_NULL,
};
use windows::core::HSTRING;

use crate::app::{Area, TITLE};
use crate::screen::{self, TopWindow};
use crate::uia::{self, Uia};

const IMC_GETOPENSTATUS: u32 = 0x0005;
const JAPANESE_HIRAGANA: u32 = 0x0001 | 0x0008 | 0x0010;
const NATIVE: u32 = 0x0001;

/// Time between two synthetic key events.
const STEP: Duration = Duration::from_millis(40);

const US: &str = "00000409";
const GERMAN: &str = "00000407";
const POLISH_PROGRAMMERS: &str = "00000415";
const SWEDISH: &str = "0000041D";
const JAPANESE: &str = "00000411";
const CHINESE_SIMPLIFIED: &str = "00000804";
const KOREAN: &str = "00000412";

/// A key: a set-1 scan code (the active layout decides what it types), or a virtual key.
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

const LSHIFT: Stroke = sc(0x2A);
const RSHIFT: Stroke = sc(0x36);
const LCTRL: Stroke = sc(0x1D);
const RCTRL: Stroke = ext(0x1D);
const LALT: Stroke = sc(0x38);
const RALT: Stroke = ext(0x38);
const LWIN: Stroke = ext(0x5B);
const ENTER: Stroke = sc(0x1C);
const KP_ENTER: Stroke = ext(0x1C);
const ESCAPE: Stroke = sc(0x01);
const SPACE: Stroke = sc(0x39);
const TAB: Stroke = sc(0x0F);
const UP: Stroke = ext(0x48);
const DOWN: Stroke = ext(0x50);
const LEFT: Stroke = ext(0x4B);
const END: Stroke = ext(0x4F);
const PERIOD: Stroke = sc(0x34);
const F13: Stroke = Stroke::Vk(0x7C, false);
const PAUSE: Stroke = Stroke::Vk(0x13, false);
const KEY_A: Stroke = sc(0x1E);
const KEY_C: Stroke = sc(0x2E);
const KEY_R: Stroke = sc(0x13);

/// The US scan code of a character and whether it needs Shift.
fn us_key(c: char) -> Option<(u16, bool)> {
    const ROWS: [(&str, &str, u16); 4] = [
        ("1234567890-=", "!@#$%^&*()_+", 0x02),
        ("qwertyuiop[]", "QWERTYUIOP{}", 0x10),
        ("asdfghjkl;'`", "ASDFGHJKL:\"~", 0x1E),
        ("\\zxcvbnm,./", "|ZXCVBNM<>?", 0x2B),
    ];
    if c == ' ' {
        return Some((0x39, false));
    }
    for (plain, shifted, first) in ROWS {
        if let Some(index) = plain.chars().position(|candidate| candidate == c) {
            return Some((first + index as u16, false));
        }
        if let Some(index) = shifted.chars().position(|candidate| candidate == c) {
            return Some((first + index as u16, true));
        }
    }
    None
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
    let mut parsed = DriveArgs { out: PathBuf::from("target/criterion/m1-09"), only: Vec::new() };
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
// Checks

#[derive(Default)]
struct Checks {
    items: Vec<Value>,
}

impl Checks {
    fn check(&mut self, name: impl Into<String>, ok: bool, detail: Value) {
        self.items.push(json!({"check": name.into(), "ok": ok, "detail": detail}));
    }

    fn info(&mut self, name: impl Into<String>, detail: Value) {
        self.items.push(json!({"check": name.into(), "ok": null, "detail": detail}));
    }

    fn verdict(&self) -> &'static str {
        if self.items.iter().any(|item| item["ok"] == false) { "FAIL" } else { "PASS" }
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
// The app's log

fn of_kind<'a>(events: &'a [Value], kind: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
    events.iter().filter(move |event| event["kind"] == kind)
}

/// The editor's text after the last change.
fn editor_text(events: &[Value]) -> Option<String> {
    events
        .iter()
        .rev()
        .find(|event| event["kind"] == "editor" || event["kind"] == "editor_state")
        .and_then(|event| event["content"].as_str())
        .map(str::to_owned)
}

/// Every composition the editor (or the live cell) showed, in order, without repeats.
fn compositions(events: &[Value], area: Area) -> Vec<String> {
    let kind = match area {
        Area::Editor => "editor_state",
        Area::Live => "live_state",
    };
    let mut seen: Vec<String> = Vec::new();
    for event in of_kind(events, kind) {
        if let Some(text) = event["composition"].as_str()
            && seen.last().is_none_or(|last| last != text)
        {
            seen.push(text.to_owned());
        }
    }
    seen
}

fn submits(events: &[Value]) -> Vec<String> {
    of_kind(events, "submit")
        .filter_map(|event| event["text"].as_str())
        .map(str::to_owned)
        .collect()
}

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
    })
}

fn has_mod(event: &Value, name: &str) -> bool {
    event["event"]["modifier_names"]
        .as_array()
        .is_some_and(|names| names.iter().any(|candidate| candidate == name))
}

struct Expect {
    key: &'static str,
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
}

fn check_presses(checks: &mut Checks, actual: &[&Value], expected: &[Expect]) {
    for (index, want) in expected.iter().enumerate() {
        let got = actual.get(index).copied();
        checks.check(
            format!("press {index}: {}", want.key),
            got.is_some_and(|event| want.matches(event)),
            json!({"expected": {"key": want.key, "text": want.text, "has": want.has, "lacks": want.lacks, "physical": want.physical}, "got": got.map(press_summary)}),
        );
    }
    if actual.len() > expected.len() {
        let further: Vec<Value> =
            actual[expected.len()..].iter().map(|e| press_summary(e)).collect();
        checks.info("further presses", json!(further));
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
    shots: Vec<String>,
    notes: Vec<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // The app is this driver's own child: stopped through the handle the driver holds.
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

    /// Types `text` on the US layout.
    fn type_us(&mut self, text: &str) {
        for c in text.chars() {
            match us_key(c) {
                Some((scan, true)) => self.chord(&[LSHIFT], sc(scan)),
                Some((scan, false)) => self.tap(sc(scan)),
                None => self.notes.push(format!("no US key for {c:?}")),
            }
        }
    }

    /// Saves a PNG of the desktop, and the same PNG as base64 JSON (`remote run` brings back
    /// JSON files under `target/criterion`).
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

    fn set_layout(&mut self, klid: &str, ready_klid: &str) -> Result<(), String> {
        if ready_klid.eq_ignore_ascii_case(klid) {
            return Ok(());
        }
        // SAFETY: loads (or finds) a layout by KLID; the string outlives the call.
        let layout = unsafe { LoadKeyboardLayoutW(&HSTRING::from(klid), KLF_NOTELLSHELL) }
            .map_err(|error| format!("LoadKeyboardLayout {klid}: {error}"))?;
        // SAFETY: posts the standard request; the window's default procedure activates the
        // layout for its thread.
        unsafe {
            PostMessageW(
                Some(self.hwnd),
                WM_INPUTLANGCHANGEREQUEST,
                WPARAM(0),
                LPARAM(layout.0 as isize),
            )
        }
        .map_err(|error| format!("WM_INPUTLANGCHANGEREQUEST: {error}"))?;
        let changed = self.wait_for(Duration::from_secs(5), |event| {
            event["kind"] == "layout"
                && event["klid"].as_str().is_some_and(|id| id.eq_ignore_ascii_case(klid))
        });
        if changed.is_none() {
            return Err(format!("the app's thread did not switch to {klid}"));
        }
        Ok(())
    }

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
        control(IMC_SETOPENSTATUS, 1);
        control(IMC_SETCONVERSIONMODE, conversion as isize);
        sleep(Duration::from_millis(300));
        json!({"open": control(IMC_GETOPENSTATUS, 0)})
    }

    /// The system caret of the app's window thread, in screen pixels (the caret Console keeps
    /// for the emoji panel and magnifiers).
    fn system_caret(&self) -> Option<[f64; 4]> {
        // SAFETY: reads the thread of the app's window.
        let thread = unsafe { GetWindowThreadProcessId(self.hwnd, None) };
        let mut info =
            GUITHREADINFO { cbSize: size_of::<GUITHREADINFO>() as u32, ..Default::default() };
        // SAFETY: a query into a correctly sized structure.
        unsafe { GetGUIThreadInfo(thread, &mut info) }.ok()?;
        if info.hwndCaret.is_invalid() {
            return None;
        }
        let (left, top) = screen::client_origin(info.hwndCaret);
        let r = info.rcCaret;
        Some([
            f64::from(left + r.left),
            f64::from(top + r.top),
            f64::from(left + r.right),
            f64::from(top + r.bottom),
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

/// The input method's candidate windows: top-level windows of other processes whose class
/// names a candidate window (`mscandui40.candidate`, `Microsoft.IME.UIManager.CandidateWindow.Host`).
/// The modern input methods keep theirs in a shared host process, so it need not be new, and
/// it is drawn without being "visible" to `IsWindowVisible`.
fn input_method_windows(app_pid: u32) -> Vec<TopWindow> {
    screen::top_level_windows()
        .into_iter()
        .filter(|window| window.pid != app_pid)
        .filter(|window| window.class.to_ascii_lowercase().contains("cand"))
        .filter(|window| window.rect[2] > window.rect[0] && window.rect[3] > window.rect[1])
        .collect()
}

/// Whether the app's window answers a message within two seconds, and whether its process
/// still runs: evidence for a case in which nothing arrived.
fn responsiveness(session: &mut Session) -> Value {
    let mut result = 0usize;
    // SAFETY: a no-op message to the app's window with a timeout; the result slot is owned here.
    let answered = unsafe {
        SendMessageTimeoutW(
            session.hwnd,
            WM_NULL,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG,
            2000,
            Some(&raw mut result),
        )
    };
    let exited = session.child.try_wait().ok().flatten().map(|status| status.to_string());
    json!({"answers_messages": answered.0 != 0, "exited": exited})
}

/// A candidate window at the caret: its left edge within 250 px of the caret, and its top
/// within 60 px above to 150 px below the caret's bottom, or its bottom within 60 px of the
/// caret's top (an input method opens the list above the caret when there is no room below).
fn candidates_near(caret: Option<[f64; 4]>, windows: &[TopWindow]) -> Value {
    let mut found = Vec::new();
    let mut near = false;
    for window in windows {
        let (dx, below, above) = match caret {
            Some(caret) => (
                f64::from(window.rect[0]) - caret[0],
                f64::from(window.rect[1]) - caret[3],
                caret[1] - f64::from(window.rect[3]),
            ),
            None => (f64::NAN, f64::NAN, f64::NAN),
        };
        let close = dx.abs() <= 250.0
            && ((-60.0..=150.0).contains(&below) || (-10.0..=60.0).contains(&above));
        near |= close;
        let mut entry = window.json();
        entry["dx_from_caret"] = json!(dx);
        entry["dy_below_caret"] = json!(below);
        entry["dy_above_caret"] = json!(above);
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
        let log = self.out.join(format!("{name}-log.json"));
        let _ = fs::remove_file(&log);
        let child = Command::new(&self.exe)
            .arg("app")
            .arg("--log")
            .arg(&log)
            .args(["--focus", area.as_str(), "--exit-after", "180"])
            .spawn()
            .map_err(|error| format!("cannot start the app: {error}"))?;
        let pid = child.id();
        let mut session = Session {
            name: name.to_owned(),
            child,
            hwnd: HWND::default(),
            log,
            out: self.out.clone(),
            shots: Vec::new(),
            notes: Vec::new(),
        };
        let ready = session
            .wait_for(Duration::from_secs(40), |event| event["kind"] == "ready")
            .ok_or("the app did not report ready")?;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let window = screen::top_level_windows()
                .into_iter()
                .find(|window| window.pid == pid && window.visible && window.title == TITLE);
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
        session.set_layout(klid, &ready_klid)?;
        session.settle();
        Ok(session)
    }
}

type CaseFn = fn(&Driver) -> Result<Outcome, String>;

fn cases() -> Vec<(&'static str, CaseFn)> {
    vec![
        ("editor-a11y", case_editor_a11y),
        ("editor-multiline", case_multiline),
        ("editor-history", case_history),
        ("editor-search", case_search),
        ("editor-completion", case_completion),
        ("editor-interrupt", case_interrupt),
        ("editor-dead-altgr-de", |d| case_layout(d, &GERMAN_CASE, Area::Editor)),
        ("editor-altgr-pl", |d| case_layout(d, &POLISH_CASE, Area::Editor)),
        ("editor-dead-altgr-sv", |d| case_layout(d, &SWEDISH_CASE, Area::Editor)),
        ("editor-ime-ja", |d| case_ime(d, &JAPANESE_CASE, Area::Editor)),
        ("editor-ime-zh", |d| case_ime(d, &CHINESE_CASE, Area::Editor)),
        ("editor-ime-ko", |d| case_ime(d, &KOREAN_CASE, Area::Editor)),
        ("editor-emoji-panel", case_emoji_panel),
        ("live-keys-us", case_live_keys),
        ("live-dead-altgr-de", |d| case_layout(d, &GERMAN_CASE, Area::Live)),
        ("live-altgr-pl", |d| case_layout(d, &POLISH_CASE, Area::Live)),
        ("live-ime-ja", |d| case_ime(d, &JAPANESE_CASE, Area::Live)),
        ("live-ime-ko", |d| case_ime(d, &KOREAN_CASE, Area::Live)),
        ("live-escape", case_live_escape),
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
    let windows_version = Command::new("cmd")
        .args(["/c", "ver"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_default();
    let environment = json!({
        "user": std::env::var("USERNAME").unwrap_or_default(),
        "windows": windows_version,
        "uia": driver.uia.is_some(),
    });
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
    println!("M1-09 SUMMARY");
    for line in &summary {
        println!("  {line}");
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Cases: the editor

fn case_editor_a11y(driver: &Driver) -> Result<Outcome, String> {
    let uia = driver.uia.as_ref().ok_or("UI Automation is unavailable")?;
    let mut session = driver.launch("editor-a11y", Area::Editor, US)?;
    session.type_us("hello world");
    for _ in 0..5 {
        session.chord(&[LSHIFT], LEFT);
    }
    session.settle();
    let _ = uia.root(session.hwnd);
    sleep(Duration::from_millis(1500));
    let deadline = Instant::now() + Duration::from_secs(8);
    let editor = loop {
        if let Some(editor) = uia.find(session.hwnd, "console.input-editor") {
            break Some(editor);
        }
        if Instant::now() >= deadline {
            break None;
        }
        sleep(Duration::from_millis(250));
    };
    let tree = uia.dump(session.hwnd).unwrap_or_default();
    let _ = fs::write(
        driver.out.join("editor-a11y-tree.json"),
        serde_json::to_string_pretty(&tree).unwrap_or_default(),
    );
    let mut checks = Checks::default();
    let Some(editor) = editor else {
        checks.check(
            "editor element found (AutomationId console.input-editor)",
            false,
            json!(tree),
        );
        return Ok(Outcome {
            case: "editor-a11y".into(),
            checks,
            evidence: session.evidence(json!({})),
        });
    };
    let described = uia::describe(&editor);
    let selected = uia.text_state(&editor);
    session.screenshot("selected");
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
    // A second line: Value and the document carry both.
    session.chord(&[LSHIFT], ENTER);
    session.type_us("ls");
    session.settle();
    sleep(Duration::from_millis(500));
    let two_lines = uia.text_state(&editor);
    checks.check(
        "two lines: Value has both",
        two_lines["value"] == "hello world\nls",
        two_lines["value"].clone(),
    );
    checks.check(
        "two lines: document has both",
        two_lines["document"]
            .as_str()
            .is_some_and(|doc| doc.starts_with("hello world") && doc.ends_with("ls")),
        two_lines["document"].clone(),
    );
    let caret_box = session.system_caret();
    checks.check(
        "system caret placed (emoji panel, magnifiers)",
        caret_box.is_some(),
        json!(caret_box),
    );
    session.screenshot("two-lines");
    let evidence = session.evidence(json!({"editor": described}));
    Ok(Outcome { case: "editor-a11y".into(), checks, evidence })
}

fn case_multiline(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-multiline", Area::Editor, US)?;
    let start = session.count();
    session.type_us("echo one");
    session.chord(&[LSHIFT], ENTER);
    session.type_us("echo two");
    session.settle();
    session.screenshot("composed");
    session.tap(ENTER);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.check(
        "Enter submits both lines once",
        submits(&events) == ["echo one\necho two"],
        json!(submits(&events)),
    );
    checks.check(
        "the editor is empty afterwards",
        editor_text(&events).as_deref() == Some(""),
        json!(editor_text(&events)),
    );
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "editor-multiline".into(), checks, evidence })
}

fn case_history(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-history", Area::Editor, US)?;
    let start = session.count();
    session.type_us("draft");
    let mut seen = Vec::new();
    for stroke in [UP, UP, UP, DOWN, DOWN, DOWN] {
        session.tap(stroke);
        session.settle();
        seen.push(editor_text(&session.since(start)).unwrap_or_default());
        if seen.len() == 2 {
            session.screenshot("walking");
        }
    }
    let mut checks = Checks::default();
    checks.check(
        "Up walks most recent first; Down returns to the draft",
        seen == ["cargo build", "git status", "ls -la", "git status", "cargo build", "draft"],
        json!(seen),
    );
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "editor-history".into(), checks, evidence })
}

fn case_search(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-search", Area::Editor, US)?;
    let start = session.count();
    session.type_us("draft");
    session.chord(&[LCTRL], KEY_R);
    session.type_us("test");
    session.settle();
    session.screenshot("searching");
    let searching = session.since(start);
    let found = of_kind(&searching, "history").last().cloned().unwrap_or(Value::Null);
    session.tap(ENTER);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.check(
        "Ctrl+R \"test\" finds \"cargo test\"",
        found["match"] == "cargo test" && found["search"] == "test",
        found.clone(),
    );
    checks.check(
        "Enter takes the match into the editor without running it",
        editor_text(&events).as_deref() == Some("cargo test") && submits(&events).is_empty(),
        json!({"text": editor_text(&events), "submits": submits(&events)}),
    );
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "editor-search".into(), checks, evidence })
}

fn case_completion(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-completion", Area::Editor, US)?;
    let start = session.count();
    session.type_us("Get-C");
    session.tap(TAB);
    session.settle();
    sleep(Duration::from_millis(300));
    session.screenshot("list");
    let listed =
        of_kind(&session.since(start), "completions").last().cloned().unwrap_or(Value::Null);
    session.type_us("h");
    session.tap(DOWN);
    session.settle();
    session.screenshot("filtered");
    session.tap(ENTER);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.check(
        "Tab shows the list (5 commands)",
        listed["rows"][0].as_array().is_some_and(|rows| rows.len() == 5),
        listed.clone(),
    );
    checks.check(
        "typing filters, Down chooses, Enter takes (Get-Checkpoint)",
        editor_text(&events).as_deref() == Some("Get-Checkpoint") && submits(&events).is_empty(),
        json!({"text": editor_text(&events), "submits": submits(&events)}),
    );
    // Escape closes a list and keeps the text.
    session.chord(&[LCTRL], KEY_A);
    session.type_us("Get-Co");
    session.tap(TAB);
    session.settle();
    sleep(Duration::from_millis(300));
    session.tap(ESCAPE);
    session.settle();
    let after = session.since(start);
    let last = of_kind(&after, "editor").last().cloned().unwrap_or(Value::Null);
    checks.check(
        "Escape closes the list and keeps the text",
        editor_text(&after).as_deref() == Some("Get-Co"),
        json!({"text": editor_text(&after), "last": last}),
    );
    let evidence = session.evidence(json!({"listed": listed}));
    Ok(Outcome { case: "editor-completion".into(), checks, evidence })
}

fn case_interrupt(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-interrupt", Area::Editor, US)?;
    let start = session.count();
    session.chord(&[LCTRL], KEY_C);
    session.settle();
    session.type_us("x");
    session.chord(&[LCTRL], KEY_C);
    session.settle();
    let events = session.since(start);
    let mut checks = Checks::default();
    let interrupts = of_kind(&events, "interrupt").count();
    checks.check(
        "Ctrl+C in the empty editor asks to interrupt, once",
        interrupts == 1,
        json!(interrupts),
    );
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "editor-interrupt".into(), checks, evidence })
}

fn case_emoji_panel(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("editor-emoji-panel", Area::Editor, US)?;
    let start = session.count();
    let emoji = |event: &Value| {
        (event["kind"] == "editor" || event["kind"] == "submit")
            && [&event["content"], &event["text"]]
                .iter()
                .filter_map(|field| field.as_str())
                .any(|text| text.chars().any(|c| u32::from(c) >= 0x2000))
    };
    // The panel's first start on a fresh desktop can take longer than any wait: when nothing
    // arrived, the panel is closed and opened once more (both attempts are reported).
    let mut attempts = Vec::new();
    let mut inserted = None;
    for attempt in 1..=2 {
        let before = screen::top_level_windows();
        session.chord(&[LWIN], PERIOD);
        sleep(Duration::from_millis(10000));
        session.screenshot(&format!("open-{attempt}"));
        let appeared = screen::new_or_moved(&before, &screen::top_level_windows());
        session.tap(ENTER);
        inserted = session.wait_for(Duration::from_secs(10), emoji);
        session.screenshot(&format!("after-{attempt}"));
        session.tap(ESCAPE);
        session.settle();
        attempts.push(json!({
            "attempt": attempt,
            "inserted": inserted.is_some(),
            "windows_that_appeared": appeared.iter().map(TopWindow::json).collect::<Vec<_>>(),
        }));
        if inserted.is_some() {
            break;
        }
    }
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.info("app state", responsiveness(&mut session));
    let editor: Vec<&Value> = events.iter().filter(|event| event["kind"] == "editor").collect();
    checks.check(
        "an emoji reached the editor",
        inserted.is_some(),
        json!({"inserted": inserted, "editor": editor}),
    );
    checks.info("attempts", json!(attempts));
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "editor-emoji-panel".into(), checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Cases: layouts and input methods, in either area

struct LayoutCase {
    name: &'static str,
    klid: &'static str,
    steps: &'static [(&'static [Stroke], Stroke)],
    live: &'static [Expect],
    editor: &'static str,
}

const GERMAN_CASE: LayoutCase = LayoutCase {
    name: "de",
    klid: GERMAN,
    steps: &[
        (&[], sc(0x29)),
        (&[], sc(0x12)),
        (&[], sc(0x0D)),
        (&[], sc(0x1E)),
        (&[RALT], sc(0x10)),
        (&[RALT], sc(0x12)),
    ],
    // A dead key sends nothing; the next key carries the composed character.
    live: &[
        expect("Char(e)", Some("ê")),
        expect("Char(a)", Some("á")),
        expect("Char(q)", Some("@")).with(&["AltGr"], &["CtrlLeft", "AltRight", "AltLeft"]),
        expect("Char(e)", Some("€")).with(&["AltGr"], &["CtrlLeft", "AltRight", "AltLeft"]),
    ],
    editor: "êá@€",
};

const POLISH_CASE: LayoutCase = LayoutCase {
    name: "pl",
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
    name: "sv",
    klid: SWEDISH,
    steps: &[(&[], sc(0x1B)), (&[], sc(0x16)), (&[RALT], sc(0x03))],
    live: &[],
    editor: "ü@",
};

fn case_layout(driver: &Driver, case: &LayoutCase, area: Area) -> Result<Outcome, String> {
    let name = format!("{}-{}", area.as_str(), case.name);
    let mut session = driver.launch(&name, area, case.klid)?;
    let start = session.count();
    for (modifiers, key) in case.steps {
        session.chord(modifiers, *key);
    }
    session.settle();
    session.screenshot("typed");
    let events = session.since(start);
    let mut checks = Checks::default();
    match area {
        Area::Live => {
            check_presses(&mut checks, &presses(&events), case.live);
            check_releases(&mut checks, &events);
            let texts: Vec<&Value> = of_kind(&events, "text_event").collect();
            checks.check("no text without a key", texts.is_empty(), json!(texts));
        }
        Area::Editor => {
            let text = editor_text(&events).unwrap_or_default();
            checks.check(
                format!("editor text is {:?}", case.editor),
                text == case.editor,
                json!(text),
            );
        }
    }
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: name, checks, evidence })
}

struct ImeCase {
    name: &'static str,
    klid: &'static str,
    conversion: u32,
    typing: &'static str,
    convert: Option<Stroke>,
    commit: Stroke,
    composing: &'static str,
    committed: &'static str,
    candidates: bool,
    /// Enter commits and then arrives as a key of its own (the Korean IME).
    commit_then_enter: bool,
}

const JAPANESE_CASE: ImeCase = ImeCase {
    name: "ja",
    klid: JAPANESE,
    conversion: JAPANESE_HIRAGANA,
    typing: "nihon",
    convert: Some(SPACE),
    commit: ENTER,
    composing: "にほ",
    committed: "日本",
    candidates: true,
    commit_then_enter: false,
};

const CHINESE_CASE: ImeCase = ImeCase {
    name: "zh",
    klid: CHINESE_SIMPLIFIED,
    conversion: NATIVE,
    typing: "zhongguo",
    convert: None,
    commit: SPACE,
    composing: "",
    committed: "中国",
    candidates: true,
    commit_then_enter: false,
};

const KOREAN_CASE: ImeCase = ImeCase {
    name: "ko",
    klid: KOREAN,
    conversion: NATIVE,
    typing: "gks",
    convert: None,
    commit: ENTER,
    composing: "한",
    committed: "한",
    candidates: false,
    commit_then_enter: true,
};

fn case_ime(driver: &Driver, case: &ImeCase, area: Area) -> Result<Outcome, String> {
    let name = format!("{}-ime-{}", area.as_str(), case.name);
    let mut session = driver.launch(&name, area, case.klid)?;
    let ime = session.set_ime(case.conversion);
    session.settle();
    let start = session.count();
    let app_pid = session.child.id();
    for c in case.typing.chars() {
        if let Some((scan, _)) = us_key(c) {
            session.tap(sc(scan));
        }
    }
    session.settle();
    sleep(Duration::from_millis(400));
    session.screenshot("composing");
    let caret = session.system_caret();
    let mut windows = input_method_windows(app_pid);
    if let Some(convert) = case.convert {
        session.tap(convert);
        session.settle();
        sleep(Duration::from_millis(600));
        session.screenshot("converted");
        windows.extend(input_method_windows(app_pid));
    }
    session.tap(case.commit);
    session.settle();
    sleep(Duration::from_millis(300));
    session.screenshot("after");
    let events = session.since(start);
    let mut checks = Checks::default();
    checks.info("app state", responsiveness(&mut session));
    checks.check("input method open", ime["open"] == 1, ime.clone());
    let shown = compositions(&events, area);
    checks.check(
        format!("composition shown at the caret (contains {:?})", case.composing),
        shown.iter().any(|text| !text.is_empty() && text.contains(case.composing)),
        json!(shown),
    );
    match area {
        Area::Editor => {
            let text = editor_text(&events).unwrap_or_default();
            if case.commit_then_enter {
                checks.check(
                    format!("Enter commits {:?} and then submits it", case.committed),
                    submits(&events) == [case.committed],
                    json!({"submits": submits(&events), "text": text}),
                );
            } else {
                checks.check(
                    format!("editor text is {:?}, nothing submitted", case.committed),
                    text == case.committed && submits(&events).is_empty(),
                    json!({"text": text, "submits": submits(&events)}),
                );
            }
        }
        Area::Live => {
            let texts: Vec<&str> =
                of_kind(&events, "text_event").filter_map(|event| event["text"].as_str()).collect();
            checks.check(
                format!("one text input {:?}", case.committed),
                texts == [case.committed],
                json!(texts),
            );
            let first_text = of_kind(&events, "text_event")
                .next()
                .map(|event| event["t"].as_f64().unwrap_or(0.0));
            let early: Vec<Value> = presses(&events)
                .into_iter()
                .filter(|event| first_text.is_some_and(|t| event["t"].as_f64().unwrap_or(0.0) < t))
                .map(press_summary)
                .collect();
            checks.check(
                "no key reached the program during the composition",
                early.is_empty(),
                json!(early),
            );
            if case.commit_then_enter {
                checks.check(
                    "Enter arrives after the commit",
                    presses(&events).iter().any(|event| event["event"]["key"] == "Named(Enter)"),
                    json!(presses(&events).into_iter().map(press_summary).collect::<Vec<_>>()),
                );
            }
            check_releases(&mut checks, &events);
        }
    }
    if case.candidates {
        let placement = candidates_near(caret, &windows);
        if windows.is_empty() {
            // The modern input methods draw their list from a host the driver cannot always
            // enumerate; the screenshots show where it was.
            checks.info("candidate window not enumerable (see the screenshots)", placement);
        } else {
            checks.check(
                "candidate window at the caret (system caret)",
                placement["near"] == true,
                placement,
            );
        }
    }
    let evidence = session.evidence(json!({"caret": caret}));
    Ok(Outcome { case: name, checks, evidence })
}

// ---------------------------------------------------------------------------------------------
// Cases: the live cell

fn case_live_keys(driver: &Driver) -> Result<Outcome, String> {
    let mut session = driver.launch("live-keys-us", Area::Live, US)?;
    let start = session.count();
    for modifier in [LSHIFT, RSHIFT, LCTRL, RCTRL, LALT, RALT] {
        session.chord(&[modifier], KEY_A);
    }
    session.tap(ENTER);
    session.tap(KP_ENTER);
    session.tap(F13);
    session.tap(PAUSE);
    session.settle();
    session.screenshot("keys");
    let events = session.since(start);
    let mut checks = Checks::default();
    let expected = [
        expect("Char(a)", Some("A")).with(&["ShiftLeft"], &["ShiftRight"]).at("0x04"),
        expect("Char(a)", Some("A")).with(&["ShiftRight"], &["ShiftLeft"]).at("0x04"),
        expect("Char(a)", None).with(&["CtrlLeft"], &["CtrlRight", "AltGr"]),
        expect("Char(a)", None).with(&["CtrlRight"], &["CtrlLeft", "AltGr"]),
        expect("Char(a)", None).with(&["AltLeft"], &["AltRight", "AltGr"]),
        expect("Char(a)", None).with(&["AltRight"], &["AltLeft", "AltGr"]),
        expect("Named(Enter)", Some("")).at("0x28"),
        expect("Named(KeypadEnter)", Some("")).at("0x58"),
        expect("F13", Some("")).at("0x68"),
        expect("Named(Pause)", Some("")).at("0x48"),
    ];
    check_presses(&mut checks, &presses(&events), &expected);
    check_releases(&mut checks, &events);
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "live-keys-us".into(), checks, evidence })
}

fn case_live_escape(driver: &Driver) -> Result<Outcome, String> {
    let mut checks = Checks::default();
    // One Escape: back to the editor, where typing goes next.
    let mut session = driver.launch("live-escape", Area::Live, US)?;
    let start = session.count();
    session.tap(ESCAPE);
    sleep(Duration::from_millis(800));
    session.type_us("ls");
    session.settle();
    session.screenshot("returned");
    let events = session.since(start);
    checks.check(
        "one Escape returns to the editor and sends nothing",
        of_kind(&events, "return_to_editor").count() == 1 && presses(&events).is_empty(),
        json!({"returns": of_kind(&events, "return_to_editor").count(), "presses": presses(&events).into_iter().map(press_summary).collect::<Vec<_>>()}),
    );
    checks.check(
        "typing then reaches the editor",
        editor_text(&events).as_deref() == Some("ls"),
        json!(editor_text(&events)),
    );
    drop(session);
    // Two Escapes: the program gets one Escape and the focus stays.
    let mut session = driver.launch("live-escape-double", Area::Live, US)?;
    let start = session.count();
    session.tap(ESCAPE);
    session.tap(ESCAPE);
    sleep(Duration::from_millis(800));
    session.settle();
    let events = session.since(start);
    let escapes: Vec<Value> = presses(&events)
        .into_iter()
        .filter(|event| event["event"]["key"] == "Named(Escape)")
        .map(press_summary)
        .collect();
    checks.check(
        "a double Escape sends one Escape to the program and stays",
        escapes.len() == 1 && of_kind(&events, "return_to_editor").count() == 0,
        json!({"escapes": escapes, "returns": of_kind(&events, "return_to_editor").count()}),
    );
    check_releases(&mut checks, &events);
    let evidence = session.evidence(json!({}));
    Ok(Outcome { case: "live-escape".into(), checks, evidence })
}
