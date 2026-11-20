//! Bootstrap plans (spec §4.4 table "Expected starting points", §14.1 `console-kernel`:
//! "integration scripts per shell, kernel channel messages, bootstrap plans").
//!
//! A plan says exactly how to start a shell with its kernel loop: the program, the arguments,
//! the complete environment, and the files to write into a Console-owned integration
//! directory first (never a user file). Starting the process, creating the channel, and
//! writing the files are the session host's work; this module computes and does no I/O.
//!
//! | Shell | Started as | Files |
//! |---|---|---|
//! | PowerShell 7, Windows PowerShell 5.1 | `… -NoLogo -NoExit -Command <kernel.ps1 as inline text>` | none (an inline text runs under every execution policy, a script file does not) |
//! | bash | `bash --rcfile <dir>/kernel.bash -i` | `kernel.bash` |
//! | zsh | `zsh -i`, with `ZDOTDIR=<dir>/zsh` | `zsh/.zshenv`, `zsh/.zprofile`, `zsh/.zshrc`, `zsh/.zlogin` |
//! | fish | `fish -i`, with `<dir>/fish-data` first on `XDG_DATA_DIRS` | `fish-data/fish/vendor_conf.d/console-kernel.fish` |
//!
//! Every shell also gets `CONSOLE_KERNEL_CHANNEL=<from host>,<to host>`: the numbers of the two
//! inherited pipe ends (spec §4.3: "Its handle number may appear in the environment; nothing
//! secret does"). The integration takes it out of the environment before anything else.

use std::path::Path;

use console_domain::env::ExecEnv;
use console_domain::kernel::{KernelLevel, LaunchSpec};

use crate::error::KernelError;
use crate::shell::ShellKind;

/// The environment variable that names the channel's pipe ends.
pub const CHANNEL_VARIABLE: &str = "CONSOLE_KERNEL_CHANNEL";

/// The variables a plan sets for the integration: an inherited value of any of them is
/// replaced, never kept. Console's other variables (`CONSOLE_KERNEL_SESSION_ID`, spec §6.7)
/// pass through.
const PLAN_VARIABLES: &[&str] = &[
    CHANNEL_VARIABLE,
    "CONSOLE_KERNEL_LOGIN",
    "CONSOLE_KERNEL_ZDOTDIR",
    "CONSOLE_KERNEL_XDG_DATA_DIRS",
];

const POWERSHELL: &str = include_str!("scripts/kernel.ps1");
const BASH: &str = include_str!("scripts/kernel.bash");
const ZSH_ENV: &str = include_str!("scripts/zsh/zshenv.zsh");
const ZSH_PROFILE: &str = include_str!("scripts/zsh/zprofile.zsh");
const ZSH_RC: &str = include_str!("scripts/zsh/zshrc.zsh");
const ZSH_LOGIN: &str = include_str!("scripts/zsh/zlogin.zsh");
const FISH: &str = include_str!("scripts/kernel.fish");

/// How the shell names the two inherited pipe ends of the channel: what
/// `console_pty::InheritedPipe::child_name` returns for each.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelNames {
    /// The read end of the pipe the host writes into.
    pub from_host: String,
    /// The write end of the pipe the host reads from.
    pub to_host: String,
}

/// What a plan is computed from.
#[derive(Debug, Clone, Copy)]
pub struct BootstrapRequest<'a> {
    /// The launch spec of the kernel session (spec §2.5).
    pub spec: &'a LaunchSpec,
    /// The complete environment the session would get without integration (spec §6.7).
    pub base_env: &'a [(String, String)],
    /// The channel's pipe ends as the child will name them.
    pub channel: &'a ChannelNames,
    /// The Console-owned, versioned integration directory the plan's files go into.
    pub integration_dir: &'a Path,
    /// Whether the session runs on a Windows host. POSIX shells there are MSYS2 or Cygwin
    /// builds (Git Bash), which give a program started by a native parent no descriptor for an
    /// inherited handle other than the standard three: they have no plan (Prompt level, K.md).
    pub windows: bool,
}

/// One file to write into the integration directory before the shell starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanFile {
    /// Path relative to the integration directory, with `/` as separator.
    pub relative_path: String,
    /// The file's contents (LF line endings).
    pub contents: String,
}

