//! `remote try`: a build of Console for the developer to try on their own PC.
//!
//! It builds `console`, `consoled`, and `console-host` for Windows from the checkout's
//! committed `HEAD`, in release mode, on a builder of its own (launched for this build from the
//! current image, on demand, terminated afterwards), as the builder's standard user, without
//! the shared compiler cache and into a new target directory ([`scripts::trial`]): what reaches
//! the PC is compiled from that commit's source and the image alone. The package holds the
//! programs, the pinned ConPTY pair beside them (spec §5.8 MUST 1), the Visual C++ runtime
//! libraries they import, and `SHA256SUMS`, which the builder records.
//!
//! The package is downloaded to `try\<run>\` below the developer cache root
//! (`%LOCALAPPDATA%\console-dev`, or `CONSOLE_DEV_CACHE`), and every file is checked against
//! `SHA256SUMS`: the folder must hold exactly the listed files, each with its listed SHA-256,
//! and the ConPTY pair must be the pinned one (`console_pty::pin`). A package that fails the
//! check is deleted. Then a `README.txt` says what the build is, how to start it, and how to
//! stop it. The command runs nothing of the package on the local PC.
//!
//! The package uses a release channel of its own, `try-<run>`, and keeps its data in its own
//! folder, so it never touches another Console, a development instance on the `dev` channel
//! included (spec §6.8: each channel has its own endpoint, lock, and data directory).

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use sha2::{Digest as _, Sha256};

use super::builder::{self, Builder, Launch, Outcome};
use super::lease::{self, S3Store};
use super::scripts::trial::{self as package, TrialJob};
use super::scripts::{self, MAX_LIFETIME_MINUTES, ps_quote};
use super::setup::Infra;
use super::{Ctx, Os, ami, clock, run as remote_run, tags};

/// Arguments for `cargo xtask remote try`.
#[derive(clap::Args, Debug)]
pub struct Args {
    /// Work-package ID for the builder's `Purpose` tag; default `try`.
    #[arg(long, value_name = "WP")]
    wp: Option<String>,
    /// Command timeout in minutes. The release build of the GUI application without a
    /// compiler cache takes most of it.
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u32).range(30..=150))]
    timeout: u32,
}

/// The name of the package's own notes, written after the check.
pub const README: &str = "README.txt";

/// The most files a package may list.
const MAX_FILES: usize = 64;

/// The release channel of a trial build: `try-<run>`, its own endpoint, lock, and data
/// (spec §6.8).
pub fn channel(run_id: &str) -> String {
    format!("try-{run_id}")
}

