//! The Windows login environment as a pure function of registry contents (spec §6.6: "rebuilt
//! from the registry (system and user `Environment` keys, with `PATH` merged) at each spawn").
//!
//! This module has no I/O and no `cfg`: `windows.rs` reads the registry into [`Sources`] and
//! every rule below is tested on every host.
//!
//! # What is reproduced
//!
//! The result is meant to equal what `CreateEnvironmentBlock(token, FALSE)` returns — the block
//! a process gets at logon — without that function's dependency on the calling process's
//! `SystemRoot` and `SystemDrive`. The order of the passes and the expansion rules were measured
//! against `CreateEnvironmentBlock` on Windows 10 22H2 (build 19045), 2026-11-14, with probe
//! values in HKCU `Environment`; a Windows test compares the two on every run.
//!
//! 1. `SystemRoot`, `SystemDrive`, `ALLUSERSPROFILE`, `ProgramData`, `PUBLIC`, `COMPUTERNAME`.
//! 2. The machine key (HKLM `…\Session Manager\Environment`). Measured: `%ProgramFiles%` and
//!    `%USERPROFILE%` are *not* defined yet, so a machine `PSModulePath` or `Path` entry that
//!    uses them stays literal.
//! 3. The `ProgramFiles` family, then `USERPROFILE`, `APPDATA`, `LOCALAPPDATA`.
//! 4. The user key (HKCU `Environment`). Measured: `%USERNAME%` still expands to the machine
//!    key's `SYSTEM` here, and `%HOMEDRIVE%`, `%USERDOMAIN%`, `%SESSIONNAME%` are undefined.
//! 5. HKCU `Volatile Environment` and `Volatile Environment\<session id>` (`USERNAME`,
//!    `USERDOMAIN`, `HOMEDRIVE`, `HOMEPATH`, `LOGONSERVER`, `SESSIONNAME`, …).
//!
//! Inside one key (measured): `REG_SZ` values are taken literally in a first pass; `REG_EXPAND_SZ`
//! values are expanded in a second pass, in enumeration order, against the variables defined so
//! far; values with empty data, other value types, and names containing `=` are ignored.
//! `Path`, `LibPath` and `Os2LibPath` are appended to the existing value instead of replacing it
//! (machine entries first), and one trailing `;` is dropped (measured for the user part).
//!
//! Two rules follow Windows Terminal's `til::env::regenerate` (MIT) because this machine cannot
//! show them: the three path variables are expanded even when stored as `REG_SZ`, and `TEMP` /
//! `TMP` are converted to their short (8.3) form when one exists.
//!
//! # Why not call `CreateEnvironmentBlock`
//!
//! It does re-read the registry at every call (measured: a value added, changed, or removed
//! under HKCU `Environment` shows in the next call, without `WM_SETTINGCHANGE`), and it costs
//! about the same. But, also measured:
//!
//! * it takes `SystemRoot` and `SystemDrive` from the calling process. With those removed from
//!   the caller the block has neither, and every `%SystemRoot%` in `Path`, `windir`, `ComSpec`
//!   and `TEMP` stays unexpanded — a daemon with a damaged environment would hand that damage
//!   to every session;
//! * it resolves `USERNAME` and `USERDOMAIN` by an account lookup that needs `TOKEN_DUPLICATE`
//!   and leaves both out when the lookup is not possible;
//! * its rules cannot be exercised on Linux or macOS, where this module's tests still run.
//!
//! So the rebuild is done here, and `CreateEnvironmentBlock` is the oracle the Windows tests
//! compare against.

use std::collections::BTreeMap;

use super::block::fold;

/// A UTF-16 string without terminator. Registry strings may hold unpaired surrogates, so they
/// stay in code units until the final conversion to `OsString`.
pub(crate) type Wide = Vec<u16>;

/// Registry value types that define environment variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RegKind {
    /// `REG_SZ`: taken literally.
    Sz,
    /// `REG_EXPAND_SZ`: `%NAME%` references are expanded.
    ExpandSz,
}

/// One string value of a registry key, in enumeration order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RegValue {
    pub name: Wide,
    pub kind: RegKind,
    pub data: Wide,
}