/// How to start one shell with its kernel loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapPlan {
    /// The shell.
    pub shell: ShellKind,
    /// The program, as in the launch spec.
    pub program: String,
    /// The arguments.
    pub args: Vec<String>,
    /// The complete environment of the shell.
    pub env: Vec<(String, String)>,
    /// Files to write into the integration directory first.
    pub files: Vec<PlanFile>,
}

/// Computes the plan that starts `request.spec` with its kernel loop.
///
/// Fails with [`KernelError::UnsupportedShell`] for a program that is not a shell with a
/// Full-level kernel, [`KernelError::UnsupportedArgument`] when the launch spec's arguments
/// would replace the loop (a command or script to run), and
/// [`KernelError::UnsupportedEnvironment`] for WSL2 (the WSL agent starts those, spec §6.10),
/// and [`KernelError::NotFullLevel`] when the spec asks for another level. The caller then
/// runs the session at another level (spec §4.2).
pub fn plan(request: &BootstrapRequest<'_>) -> Result<BootstrapPlan, KernelError> {
    if request.spec.level != KernelLevel::Full {
        return Err(KernelError::NotFullLevel);
    }
    if request.spec.env != ExecEnv::Host {
        return Err(KernelError::UnsupportedEnvironment);
    }
    let shell = ShellKind::detect(&request.spec.program).ok_or(KernelError::UnsupportedShell)?;
    let posix = matches!(shell, ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish);
    if posix && request.windows {
        return Err(KernelError::UnsupportedShell);
    }
    let mut env: Vec<(String, String)> = request
        .base_env
        .iter()
        .filter(|(name, _)| !PLAN_VARIABLES.iter().any(|owned| name.eq_ignore_ascii_case(owned)))
        .cloned()
        .collect();
    let channel = format!("{},{}", request.channel.from_host, request.channel.to_host);
    env.push((CHANNEL_VARIABLE.to_owned(), channel));
    let dir = request.integration_dir;
    let mut files = Vec::new();
    let args = match shell {
        ShellKind::Pwsh | ShellKind::WindowsPowerShell => {
            let mut args = powershell_user_args(&request.spec.args)?;
            if !args.iter().any(|arg| arg.eq_ignore_ascii_case("-NoLogo")) {
                args.push("-NoLogo".into());
            }
            args.extend(["-NoExit".into(), "-Command".into(), powershell_text(request.windows)]);
            args
        }
        ShellKind::Bash => {
            if bash_user_args(&request.spec.args)? {
                env.push(("CONSOLE_KERNEL_LOGIN".into(), "1".into()));
            }
            files.push(PlanFile { relative_path: "kernel.bash".into(), contents: BASH.into() });
            let rcfile = dir.join("kernel.bash").display().to_string();
            vec!["--rcfile".into(), rcfile, "-i".into()]
        }
        ShellKind::Zsh => {
            let login = posix_login_args(&request.spec.args)?;
            if let Some(at) = env.iter().position(|(name, _)| name == "ZDOTDIR") {
                let (_, value) = env.remove(at);
                env.push(("CONSOLE_KERNEL_ZDOTDIR".into(), value));
            }
            env.push(("ZDOTDIR".into(), dir.join("zsh").display().to_string()));
            for (name, contents) in [
                (".zshenv", ZSH_ENV),
                (".zprofile", ZSH_PROFILE),
                (".zshrc", ZSH_RC),
                (".zlogin", ZSH_LOGIN),
            ] {
                files.push(PlanFile {
                    relative_path: format!("zsh/{name}"),
                    contents: contents.into(),
                });
            }
            let mut args = vec!["-i".to_owned()];
            if login {
                args.push("-l".into());
            }
            args
        }
        ShellKind::Fish => {
            let login = posix_login_args(&request.spec.args)?;
            let data = dir.join("fish-data").display().to_string();
            let existing = match env.iter().position(|(name, _)| name == "XDG_DATA_DIRS") {
                Some(at) => {
                    let (_, value) = env.remove(at);
                    env.push(("CONSOLE_KERNEL_XDG_DATA_DIRS".into(), value.clone()));
                    value
                }
                // The XDG default, which fish uses when the variable is unset.
                None => "/usr/local/share:/usr/share".into(),
            };
            env.push(("XDG_DATA_DIRS".into(), format!("{data}:{existing}")));
            files.push(PlanFile {
                relative_path: "fish-data/fish/vendor_conf.d/console-kernel.fish".into(),
                contents: FISH.into(),
            });
            let mut args = vec!["-i".to_owned()];
            if login {
                args.push("-l".into());
            }
            args
        }
    };
    Ok(BootstrapPlan { shell, program: request.spec.program.clone(), args, env, files })
}