/// Runs `cargo xtask remote try`; returns the exit code of the build (0 when the package is
/// downloaded and verified).
pub fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let purpose = args.wp.clone().unwrap_or_else(|| "try".to_string());
    if !tags::valid_purpose(&purpose) {
        bail!("--wp: letters, digits, and '-' only");
    }
    if remote_run::is_dirty(ctx)? {
        bail!(
            "the checkout has uncommitted changes; a trial build is made from committed code only"
        );
    }
    let root = console_pty::pin::dev_cache_root()
        .context("neither CONSOLE_DEV_CACHE nor LOCALAPPDATA is set: no place for the package")?
        .join("try");
    let commit = git(ctx, &["rev-parse", "HEAD"])?;
    let subject = git(ctx, &["log", "-1", "--format=%s"])?;
    let run_id = clock::new_id();
    let target = root.join(&run_id);
    if target.exists() {
        bail!("{} exists already", target.display());
    }
    let dir = ctx.root.join("target").join("remote").join(&run_id);
    fs::create_dir_all(&dir)?;
    println!(
        "try {run_id}: windows release build of console, consoled, console-host at {}",
        &commit[..commit.len().min(12)]
    );
    let infra = Infra::lookup(ctx)?;
    let image = ami::current(ctx, Os::Windows)?
        .context("no image for windows; run `cargo xtask remote ami build --os windows`")?;
    let (_, size) = remote_run::upload_bundle(ctx, &run_id, &dir)?;
    println!("try {run_id}: bundle of HEAD uploaded ({} KiB)", size / 1024);

    let launch = Launch {
        os: Os::Windows,
        // The GUI application: the GPUI memory floor.
        gpui: true,
        image: &image,
        purpose: &purpose,
        lifetime_minutes: MAX_LIFETIME_MINUTES,
        // A builder of its own: no earlier run has left anything on it.
        reusable: false,
        desktop: false,
        // The build runs for most of an hour; a spot interruption would lose all of it.
        spot: false,
        instance_type: None,
    };
    let requested = Instant::now();
    let machine = builder::launch(ctx, &infra, &launch)?;
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let ttl = u64::from(args.timeout) * 60 + lease::TTL_MARGIN_SECS;
    let held = match lease::acquire(&store, &machine.id, &run_id, clock::now(), ttl) {
        Ok(Some(held)) => held,
        other => {
            terminate(ctx, &machine.id);
            bail!("no lease on the new builder {}: {other:?}", machine.id);
        }
    };
    let outcome = build_on(ctx, &machine, &run_id, args.timeout, &dir, requested);
    if outcome.as_ref().is_ok_and(Outcome::releases_lease)
        && let Err(error) = lease::release(&store, &held)
    {
        eprintln!("warning: releasing the lease on {} failed: {error:#}", machine.id);
    }
    terminate(ctx, &machine.id);
    let ssm_code = match outcome? {
        Outcome::Finished { code, .. } => code,
        Outcome::Lost(reason) => {
            bail!("builder {} lost ({reason}); run `remote try` again", machine.id)
        }
        Outcome::Abandoned(reason) => bail!("build abandoned on {} ({reason})", machine.id),
    };

    let results = format!("s3://{}/results/{run_id}/", ctx.bucket());
    download(ctx, &results, &dir, &["--exclude", "package/*"])?;
    let code =
        remote_run::true_code(fs::read_to_string(dir.join("exit-code")).ok().as_deref(), ssm_code);
    if code != 0 {
        let summary = format!(
            "try {run_id}: the build failed, exit code {code}; see {}\n",
            dir.join("job.log").display()
        );
        print!("{summary}");
        fs::write(dir.join("summary.txt"), &summary)?;
        return Ok(code);
    }
    fs::create_dir_all(&root)?;
    let downloaded = download(ctx, &format!("{results}package/"), &target, &[]);
    let entries = match downloaded.and_then(|()| verify(&target)) {
        Ok(entries) => entries,
        Err(error) => {
            if let Err(remove) = fs::remove_dir_all(&target)
                && target.exists()
            {
                eprintln!("warning: deleting {} failed: {remove}", target.display());
            }
            return Err(error.context(format!("the package of {run_id} is not taken")));
        }
    };
    let notes = Notes {
        run_id: &run_id,
        commit: &commit,
        subject: &subject,
        built_at: clock::now(),
        dir: &target,
        entries: &entries,
    };
    fs::write(target.join(README), readme(&notes))?;
    let summary = format!(
        "try {run_id}: {} files verified against {} in {}\n\
         start: & {} --channel {} --data-dir {}\n\
         (see README.txt there for how to stop it; nothing was started)\n",
        entries.len(),
        package::MANIFEST,
        target.display(),
        ps_quote(&target.join("console.exe").display().to_string()),
        channel(&run_id),
        ps_quote(&target.join("data").display().to_string()),
    );
    print!("{summary}");
    fs::write(dir.join("summary.txt"), &summary)?;
    Ok(0)
}

/// The output of `git <args>` in the checkout, trimmed.
fn git(ctx: &Ctx, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git").current_dir(&ctx.root).args(args).output().context("git")?;
    if !output.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `aws s3 cp <from> <to> --recursive` with `extra` options.
fn download(ctx: &Ctx, from: &str, to: &Path, extra: &[&str]) -> anyhow::Result<()> {
    let mut words: Vec<&OsStr> = vec![
        OsStr::new("s3"),
        OsStr::new("cp"),
        OsStr::new(from),
        to.as_os_str(),
        OsStr::new("--recursive"),
        OsStr::new("--only-show-errors"),
    ];
    words.extend(extra.iter().map(OsStr::new));
    ctx.aws.json(words)?;
    Ok(())
}

/// Best-effort termination of the trial's builder (it also ends itself by the guard).
fn terminate(ctx: &Ctx, id: &str) {
    match builder::terminate(ctx, &[id.to_string()]) {
        Ok(()) => println!("builder: terminated {id}"),
        Err(error) => eprintln!(
            "warning: terminating {id} failed: {error:#}; it powers itself off within \
             {MAX_LIFETIME_MINUTES} minutes at most, or run `cargo xtask remote sweep`"
        ),
    }
}

/// Waits for the builder, then sends the job and follows it into `dir/log.txt`.
fn build_on(
    ctx: &Ctx,
    machine: &Builder,
    run_id: &str,
    timeout_minutes: u32,
    dir: &Path,
    requested: Instant,
) -> anyhow::Result<Outcome> {
    builder::wait_online(ctx, &machine.id, Duration::from_secs(20 * 60))?;
    println!(
        "try {run_id}: {} {} on demand, SSM online {} s after the request",
        machine.id,
        machine.itype,
        requested.elapsed().as_secs()
    );
    let bucket = ctx.bucket();
    let script = package::job(&TrialJob { run_id, bucket: &bucket, timeout_minutes });
    let timeout_secs = u64::from(timeout_minutes) * 60 + scripts::SSM_GRACE_SECS;
    let comment = format!("console remote try {run_id}");
    let command = builder::send(ctx, machine, Os::Windows, &script, timeout_secs, &comment)?;
    let mut log = fs::File::create(dir.join("log.txt"))?;
    builder::follow(ctx, machine, &command, &mut log)
}

/// One line of a package's `SHA256SUMS`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
    /// The file's path below the package, with `/` between its parts.
    pub path: String,
}