/// Everything the rebuild reads from the system.
#[derive(Debug, Clone, Default)]
pub(crate) struct Sources {
    /// The Windows directory (`GetSystemWindowsDirectoryW`), for example `C:\WINDOWS`.
    pub system_root: Option<Wide>,
    /// HKLM `…\Windows NT\CurrentVersion\ProfileList` value `ProgramData`.
    pub program_data: Option<RegValue>,
    /// HKLM `…\Windows NT\CurrentVersion\ProfileList` value `Public`.
    pub public: Option<RegValue>,
    /// HKLM `…\Control\ComputerName\ActiveComputerName` value `ComputerName`.
    pub computer_name: Option<Wide>,
    /// `(variable, directory)` pairs from HKLM `SOFTWARE\Microsoft\Windows\CurrentVersion`.
    pub program_files: Vec<(Wide, Wide)>,
    /// HKLM `SYSTEM\CurrentControlSet\Control\Session Manager\Environment`.
    pub machine: Vec<RegValue>,
    /// HKCU `Environment`.
    pub user: Vec<RegValue>,
    /// HKCU `Volatile Environment`.
    pub volatile: Vec<RegValue>,
    /// HKCU `Volatile Environment\<session id>`.
    pub volatile_session: Vec<RegValue>,
    /// The calling process's values of [`CORE_NAMES`]. Used only where the system source of a
    /// core variable is missing (for example a logon without a `Volatile Environment` key), so
    /// that a session never starts without `USERPROFILE`. Nothing else is ever taken from the
    /// calling process.
    pub process_core: Vec<(Wide, Wide)>,
}

/// Variables that have a last-resort fallback to the calling process (see
/// [`Sources::process_core`]).
pub(crate) const CORE_NAMES: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "ALLUSERSPROFILE",
    "ProgramData",
    "PUBLIC",
    "COMPUTERNAME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
];

/// `text` as UTF-16 code units.
pub(crate) fn wide(text: &str) -> Wide {
    text.encode_utf16().collect()
}

const PERCENT: u16 = b'%' as u16;
const SEMICOLON: u16 = b';' as u16;

/// Builds the login environment from `sources`, sorted case-insensitively by name.
///
/// `shorten` returns the short (8.3) form of an existing path, or `None` to keep the long one;
/// it is applied to `TEMP` and `TMP`.
pub(crate) fn build(
    sources: &Sources,
    shorten: &dyn Fn(&[u16]) -> Option<Wide>,
) -> Vec<(Wide, Wide)> {
    let mut env = WideEnv { vars: BTreeMap::new(), shorten };
    let core = |name: &str| {
        let folded = fold(&wide(name));
        sources
            .process_core
            .iter()
            .find(|(candidate, value)| fold(candidate) == folded && !value.is_empty())
            .map(|(_, value)| value.clone())
    };
    let volatile = |name: &str| {
        let folded = fold(&wide(name));
        [&sources.volatile, &sources.volatile_session]
            .into_iter()
            .flatten()
            .find(|value| fold(&value.name) == folded && !value.data.is_empty())
    };

    // 1. Machine identity. Everything below may refer to these.
    let system_root = sources.system_root.clone().filter(|root| !root.is_empty());
    let system_drive = system_root.as_deref().and_then(drive_of);
    env.set_opt("SystemRoot", system_root.or_else(|| core("SystemRoot")));
    env.set_opt("SystemDrive", system_drive.or_else(|| core("SystemDrive")));
    let program_data = sources.program_data.as_ref().map(|value| env.resolve(value));
    let program_data = program_data.filter(|dir| !dir.is_empty());
    env.set_opt("ALLUSERSPROFILE", program_data.clone().or_else(|| core("ALLUSERSPROFILE")));
    env.set_opt("ProgramData", program_data.or_else(|| core("ProgramData")));
    let public = sources.public.as_ref().map(|value| env.resolve(value));
    env.set_opt("PUBLIC", public.filter(|dir| !dir.is_empty()).or_else(|| core("PUBLIC")));
    let computer_name = sources.computer_name.clone().filter(|name| !name.is_empty());
    env.set_opt("COMPUTERNAME", computer_name.or_else(|| core("COMPUTERNAME")));

    // 2. Machine variables.
    env.apply_key(&sources.machine);

    // 3. Program directories and the profile, which user variables commonly refer to.
    for (name, directory) in &sources.program_files {
        env.set(name, directory.clone());
    }
    for name in ["USERPROFILE", "APPDATA", "LOCALAPPDATA"] {
        env.set_opt(name, volatile(name).map(|value| value.data.clone()).or_else(|| core(name)));
    }

    // 4. User variables: they replace machine variables, except the path variables.
    env.apply_key(&sources.user);

    // 5. Logon-time variables of this user and of this session.
    env.apply_key(&sources.volatile);
    env.apply_key(&sources.volatile_session);

    // The machine key carries `USERNAME=SYSTEM` for services. It must never reach a user's
    // session: unless the user's own keys named the user, fall back or drop it.
    let username = fold(&wide("USERNAME"));
    let user_named = [&sources.user, &sources.volatile, &sources.volatile_session]
        .into_iter()
        .flatten()
        .any(|value| fold(&value.name) == username && !value.data.is_empty());
    if !user_named {
        match core("USERNAME") {
            Some(name) => env.set(&wide("USERNAME"), name),
            None => env.remove(&wide("USERNAME")),
        }
    }
    for name in ["USERDOMAIN", "HOMEDRIVE", "HOMEPATH"] {
        if env.get(&wide(name)).is_none() {
            env.set_opt(name, core(name));
        }
    }

    env.vars.into_values().collect()
}