/// The version of the integration files: the package version and a digest of every script
/// (FNV-1a, 64 bits). It names the versioned directory the files are written to
/// (`console_platform::dirs::Dirs::integration_dir`), so that a build whose scripts differ never
/// rewrites a file that a running shell may still read (spec §6.8).
#[must_use]
pub fn integration_version() -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for script in [POWERSHELL, BASH, ZSH_ENV, ZSH_PROFILE, ZSH_RC, ZSH_LOGIN, FISH] {
        // A zero byte after each script keeps the boundaries between them in the digest.
        for byte in script.bytes().chain([0]) {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    }
    format!("{}-{hash:016x}", env!("CARGO_PKG_VERSION"))
}

/// The PowerShell kernel as the inline `-Command` text for Windows (`windows`) or POSIX: the
/// script without its comment lines and blank lines (the command line of a Windows process
/// holds at most 32,767 characters), and without the other platform's sections (`# [windows]`,
/// `# [posix]`, up to `# [all]`), so that neither text carries code it never runs.
pub fn powershell_text(windows: bool) -> String {
    let mut text = String::with_capacity(POWERSHELL.len());
    let mut keep = true;
    for line in POWERSHELL.lines() {
        let code = line.trim_start();
        match code {
            "# [windows]" => keep = windows,
            "# [posix]" => keep = !windows,
            "# [all]" => keep = true,
            _ => {}
        }
        if !keep || code.is_empty() || code.starts_with('#') {
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    text
}

/// The user's PowerShell arguments that the bootstrap keeps: switches that change nothing about
/// how commands are read. Anything that names a command or a script would replace the loop.
///
/// `-NoProfile` is refused too: `-NoProfile` together with an inline `-Command` text is the
/// shape Microsoft Defender classified as malware on the development machine (ADR-102
/// Amendment B), and Console never runs that shape. A profile that asks for no profiles runs at
/// Prompt level, where nothing inline is passed.
fn powershell_user_args(args: &[String]) -> Result<Vec<String>, KernelError> {
    const KEPT: &[&str] = &["-nologo", "-noprofileloadtime", "-login", "-l", "-mta", "-sta"];
    args.iter()
        .map(|arg| {
            if KEPT.contains(&arg.to_ascii_lowercase().as_str()) {
                Ok(arg.clone())
            } else {
                Err(KernelError::UnsupportedArgument(arg.clone()))
            }
        })
        .collect()
}

/// bash: whether the user asked for a login shell. bash ignores `--rcfile` for login shells,
/// so the kernel file loads the login files itself (`CONSOLE_KERNEL_LOGIN`).
fn bash_user_args(args: &[String]) -> Result<bool, KernelError> {
    posix_login_args(args)
}

/// zsh, fish, bash: `-l`/`--login` (login shell) and `-i` (already implied) are kept; anything
/// else would change what the shell reads.
fn posix_login_args(args: &[String]) -> Result<bool, KernelError> {
    let mut login = false;
    for arg in args {
        match arg.as_str() {
            "-l" | "--login" => login = true,
            "-i" | "--interactive" => {}
            _ => return Err(KernelError::UnsupportedArgument(arg.clone())),
        }
    }
    Ok(login)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn spec(program: &str, args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            env: ExecEnv::Host,
            program: program.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Full,
        }
    }

    fn plan_for(
        spec: &LaunchSpec,
        base: &[(String, String)],
        windows: bool,
    ) -> Result<BootstrapPlan, KernelError> {
        let channel = ChannelNames { from_host: "612".into(), to_host: "616".into() };
        let dir = PathBuf::from("/data/console/integration/0.1.0");
        plan(&BootstrapRequest {
            spec,
            base_env: base,
            channel: &channel,
            integration_dir: &dir,
            windows,
        })
    }

    fn value<'a>(plan: &'a BootstrapPlan, name: &str) -> Option<&'a str> {
        plan.env.iter().find(|(key, _)| key == name).map(|(_, value)| value.as_str())
    }

    #[test]
    fn powershell_gets_the_inline_kernel_and_keeps_its_profiles() {
        for program in ["C:\\Program Files\\PowerShell\\7\\pwsh.exe", "powershell.exe"] {
            let plan = plan_for(&spec(program, &[]), &[], true).expect("plan");
            // Exactly these switches (spec §4.4 item 9 and COMMON): nothing about the execution
            // policy, no encoded command, and the profiles load (no -NoProfile).
            let n = plan.args.len();
            assert_eq!(plan.args[..n - 1], ["-NoLogo", "-NoExit", "-Command"]);
            assert_eq!(plan.args[n - 1], powershell_text(true));
            assert!(plan.files.is_empty());
            assert_eq!(value(&plan, CHANNEL_VARIABLE), Some("612,616"));
        }
    }

    #[test]
    fn the_inline_text_is_plain_and_fits_a_command_line() {
        for windows in [true, false] {
            let text = powershell_text(windows);
            assert!(text.is_ascii(), "ASCII only");
            assert!(!text.contains('"'), "no double quote: the text is one argument");
            assert!(!text.contains('\r'));
            assert!(text.lines().all(|line| !line.trim_start().starts_with('#')));
            assert!(text.len() < 16 * 1024, "{} characters", text.len());
            assert!(
                text.contains("PSConsoleHostReadLine")
                    && text.contains("AnonymousPipeClientStream")
            );
        }
    }

    /// Each platform's text has exactly one of the two channel sections (a mistyped section
    /// marker would leave a section in both), the Windows text carries no POSIX code, and
    /// neither text contains a word that PowerShell's script-block logging reports as suspicious
    /// (event 4104, level Warning): PowerShell's whole list (`s_signatures` in its
    /// `CompiledScriptBlock.cs`), compared as PowerShell does, ignoring case, anywhere in the text.
    #[test]
    fn each_platform_gets_its_own_text_without_suspicious_words() {
        let windows = powershell_text(true);
        let posix = powershell_text(false);
        for text in [&windows, &posix] {
            assert_eq!(text.matches("$in = ").count(), 1, "{text}");
            assert_eq!(text.matches("$out = ").count(), 1, "{text}");
        }
        assert!(!windows.contains("/dev/fd") && !windows.contains("FileStream"), "{windows}");
        assert!(posix.contains("/dev/fd"));
        for text in [&windows, &posix] {
            let text = text.to_ascii_lowercase();
            for word in SUSPICIOUS {
                assert!(!text.contains(&word.to_ascii_lowercase()), "{word}");
            }
        }
    }

    /// PowerShell's list of suspicious script-block content (`CompiledScriptBlock.cs`).
    const SUSPICIOUS: &[&str] = &[
        "Add-Type",
        "DllImport",
        "DefineDynamicAssembly",
        "DefineDynamicModule",
        "DefineType",
        "DefineConstructor",
        "CreateType",
        "DefineLiteral",
        "DefineEnum",
        "DefineField",
        "ILGenerator",
        "Emit",
        "UnverifiableCodeAttribute",
        "DefinePInvokeMethod",
        "GetTypes",
        "GetAssemblies",
        "Methods",
        "Properties",
        "GetConstructor",
        "GetConstructors",
        "GetDefaultMembers",
        "GetEvent",
        "GetEvents",
        "GetField",
        "GetFields",
        "GetInterface",
        "GetInterfaceMap",
        "GetInterfaces",
        "GetMember",
        "GetMembers",
        "GetMethod",
        "GetMethods",
        "GetNestedType",
        "GetNestedTypes",
        "GetProperties",
        "GetProperty",
        "InvokeMember",
        "MakeArrayType",
        "MakeByRefType",
        "MakeGenericType",
        "MakePointerType",
        "DeclaringMethod",
        "DeclaringType",
        "ReflectedType",
        "TypeHandle",
        "TypeInitializer",
        "UnderlyingSystemType",
        "InteropServices",
        "Marshal",
        "AllocHGlobal",
        "PtrToStructure",
        "StructureToPtr",
        "FreeHGlobal",
        "IntPtr",
        "MemoryStream",
        "DeflateStream",
        "FromBase64String",
        "EncodedCommand",
        "Bypass",
        "ToBase64String",
        "ExpandString",
        "GetPowerShell",
        "OpenProcess",
        "VirtualAlloc",
        "VirtualFree",
        "WriteProcessMemory",
        "CreateUserThread",
        "CloseHandle",
        "GetDelegateForFunctionPointer",
        "kernel32",
        "CreateThread",
        "memcpy",
        "LoadLibrary",
        "GetModuleHandle",
        "GetProcAddress",
        "VirtualProtect",
        "FreeLibrary",
        "ReadProcessMemory",
        "CreateRemoteThread",
        "AdjustTokenPrivileges",
        "WriteByte",
        "WriteInt32",
        "OpenThreadToken",
        "PtrToString",
        "ZeroFreeGlobalAllocUnicode",
        "OpenProcessToken",
        "GetTokenInformation",
        "SetThreadToken",
        "ImpersonateLoggedOnUser",
        "RevertToSelf",
        "GetLogonSessionData",
        "CreateProcessWithToken",
        "DuplicateTokenEx",
        "OpenWindowStation",
        "OpenDesktop",
        "MiniDumpWriteDump",
        "AddSecurityPackage",
        "EnumerateSecurityPackages",
        "GetProcessHandle",
        "DangerousGetHandle",
        "CryptoServiceProvider",
        "Cryptography",
        "RijndaelManaged",
        "SHA1Managed",
        "CryptoStream",
        "CreateEncryptor",
        "CreateDecryptor",
        "TransformFinalBlock",
        "DeviceIoControl",
        "SetInformationProcess",
        "PasswordDeriveBytes",
        "GetAsyncKeyState",
        "GetKeyboardState",
        "GetForegroundWindow",
        "BindingFlags",
        "NonPublic",
        "ScriptBlockLogging",
        "LogPipelineExecutionDetails",
        "ProtectedEventLogging",
    ];

    #[test]
    fn user_arguments_that_would_replace_the_loop_are_refused() {
        for (program, args) in [
            ("pwsh", &["-Command", "Get-Date"][..]),
            ("pwsh", &["-File", "x.ps1"][..]),
            ("powershell.exe", &["-c", "Get-Date"][..]),
            ("/bin/bash", &["-c", "ls"][..]),
            ("/bin/bash", &["script.sh"][..]),
            ("/usr/bin/zsh", &["-c", "ls"][..]),
            ("/usr/bin/fish", &["-c", "ls"][..]),
        ] {
            assert!(
                matches!(
                    plan_for(&spec(program, args), &[], false),
                    Err(KernelError::UnsupportedArgument(_))
                ),
                "{program} {args:?}"
            );
        }
        let plan =
            plan_for(&spec("pwsh", &["-NoLogo", "-Mta"]), &[], false).expect("switches are kept");
        assert_eq!(plan.args[..3], ["-NoLogo", "-Mta", "-NoExit"]);
        // -NoProfile with the inline kernel text is a shape Console never runs (ADR-102
        // Amendment B): such a profile runs at Prompt level.
        for no_profile in ["-NoProfile", "-noprofile"] {
            assert!(matches!(
                plan_for(&spec("pwsh", &[no_profile]), &[], true),
                Err(KernelError::UnsupportedArgument(arg)) if arg == no_profile
            ));
        }
    }

    #[test]
    fn only_full_level_launch_specs_get_a_plan() {
        for level in [KernelLevel::Prompt, KernelLevel::Raw] {
            let mut prompt = spec("pwsh", &[]);
            prompt.level = level;
            assert!(matches!(plan_for(&prompt, &[], true), Err(KernelError::NotFullLevel)));
        }
    }

    #[test]
    fn bash_reads_the_kernel_file_and_a_login_shell_loads_its_files_itself() {
        let plan = plan_for(&spec("/bin/bash", &["-l"]), &[], false).expect("plan");
        assert_eq!(plan.args[0], "--rcfile");
        assert!(plan.args[1].ends_with("kernel.bash"));
        assert_eq!(plan.args[2], "-i");
        assert_eq!(value(&plan, "CONSOLE_KERNEL_LOGIN"), Some("1"));
        assert_eq!(plan.files[0].relative_path, "kernel.bash");
        // On a Windows host the POSIX shells are MSYS2 or Cygwin builds: no Full-level plan.
        for program in [
            "C:\\Program Files\\Git\\bin\\bash.exe",
            "C:\\msys64\\usr\\bin\\zsh.exe",
            "C:\\msys64\\usr\\bin\\fish.exe",
        ] {
            assert!(
                matches!(
                    plan_for(&spec(program, &[]), &[], true),
                    Err(KernelError::UnsupportedShell)
                ),
                "{program}"
            );
        }
    }

    #[test]
    fn zsh_and_fish_chain_to_the_user_configuration() {
        let base = vec![
            ("ZDOTDIR".to_owned(), "/home/u/.config/zsh".to_owned()),
            ("XDG_DATA_DIRS".to_owned(), "/usr/share".to_owned()),
            ("CONSOLE_KERNEL_CHANNEL".to_owned(), "1,2".to_owned()),
            ("console_kernel_login".to_owned(), "1".to_owned()),
            ("CONSOLE_KERNEL_SESSION_ID".to_owned(), "0193".to_owned()),
        ];
        let zsh = plan_for(&spec("/usr/bin/zsh", &[]), &base, false).expect("plan");
        assert_eq!(value(&zsh, "CONSOLE_KERNEL_ZDOTDIR"), Some("/home/u/.config/zsh"));
        assert!(value(&zsh, "ZDOTDIR").expect("set").ends_with("zsh"));
        assert_eq!(zsh.files.len(), 4);
        assert_eq!(
            zsh.env.iter().filter(|(name, _)| name == CHANNEL_VARIABLE).count(),
            1,
            "an inherited value is replaced, never kept"
        );
        assert_eq!(value(&zsh, CHANNEL_VARIABLE), Some("612,616"));
        assert_eq!(value(&zsh, "console_kernel_login"), None, "the plan's own variables go");
        // Spec §6.7: Console's own variables reach the kernel.
        assert_eq!(value(&zsh, "CONSOLE_KERNEL_SESSION_ID"), Some("0193"));

        let fish = plan_for(&spec("/usr/bin/fish", &["-l"]), &base, false).expect("plan");
        let dirs = value(&fish, "XDG_DATA_DIRS").expect("set");
        assert!(dirs.ends_with("fish-data:/usr/share"), "{dirs}");
        assert_eq!(value(&fish, "CONSOLE_KERNEL_XDG_DATA_DIRS"), Some("/usr/share"));
        assert_eq!(fish.args, ["-i", "-l"]);
    }

    #[test]
    fn other_programs_and_wsl_have_no_plan() {
        assert!(matches!(
            plan_for(&spec("C:\\Windows\\System32\\cmd.exe", &[]), &[], true),
            Err(KernelError::UnsupportedShell)
        ));
        let mut wsl = spec("/bin/bash", &[]);
        wsl.env = ExecEnv::Wsl { distro: "Ubuntu".into() };
        assert!(matches!(plan_for(&wsl, &[], true), Err(KernelError::UnsupportedEnvironment)));
    }

    #[test]
    fn scripts_are_ascii_with_lf_line_endings() {
        for (name, script) in [
            ("kernel.ps1", POWERSHELL),
            ("kernel.bash", BASH),
            ("zshenv", ZSH_ENV),
            ("zprofile", ZSH_PROFILE),
            ("zshrc", ZSH_RC),
            ("zlogin", ZSH_LOGIN),
            ("kernel.fish", FISH),
        ] {
            assert!(script.is_ascii(), "{name}");
            assert!(!script.contains('\r'), "{name}");
        }
    }
}