/// A path a package may list: relative, `/` between parts, each part made of ASCII letters,
/// digits, `.`, `_`, and `-`, and none of them `.` or `..`.
fn plain_path(path: &str) -> bool {
    !path.is_empty()
        && path.split('/').all(|part| {
            !part.is_empty()
                && part != "."
                && part != ".."
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
        })
}

/// Parses `SHA256SUMS`: `<64 lowercase hex digits>  <path>` per line, at least one file and at
/// most [`MAX_FILES`], each path plain and listed once (names differing only in case count as
/// one, as on Windows), and neither the list itself nor the notes.
pub fn parse_manifest(text: &str) -> Result<Vec<Entry>, String> {
    let mut entries: Vec<Entry> = Vec::new();
    for (n, line) in text.lines().enumerate().filter(|(_, line)| !line.is_empty()) {
        let (sha256, path) = line
            .split_once("  ")
            .ok_or_else(|| format!("line {}: not `<sha256>  <path>`", n + 1))?;
        if sha256.len() != 64 || !sha256.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(format!("line {}: not a SHA-256: {sha256:?}", n + 1));
        }
        if !plain_path(path) {
            return Err(format!("line {}: not a plain relative path: {path:?}", n + 1));
        }
        let reserved = [package::MANIFEST, README];
        if reserved.iter().any(|name| name.eq_ignore_ascii_case(path)) {
            return Err(format!("line {}: {path} may not be listed", n + 1));
        }
        if entries.iter().any(|e| e.path.eq_ignore_ascii_case(path)) {
            return Err(format!("line {}: {path} is listed twice", n + 1));
        }
        entries.push(Entry { sha256: sha256.to_string(), path: path.to_string() });
    }
    if entries.is_empty() || entries.len() > MAX_FILES {
        return Err(format!("{} files listed; 1 to {MAX_FILES} expected", entries.len()));
    }
    Ok(entries)
}