/// The environment under construction: case-insensitive names, first spelling kept.
struct WideEnv<'a> {
    /// Upper-cased name → (name as first set, value).
    vars: BTreeMap<Wide, (Wide, Wide)>,
    shorten: &'a dyn Fn(&[u16]) -> Option<Wide>,
}

impl WideEnv<'_> {
    fn get(&self, name: &[u16]) -> Option<&[u16]> {
        self.vars.get(&fold(name)).map(|(_, value)| value.as_slice())
    }

    /// Sets a variable. Empty names and empty values define nothing (measured).
    fn set(&mut self, name: &[u16], value: Wide) {
        if name.is_empty() || value.is_empty() {
            return;
        }
        self.vars
            .entry(fold(name))
            .and_modify(|(_, old)| old.clone_from(&value))
            .or_insert_with(|| (name.to_vec(), value));
    }

    fn set_opt(&mut self, name: &str, value: Option<Wide>) {
        if let Some(value) = value {
            self.set(&wide(name), value);
        }
    }

    fn remove(&mut self, name: &[u16]) {
        self.vars.remove(&fold(name));
    }

    /// The data of `value`, expanded if it is a `REG_EXPAND_SZ`.
    fn resolve(&self, value: &RegValue) -> Wide {
        match value.kind {
            RegKind::Sz => value.data.clone(),
            RegKind::ExpandSz => self.expand(&value.data),
        }
    }

    /// Applies one registry key: `REG_SZ` values first, then `REG_EXPAND_SZ` values, each in
    /// enumeration order.
    fn apply_key(&mut self, values: &[RegValue]) {
        for pass in [RegKind::Sz, RegKind::ExpandSz] {
            for value in values {
                if !is_variable_name(&value.name) || value.data.is_empty() {
                    continue;
                }
                let path_variable = is_any_of(&value.name, &["Path", "LibPath", "Os2LibPath"]);
                let kind = if path_variable { RegKind::ExpandSz } else { value.kind };
                if kind != pass {
                    continue;
                }
                let mut data = match kind {
                    RegKind::Sz => value.data.clone(),
                    RegKind::ExpandSz => self.expand(&value.data),
                };
                if is_any_of(&value.name, &["TEMP", "TMP"])
                    && let Some(short) = (self.shorten)(&data)
                {
                    data = short;
                }
                if path_variable {
                    self.append_path(&value.name, data);
                } else {
                    self.set(&value.name, data);
                }
            }
        }
    }

    /// Appends `value` to the path variable `name`, separated by one `;`, and drops one trailing
    /// `;` from the result.
    fn append_path(&mut self, name: &[u16], value: Wide) {
        let mut joined = self.get(name).map(<[u16]>::to_vec).unwrap_or_default();
        if !joined.is_empty() && joined.last() != Some(&SEMICOLON) {
            joined.push(SEMICOLON);
        }
        joined.extend_from_slice(&value);
        if joined.last() == Some(&SEMICOLON) {
            joined.pop();
        }
        self.set(name, joined);
    }

    /// Expands `%NAME%` references like `ExpandEnvironmentStringsW`, but against this
    /// environment instead of the calling process's.
    ///
    /// Measured rules: names are case-insensitive; an unknown name stays as written, and its
    /// closing `%` may open the next reference (`%NOPE%SystemRoot%` → `%NOPEC:\WINDOWS`); a `%`
    /// without a partner is literal.
    fn expand(&self, input: &[u16]) -> Wide {
        let mut output = Vec::with_capacity(input.len());
        let mut at = 0;
        while at < input.len() {
            if input[at] != PERCENT {
                output.push(input[at]);
                at += 1;
                continue;
            }
            let Some(length) = input[at + 1..].iter().position(|unit| *unit == PERCENT) else {
                output.extend_from_slice(&input[at..]);
                break;
            };
            let name = &input[at + 1..at + 1 + length];
            match self.get(name) {
                Some(value) => {
                    output.extend_from_slice(value);
                    at += length + 2;
                }
                None => {
                    // Keep `%NAME` and look at the closing `%` again.
                    output.push(PERCENT);
                    output.extend_from_slice(name);
                    at += length + 1;
                }
            }
        }
        output
    }
}