/// Every file below `dir`, as sorted `/`-separated relative paths. Anything that is neither a
/// file nor a directory (a link) is an error.
fn files_below(dir: &Path) -> anyhow::Result<Vec<String>> {
    let mut found = Vec::new();
    let mut pending = vec![(dir.to_path_buf(), String::new())];
    while let Some((path, prefix)) = pending.pop() {
        for entry in fs::read_dir(&path).with_context(|| format!("reading {}", path.display()))? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|name| anyhow!("a name that is not UTF-8: {name:?}"))?;
            let relative = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            if kind.is_dir() {
                pending.push((entry.path(), relative));
            } else if kind.is_file() {
                found.push(relative);
            } else {
                bail!("{} is neither a file nor a directory", entry.path().display());
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Lowercase hex SHA-256 of a file.
fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file = fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1 << 16];
    loop {
        let read = file.read(&mut buffer).with_context(|| format!("reading {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// Checks a downloaded package: `dir` holds exactly the files `SHA256SUMS` lists (and the list
/// itself), each with its listed SHA-256; the three programs are among them, and the ConPTY
/// pair is the pinned one. Returns the list.
pub fn verify(dir: &Path) -> anyhow::Result<Vec<Entry>> {
    use console_pty::pin;
    let text = fs::read_to_string(dir.join(package::MANIFEST))
        .with_context(|| format!("the package has no readable {}", package::MANIFEST))?;
    let entries = parse_manifest(&text).map_err(|e| anyhow!("{}: {e}", package::MANIFEST))?;
    let mut listed: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    listed.push(package::MANIFEST.to_string());
    listed.sort();
    let present = files_below(dir)?;
    if listed != present {
        let missing: Vec<&String> = listed.iter().filter(|p| !present.contains(p)).collect();
        let extra: Vec<&String> = present.iter().filter(|p| !listed.contains(p)).collect();
        bail!(
            "the files do not match {}: missing {missing:?}, not listed {extra:?}",
            package::MANIFEST
        );
    }
    for entry in &entries {
        let actual = sha256_file(&dir.join(&entry.path))?;
        if actual != entry.sha256 {
            bail!(
                "{}: SHA-256 {actual}, but {} lists {}",
                entry.path,
                package::MANIFEST,
                entry.sha256
            );
        }
    }
    for program in package::PROGRAMS {
        if !entries.iter().any(|e| e.path == program) {
            bail!("the package has no {program}");
        }
    }
    let conpty = package::conpty_dir().replace('\\', "/");
    for (name, pinned) in
        [(pin::DLL_NAME, pin::X64.dll_sha256), (pin::HOST_NAME, pin::X64.host_sha256)]
    {
        let path = format!("{conpty}/{name}");
        match entries.iter().find(|e| e.path == path) {
            Some(entry) if entry.sha256 == pinned => {}
            Some(entry) => bail!("{path} has SHA-256 {}, not the pinned {pinned}", entry.sha256),
            None => bail!("the package has no {path}"),
        }
    }
    Ok(entries)
}

/// What the notes of a package say.
pub struct Notes<'a> {
    /// The run ID (names the folder and the channel).
    pub run_id: &'a str,
    /// The full commit ID that was built.
    pub commit: &'a str,
    /// Its subject line.
    pub subject: &'a str,
    /// When the package was checked (seconds since the epoch).
    pub built_at: u64,
    /// The package's folder.
    pub dir: &'a Path,
    /// What `SHA256SUMS` lists (all checked).
    pub entries: &'a [Entry],
}

/// The text of `README.txt`: what the build is, how to start, stop, and remove it.
pub fn readme(notes: &Notes<'_>) -> String {
    let dir = notes.dir.display().to_string();
    let channel = channel(notes.run_id);
    let program = |name: &str| ps_quote(&format!("{dir}\\{name}"));
    let runtime: Vec<&str> = notes
        .entries
        .iter()
        .map(|e| e.path.as_str())
        .filter(|p| !p.contains('/') && p.to_ascii_lowercase().ends_with(".dll"))
        .collect();
    let mut files = String::from(
        "  console.exe        the application (its window); it starts the daemon when none runs\n\
         \x20 consoled.exe       the daemon; it starts one console-host.exe per shell session\n\
         \x20 console-host.exe   the session host\n",
    );
    files.push_str(&format!(
        "  {}\\   the pinned ConPTY pair (conpty.dll, OpenConsole.exe)\n",
        package::conpty_dir()
    ));
    for dll in &runtime {
        files.push_str(&format!(
            "  {dll:<18} part of the Visual C++ runtime, which the programs need\n"
        ));
    }
    files.push_str(&format!(
        "  {:<18} the SHA-256 of every file above, recorded on the build machine and checked\n\
         \x20                    when this folder was downloaded\n",
        package::MANIFEST
    ));
    format!(
        "Console trial build {run}\n\
         \n\
         What it is\n\
         \x20 Console at commit {commit} (\"{subject}\"), built for Windows x64 by\n\
         \x20 `cargo xtask remote try` on a build machine of its own and checked here on {date}:\n\
         \x20 a release build of that commit's source alone (no compiler cache, a new target\n\
         \x20 directory). A development build, not a release.\n\
         \n\
         {files}\
         \n\
         \x20 It uses a release channel of its own, {channel}, and keeps everything it stores in\n\
         \x20 the folder \"data\" here, so it never touches another Console (a development instance\n\
         \x20 on the dev channel included).\n\
         \n\
         Start (in PowerShell)\n\
         \x20 & {console} --channel {channel} --data-dir {data}\n\
         \n\
         Stop\n\
         \x20 Close the window. The daemon ends by itself 10 minutes after its last window has\n\
         \x20 closed and its last shell session has ended. To stop everything this trial started at\n\
         \x20 once (this matches only programs started from this folder):\n\
         \x20 Get-Process console, consoled, console-host -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -and $_.Path.StartsWith({prefix}, 'OrdinalIgnoreCase') }} | Stop-Process\n\
         \n\
         Remove\n\
         \x20 Stop it, then delete this folder.\n",
        run = notes.run_id,
        commit = notes.commit,
        subject = notes.subject,
        date = clock::format_utc(notes.built_at),
        console = program("console.exe"),
        data = ps_quote(&format!("{dir}\\data")),
        prefix = ps_quote(&format!("{dir}\\")),
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    #[test]
    fn the_channel_is_the_trials_own_and_a_valid_channel_name() {
        let name = channel("20261119-101500-ab12");
        assert_eq!(name, "try-20261119-101500-ab12");
        // console_protocol::Channel: at most 32 bytes of a-z, 0-9, '-', not starting with '-'.
        assert!(name.len() <= 32);
        assert!(name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        assert_ne!(name, "dev");
    }

    #[test]
    fn options_parse_with_a_bounded_timeout() {
        let cli = Cli::try_parse_from(["try"]).unwrap();
        assert_eq!((cli.args.timeout, cli.args.wp), (120, None));
        let cli = Cli::try_parse_from(["try", "--wp", "M1-06", "--timeout", "90"]).unwrap();
        assert_eq!((cli.args.timeout, cli.args.wp.as_deref()), (90, Some("M1-06")));
        assert!(Cli::try_parse_from(["try", "--timeout", "151"]).is_err());
        assert!(Cli::try_parse_from(["try", "--timeout", "10"]).is_err());
    }

    #[test]
    fn the_manifest_lists_plain_paths_with_full_hashes_once() {
        let text = format!("{A}  console.exe\n{A}  conpty/1.2/x64/conpty.dll\n");
        let entries = parse_manifest(&text).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1].path, "conpty/1.2/x64/conpty.dll");
        for bad in [
            format!("{A} console.exe"),
            format!("{}  console.exe", &A[1..]),
            format!("{}  console.exe", A.to_ascii_uppercase()),
            format!("{A}  ../console.exe"),
            format!("{A}  /console.exe"),
            format!("{A}  C:/console.exe"),
            format!("{A}  conpty\\x.dll"),
            format!("{A}  a//b"),
            format!("{A}  ./a"),
            format!("{A}  SHA256SUMS"),
            format!("{A}  readme.TXT"),
            format!("{A}  a.exe\n{A}  A.EXE"),
            String::new(),
        ] {
            assert!(parse_manifest(&bad).is_err(), "{bad:?}");
        }
        let many: String = (0..=MAX_FILES).map(|n| format!("{A}  f{n}\n")).collect();
        assert!(parse_manifest(&many).is_err());
    }

    /// A package as the builder makes it, in a new temporary folder.
    fn package_dir(extra: impl FnOnce(&Path)) -> tempfile::TempDir {
        use console_pty::pin;
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = String::new();
        let mut add = |path: &str, bytes: &[u8], sha: Option<&str>| {
            let file = dir.path().join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, bytes).unwrap();
            let actual = sha256_file(&file).unwrap();
            manifest.push_str(&format!("{}  {path}\n", sha.unwrap_or(&actual)));
        };
        for program in package::PROGRAMS {
            add(program, program.as_bytes(), None);
        }
        add("vcruntime140.dll", b"runtime", None);
        let conpty = package::conpty_dir().replace('\\', "/");
        // Stand-ins for the pinned pair: the manifest names the pinned hashes, which the file
        // check then refuses (the real pair is not in the repository).
        add(&format!("{conpty}/conpty.dll"), b"dll", Some(pin::X64.dll_sha256));
        add(&format!("{conpty}/OpenConsole.exe"), b"host", Some(pin::X64.host_sha256));
        fs::write(dir.path().join(package::MANIFEST), manifest).unwrap();
        extra(dir.path());
        dir
    }

    #[test]
    fn a_package_whose_files_differ_from_their_hashes_is_refused() {
        let dir = package_dir(|_| {});
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.contains("conpty.dll: SHA-256"), "{error}");
        let dir = package_dir(|d| fs::write(d.join("console.exe"), b"changed").unwrap());
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.starts_with("console.exe: SHA-256"), "{error}");
    }

    #[test]
    fn a_package_with_files_missing_or_not_listed_is_refused() {
        let dir = package_dir(|d| fs::write(d.join("extra.dll"), b"x").unwrap());
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.contains("not listed [\"extra.dll\"]"), "{error}");
        let dir = package_dir(|d| fs::remove_file(d.join("consoled.exe")).unwrap());
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.contains("missing [\"consoled.exe\"]"), "{error}");
        let dir = package_dir(|d| fs::remove_file(d.join(package::MANIFEST)).unwrap());
        assert!(verify(dir.path()).unwrap_err().to_string().contains("no readable SHA256SUMS"));
    }

    #[test]
    fn a_package_without_the_pinned_conpty_pair_or_a_program_is_refused() {
        use console_pty::pin;
        // A consistent package (every hash right) whose ConPTY pair is not the pinned one.
        let dir = tempfile::tempdir().unwrap();
        let conpty = package::conpty_dir().replace('\\', "/");
        let mut manifest = String::new();
        for path in package::PROGRAMS
            .iter()
            .map(|p| p.to_string())
            .chain([format!("{conpty}/conpty.dll"), format!("{conpty}/OpenConsole.exe")])
        {
            let file = dir.path().join(&path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, path.as_bytes()).unwrap();
            manifest.push_str(&format!("{}  {path}\n", sha256_file(&file).unwrap()));
        }
        fs::write(dir.path().join(package::MANIFEST), &manifest).unwrap();
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.contains(&format!("not the pinned {}", pin::X64.dll_sha256)), "{error}");
        // Without a program.
        fs::remove_file(dir.path().join("console-host.exe")).unwrap();
        let without: String = manifest
            .lines()
            .filter(|l| !l.ends_with("  console-host.exe"))
            .map(|l| format!("{l}\n"))
            .collect();
        fs::write(dir.path().join(package::MANIFEST), without).unwrap();
        let error = verify(dir.path()).unwrap_err().to_string();
        assert_eq!(error, "the package has no console-host.exe");
    }

    #[test]
    fn a_complete_package_passes_and_its_notes_say_how_to_start_and_stop_it() {
        // The pinned pair cannot be in a test; everything else of the check runs on a package
        // whose pair entries carry their real hashes.
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = String::new();
        for program in package::PROGRAMS {
            fs::write(dir.path().join(program), program).unwrap();
            manifest.push_str(&format!(
                "{}  {program}\n",
                sha256_file(&dir.path().join(program)).unwrap()
            ));
        }
        fs::write(dir.path().join(package::MANIFEST), &manifest).unwrap();
        let error = verify(dir.path()).unwrap_err().to_string();
        assert!(error.starts_with("the package has no conpty/"), "{error}");
        let entries = parse_manifest(&manifest).unwrap();
        let mut with_runtime = entries.clone();
        with_runtime.push(Entry { sha256: A.into(), path: "vcruntime140.dll".into() });
        let notes = Notes {
            run_id: "20261119-101500-ab12",
            commit: "0123456789abcdef0123456789abcdef01234567",
            subject: "a change",
            built_at: 1_794_769_445,
            dir: Path::new(r"C:\Users\x\AppData\Local\console-dev\try\20261119-101500-ab12"),
            entries: &with_runtime,
        };
        let text = readme(&notes);
        let dir_text = r"C:\Users\x\AppData\Local\console-dev\try\20261119-101500-ab12";
        assert!(text.starts_with("Console trial build 20261119-101500-ab12\n"));
        assert!(text.contains("commit 0123456789abcdef0123456789abcdef01234567 (\"a change\")"));
        assert!(text.contains("2026-11-15T19:04:05Z"));
        assert!(text.contains(&format!(
            "  & '{dir_text}\\console.exe' --channel try-20261119-101500-ab12 --data-dir '{dir_text}\\data'\n"
        )));
        assert!(text.contains(&format!("$_.Path.StartsWith('{dir_text}\\', 'OrdinalIgnoreCase')")));
        assert!(text.contains("| Stop-Process\n"));
        assert!(text.contains("  vcruntime140.dll   part of the Visual C++ runtime"));
        assert!(text.contains("delete this folder"));
        // A quote in the folder's name cannot end the PowerShell string it is in.
        let quoted = Notes { dir: Path::new(r"C:\Users\o'neil\try\r"), ..notes };
        assert!(readme(&quoted).contains(r"& 'C:\Users\o''neil\try\r\console.exe'"));
    }
}