/// `C:` for `C:\WINDOWS`.
fn drive_of(system_root: &[u16]) -> Option<Wide> {
    (system_root.get(1) == Some(&u16::from(b':'))).then(|| system_root[..2].to_vec())
}

/// Whether a registry value name can be a variable name (measured: names with `=` are ignored).
fn is_variable_name(name: &[u16]) -> bool {
    !name.is_empty() && !name.contains(&u16::from(b'=')) && !name.contains(&0)
}

fn is_any_of(name: &[u16], candidates: &[&str]) -> bool {
    let folded = fold(name);
    candidates.iter().any(|candidate| fold(&wide(candidate)) == folded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn sz(name: &str, data: &str) -> RegValue {
        RegValue { name: wide(name), kind: RegKind::Sz, data: wide(data) }
    }

    fn expand_sz(name: &str, data: &str) -> RegValue {
        RegValue { name: wide(name), kind: RegKind::ExpandSz, data: wide(data) }
    }

    /// A machine shaped like the one the rules were measured on.
    fn sources() -> Sources {
        Sources {
            system_root: Some(wide(r"C:\WINDOWS")),
            program_data: Some(expand_sz("ProgramData", r"%SystemDrive%\ProgramData")),
            public: Some(expand_sz("Public", r"%SystemDrive%\Users\Public")),
            computer_name: Some(wide("BOX")),
            program_files: vec![
                (wide("ProgramFiles"), wide(r"C:\Program Files")),
                (wide("CommonProgramFiles"), wide(r"C:\Program Files\Common Files")),
            ],
            machine: vec![
                expand_sz("ComSpec", r"%SystemRoot%\system32\cmd.exe"),
                sz("OS", "Windows_NT"),
                expand_sz("Path", r"%SystemRoot%\system32;%SystemRoot%;%USERPROFILE%\machine"),
                expand_sz("PSModulePath", r"%ProgramFiles%\Modules;%SystemRoot%\Modules"),
                expand_sz("TEMP", r"%SystemRoot%\TEMP"),
                sz("USERNAME", "SYSTEM"),
                expand_sz("windir", "%SystemRoot%"),
            ],
            user: vec![
                expand_sz("Path", r"%USERPROFILE%\bin;C:\tools;"),
                expand_sz("TEMP", r"%USERPROFILE%\AppData\Local\Temp"),
                sz("OneDrive", r"C:\Users\ada\OneDrive"),
            ],
            volatile: vec![
                sz("LOGONSERVER", r"\\BOX"),
                sz("USERDOMAIN", "BOX"),
                sz("USERNAME", "ada"),
                sz("USERPROFILE", r"C:\Users\ada"),
                sz("HOMEPATH", r"\Users\ada"),
                sz("HOMEDRIVE", "C:"),
                sz("APPDATA", r"C:\Users\ada\AppData\Roaming"),
                sz("LOCALAPPDATA", r"C:\Users\ada\AppData\Local"),
            ],
            volatile_session: vec![sz("SESSIONNAME", "Console"), sz("CLIENTNAME", "")],
            process_core: Vec::new(),
        }
    }

    fn no_short(_: &[u16]) -> Option<Wide> {
        None
    }

    fn built(sources: &Sources) -> Vec<(String, String)> {
        build(sources, &no_short)
            .into_iter()
            .map(|(name, value)| {
                (String::from_utf16_lossy(&name), String::from_utf16_lossy(&value))
            })
            .collect()
    }

    fn value<'a>(vars: &'a [(String, String)], name: &str) -> Option<&'a str> {
        vars.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn expand_with(vars: &[(&str, &str)], input: &str) -> String {
        let mut env = WideEnv { vars: BTreeMap::new(), shorten: &no_short };
        for (name, value) in vars {
            env.set(&wide(name), wide(value));
        }
        String::from_utf16_lossy(&env.expand(&wide(input)))
    }

    #[test]
    fn machine_identity_comes_from_the_system_not_the_process() {
        let vars = built(&sources());
        assert_eq!(value(&vars, "SystemRoot"), Some(r"C:\WINDOWS"));
        assert_eq!(value(&vars, "SystemDrive"), Some("C:"));
        assert_eq!(value(&vars, "ProgramData"), Some(r"C:\ProgramData"));
        assert_eq!(value(&vars, "ALLUSERSPROFILE"), Some(r"C:\ProgramData"));
        assert_eq!(value(&vars, "PUBLIC"), Some(r"C:\Users\Public"));
        assert_eq!(value(&vars, "COMPUTERNAME"), Some("BOX"));
        assert_eq!(value(&vars, "ProgramFiles"), Some(r"C:\Program Files"));
        assert_eq!(value(&vars, "windir"), Some(r"C:\WINDOWS"));
        assert_eq!(value(&vars, "ComSpec"), Some(r"C:\WINDOWS\system32\cmd.exe"));
    }

    #[test]
    fn path_is_machine_then_user_and_loses_one_trailing_semicolon() {
        let vars = built(&sources());
        assert_eq!(
            value(&vars, "PATH"),
            Some(r"C:\WINDOWS\system32;C:\WINDOWS;%USERPROFILE%\machine;C:\Users\ada\bin;C:\tools"),
            "machine entries first; %USERPROFILE% is not defined during the machine pass"
        );
        let spelling = vars.iter().find(|(n, _)| n.eq_ignore_ascii_case("path")).map(|(n, _)| n);
        assert_eq!(spelling.map(String::as_str), Some("Path"), "first spelling is kept");
    }

    #[test]
    fn path_parts_are_joined_by_exactly_one_semicolon() {
        let mut src = sources();
        src.machine = vec![expand_sz("Path", r"C:\m;")];
        src.user = vec![sz("PATH", r"C:\u")];
        assert_eq!(value(&built(&src), "Path"), Some(r"C:\m;C:\u"));
    }

    #[test]
    fn lib_path_variables_are_concatenated_and_others_replaced() {
        let mut src = sources();
        src.machine = vec![sz("LibPath", r"C:\m"), sz("Os2LibPath", r"C:\m2"), sz("OTHER", "m")];
        src.user = vec![sz("LIBPATH", r"C:\u"), sz("os2libpath", r"C:\u2"), sz("other", "u")];
        let vars = built(&src);
        assert_eq!(value(&vars, "LibPath"), Some(r"C:\m;C:\u"));
        assert_eq!(value(&vars, "Os2LibPath"), Some(r"C:\m2;C:\u2"));
        assert_eq!(value(&vars, "OTHER"), Some("u"));
    }

    #[test]
    fn a_reg_sz_path_is_expanded_anyway() {
        let mut src = sources();
        src.machine = vec![sz("Path", r"%SystemRoot%\system32")];
        src.user = Vec::new();
        assert_eq!(value(&built(&src), "Path"), Some(r"C:\WINDOWS\system32"));
    }

    #[test]
    fn user_variables_replace_machine_variables() {
        let vars = built(&sources());
        assert_eq!(value(&vars, "TEMP"), Some(r"C:\Users\ada\AppData\Local\Temp"));
    }

    #[test]
    fn program_files_is_undefined_during_the_machine_pass() {
        let vars = built(&sources());
        assert_eq!(
            value(&vars, "PSModulePath"),
            Some(r"%ProgramFiles%\Modules;C:\WINDOWS\Modules")
        );
    }

    #[test]
    fn username_is_the_user_at_the_end_but_system_during_the_user_pass() {
        let mut src = sources();
        src.user.push(expand_sz("WHO", "%USERNAME%|%USERPROFILE%|%HOMEDRIVE%|%ProgramFiles%"));
        let vars = built(&src);
        assert_eq!(value(&vars, "USERNAME"), Some("ada"));
        assert_eq!(value(&vars, "WHO"), Some(r"SYSTEM|C:\Users\ada|%HOMEDRIVE%|C:\Program Files"));
        assert_eq!(value(&vars, "HOMEDRIVE"), Some("C:"));
        assert_eq!(value(&vars, "SESSIONNAME"), Some("Console"));
        assert_eq!(value(&vars, "LOGONSERVER"), Some(r"\\BOX"));
    }

    #[test]
    fn reg_sz_is_literal_and_expand_sz_runs_in_a_second_pass() {
        let mut src = sources();
        src.user = vec![
            expand_sz("EARLY", "%LATE_SZ%|%LATE_EXP%"),
            sz("LITERAL", r"%USERPROFILE%\y"),
            sz("LATE_SZ", "LSZ"),
            expand_sz("LATE_EXP", "LEXP"),
            expand_sz("AFTER", "%LATE_EXP%"),
            expand_sz("SELF", "%SELF%;x"),
        ];
        let vars = built(&src);
        assert_eq!(value(&vars, "LITERAL"), Some(r"%USERPROFILE%\y"));
        assert_eq!(value(&vars, "EARLY"), Some("LSZ|%LATE_EXP%"));
        assert_eq!(value(&vars, "AFTER"), Some("LEXP"));
        assert_eq!(value(&vars, "SELF"), Some("%SELF%;x"));
    }

    #[test]
    fn empty_values_and_names_with_equals_define_nothing() {
        let mut src = sources();
        src.user = vec![sz("EMPTY", ""), sz("A=B", "v"), sz("", "v"), expand_sz("GONE", "")];
        let vars = built(&src);
        for name in ["EMPTY", "A=B", "A", "", "GONE", "CLIENTNAME"] {
            assert_eq!(value(&vars, name), None, "{name:?}");
        }
    }

    #[test]
    fn temp_and_tmp_are_shortened_when_a_short_form_exists() {
        let mut src = sources();
        src.user.push(expand_sz("tmp", r"%USERPROFILE%\Long Name"));
        let shorten = |path: &[u16]| {
            String::from_utf16_lossy(path).ends_with("Long Name").then(|| wide(r"C:\LONGNA~1"))
        };
        let vars = build(&src, &shorten);
        let get = |name: &str| {
            let folded = fold(&wide(name));
            vars.iter().find(|(n, _)| fold(n) == folded).map(|(_, v)| String::from_utf16_lossy(v))
        };
        assert_eq!(get("TMP").as_deref(), Some(r"C:\LONGNA~1"));
        assert_eq!(get("TEMP").as_deref(), Some(r"C:\Users\ada\AppData\Local\Temp"));
    }

    #[test]
    fn machine_username_never_leaks_when_the_logon_keys_are_missing() {
        let mut src = sources();
        src.volatile = Vec::new();
        src.volatile_session = Vec::new();
        let vars = built(&src);
        assert_eq!(value(&vars, "USERNAME"), None, "SYSTEM must not be reported as the user");
        assert_eq!(value(&vars, "USERPROFILE"), None);

        src.process_core = vec![
            (wide("USERNAME"), wide("ada")),
            (wide("USERPROFILE"), wide(r"C:\Users\ada")),
            (wide("HOMEDRIVE"), wide("C:")),
            (wide("SystemRoot"), wide(r"D:\ignored")),
        ];
        let vars = built(&src);
        assert_eq!(value(&vars, "USERNAME"), Some("ada"));
        assert_eq!(value(&vars, "USERPROFILE"), Some(r"C:\Users\ada"));
        assert_eq!(value(&vars, "HOMEDRIVE"), Some("C:"));
        assert_eq!(value(&vars, "TEMP"), Some(r"C:\Users\ada\AppData\Local\Temp"));
        assert_eq!(value(&vars, "SystemRoot"), Some(r"C:\WINDOWS"), "the system source wins");
    }

    #[test]
    fn process_values_are_used_only_for_missing_core_variables() {
        let src = Sources {
            process_core: vec![
                (wide("SystemRoot"), wide(r"C:\WINDOWS")),
                (wide("SystemDrive"), wide("C:")),
                (wide("ProgramData"), wide(r"C:\ProgramData")),
            ],
            machine: vec![expand_sz("windir", "%SystemRoot%")],
            ..Sources::default()
        };
        let vars = built(&src);
        assert_eq!(value(&vars, "windir"), Some(r"C:\WINDOWS"));
        assert_eq!(value(&vars, "ProgramData"), Some(r"C:\ProgramData"));
        assert_eq!(vars.len(), 4, "nothing but the three core values and windir: {vars:?}");
    }

    #[test]
    fn every_core_variable_can_fall_back_to_the_process() {
        let process_value = |name: &str| format!("process-{name}");
        let src = Sources {
            process_core: CORE_NAMES.iter().map(|n| (wide(n), wide(&process_value(n)))).collect(),
            ..Sources::default()
        };
        let vars = built(&src);
        for name in CORE_NAMES {
            assert_eq!(value(&vars, name), Some(process_value(name).as_str()), "{name}");
        }
        assert_eq!(vars.len(), CORE_NAMES.len());
    }

    #[test]
    fn output_is_sorted_case_insensitively() {
        let vars = built(&sources());
        let names: Vec<String> = vars.iter().map(|(n, _)| n.to_ascii_uppercase()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted);
    }

    #[test]
    fn expansion_follows_the_measured_rules() {
        let vars = [("SystemRoot", r"C:\WINDOWS"), ("A", "1")];
        let cases = [
            ("plain", "plain"),
            ("%SystemRoot%", r"C:\WINDOWS"),
            ("%systemroot%\\x", r"C:\WINDOWS\x"),
            ("a;%NOPE%;b", "a;%NOPE%;b"),
            ("100%;%SystemRoot%;50%", r"100%;C:\WINDOWS;50%"),
            ("%NOPE%SystemRoot%", r"%NOPEC:\WINDOWS"),
            ("%%SystemRoot%%", r"%C:\WINDOWS%"),
            ("%SystemRoot", "%SystemRoot"),
            ("%=x%", "%=x%"),
            ("%A%%A%", "11"),
            ("%", "%"),
            ("%%", "%%"),
            ("", ""),
        ];
        for (input, expected) in cases {
            assert_eq!(expand_with(&vars, input), expected, "{input:?}");
        }
    }

    proptest! {
        /// Without any `%` nothing changes; with only unknown names nothing changes either.
        #[test]
        fn expansion_never_changes_text_it_cannot_resolve(
            parts in proptest::collection::vec("(%|[a-z;\\\\ ]{0,4})", 0..12)
        ) {
            let input = parts.concat();
            prop_assert_eq!(expand_with(&[], &input), input);
        }

        /// A defined reference is replaced by its value wherever it stands between literal text.
        #[test]
        fn defined_references_are_replaced(
            before in "[a-z;\\\\ ]{0,8}", after in "[a-z;\\\\ ]{0,8}", value in "[A-Za-z0-9:\\\\ ]{1,12}"
        ) {
            let input = format!("{before}%Name%{after}");
            let expanded = expand_with(&[("NAME", value.as_str())], &input);
            prop_assert_eq!(expanded, format!("{before}{value}{after}"));
        }

        /// The rebuild is deterministic, sorted, and never yields an empty name or value.
        #[test]
        fn build_output_is_well_formed(
            user in proptest::collection::vec(("[A-Za-z_=]{0,6}", any::<bool>(), "[A-Za-z%;]{0,10}"), 0..10)
        ) {
            let mut src = sources();
            src.user = user
                .iter()
                .map(|(name, expand, data)| RegValue {
                    name: wide(name),
                    kind: if *expand { RegKind::ExpandSz } else { RegKind::Sz },
                    data: wide(data),
                })
                .collect();
            let first = build(&src, &no_short);
            prop_assert_eq!(&first, &build(&src, &no_short));
            let folded: Vec<Wide> = first.iter().map(|(name, _)| fold(name)).collect();
            prop_assert!(folded.windows(2).all(|pair| pair[0] < pair[1]), "sorted, no duplicates");
            for (name, value) in &first {
                prop_assert!(is_variable_name(name));
                prop_assert!(!value.is_empty());
            }
        }
    }

    /// The expansion rules, checked against the operating system's own implementation.
    #[cfg(windows)]
    mod against_windows {
        use super::*;
        use std::os::windows::ffi::OsStrExt;
        use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
        use windows::core::PCWSTR;

        /// `ExpandEnvironmentStringsW`, which expands against the process environment.
        fn system_expand(input: &[u16]) -> Wide {
            let source: Wide = input.iter().copied().chain(std::iter::once(0)).collect();
            let mut buffer = vec![0u16; 32 * 1024];
            // SAFETY: `source` is NUL-terminated and outlives the call; the function writes at
            // most `buffer.len()` units into `buffer`.
            let written =
                unsafe { ExpandEnvironmentStringsW(PCWSTR(source.as_ptr()), Some(&mut buffer)) };
            let written = written as usize;
            assert!(written > 0 && written <= buffer.len(), "ExpandEnvironmentStringsW: {written}");
            buffer.truncate(written - 1); // the count includes the terminator
            buffer
        }

        /// Our expansion against a copy of the process environment.
        fn our_expand(input: &[u16]) -> Wide {
            let mut env = WideEnv { vars: BTreeMap::new(), shorten: &no_short };
            for (name, value) in std::env::vars_os() {
                let name: Wide = name.encode_wide().collect();
                env.set(&name, value.encode_wide().collect());
            }
            env.expand(input)
        }

        #[test]
        fn the_measured_cases_still_hold_on_this_system() {
            for input in [
                "%SystemRoot%",
                "%systemroot%\\x",
                "a;%CONSOLE_NO_SUCH_VAR%;b",
                "100%;%SystemRoot%;50%",
                "%CONSOLE_NO_SUCH_VAR%SystemRoot%",
                "%%SystemRoot%%",
                "%SystemRoot",
                "%=x%",
                "%",
                "%%",
                "",
            ] {
                let input = wide(input);
                assert_eq!(
                    String::from_utf16_lossy(&our_expand(&input)),
                    String::from_utf16_lossy(&system_expand(&input)),
                    "{:?}",
                    String::from_utf16_lossy(&input)
                );
            }
        }

        proptest! {
            #[test]
            fn expansion_matches_expand_environment_strings(
                parts in proptest::collection::vec(
                    prop_oneof![
                        3 => Just("%".to_owned()),
                        2 => Just("SystemRoot".to_owned()),
                        1 => Just("systemdrive".to_owned()),
                        1 => Just("USERNAME".to_owned()),
                        1 => Just("CONSOLE_NO_SUCH_VAR".to_owned()),
                        2 => "[a-z;\\\\ =]{0,3}",
                    ],
                    0..12,
                )
            ) {
                let input = wide(&parts.concat());
                prop_assert_eq!(
                    String::from_utf16_lossy(&our_expand(&input)),
                    String::from_utf16_lossy(&system_expand(&input)),
                    "{:?}",
                    parts.concat()
                );
            }
        }
    }
}
