//! `remote try`: a build of Console for the developer to try on their own PC.
//!
//! It builds `console`, `consoled`, and `console-host` for Windows from the checkout's
//! committed `HEAD`, in release mode, on a builder of its own (launched for this build from the
//! current image, on demand, terminated afterwards), as the builder's standard user, without
//! the shared compiler cache and into a new target directory ([`scripts::trial`]). The package
//! holds the programs, the pinned ConPTY pair beside them (spec §5.8 MUST 1), and the pinned
//! Visual C++ runtime libraries they import.
//!
//! **Where the list of files comes from.** The bucket's `results/` prefix is writable by every
//! builder's role, and builders run hundreds of third-party build scripts and tests, so
//! nothing of the package's integrity is taken from the bucket: the job writes the list of the
//! package's files (the commit, then each file's SHA-256) into a run file that SYSTEM keeps,
//! and the client reads it with `get-command-invocation` of a later command on the trial's own
//! builder ([`scripts::read_kept`]), SSM's report of that command on that instance, which no
//! other builder can write. The build's exit code is SSM's too. The commit on the list must be
//! the one the client resolved and sent.
//!
//! **The download.** The client lists `results/<run>/package/` first: plain keys only, exactly
//! the files on the list, at most [`MAX_FILES`] and [`MAX_BYTES`]. It downloads each listed key
//! only while it is the object it listed (`get-object --if-match` its ETag, then the listed
//! size checked), into `try\.<run>.partial\` below the developer cache root
//! (`%LOCALAPPDATA%\console-dev`, or `CONSOLE_DEV_CACHE`), and [`take_package`] checks the
//! folder: exactly the listed files, no
//! links, each file's SHA-256 as listed, only the three programs, the pinned ConPTY pair, and
//! pinned runtime libraries. Then it writes `SHA256SUMS` and a `README.txt` and renames the
//! folder to `try\<run>\`; a failed check deletes the folder (retried, and reported if it stays).
//! An interrupted download leaves only the `.partial` folder. The command runs nothing of the
//! package on the local PC.
//!
//! **Layout (spec §6.8 "Binaries are installed at versioned paths").** `try\` is the install
//! root of the trial builds: each package is a build directory `try\<run>\`, named by its run
//! and carrying the build marker (`console_platform::builds`, [`BUILD_MARKER`]). Started with
//! the line `README.txt` gives, every trial build uses the same release channel, [`CHANNEL`],
//! and the same data folder, `try\data`: a newer trial build's daemon adopts the shell sessions
//! of an older one, whose session hosts keep running their own binaries, and it removes the
//! folders of older trial builds that nothing runs from any more. Nothing touches another
//! Console, a development instance on the `dev` channel included (spec §6.8: each channel has
//! its own endpoint, lock, and data directory).

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::aws::{array_at, str_at};
use super::builder::{self, Builder, Launch, Outcome};
use super::lease::{self, S3Store};
use super::scripts::trial::{self as package, TrialJob};
use super::scripts::{self, MAX_LIFETIME_MINUTES, ps_quote};
use super::setup::Infra;
use super::{Ctx, Os, ami, clock, pins, run as remote_run, tags};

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

/// The most files a package may hold.
pub const MAX_FILES: usize = 64;

/// The most bytes a package may hold.
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;

/// The release channel of every trial build: its own endpoint, lock, and data (spec §6.8),
/// shared by the trial builds so that a newer one adopts an older one's sessions.
pub const CHANNEL: &str = "try";

/// The data folder of the trial builds, below their install root.
pub const DATA_DIR: &str = "data";

/// The marker of a build directory (`console_platform::builds::MARKER`): written into every
/// package, it makes the package a versioned build directory, which its programs hold in use
/// while they run and a newer build's daemon removes once nothing runs from it (spec §6.8).
pub const BUILD_MARKER: &str = "console-build";

/// The text of the build marker (`console_platform::builds::marker_text`): its format, and
/// when the build was installed here, which orders the builds.
pub fn build_marker(installed: u64) -> String {
    format!("console-build 1\ninstalled {installed}\n")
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
    let subject = git(ctx, &["log", "-1", "--format=%s", &commit])?;
    let run_id = clock::new_id();
    let target = root.join(&run_id);
    let partial = root.join(format!(".{run_id}.partial"));
    if target.exists() || partial.exists() {
        bail!("{} or {} exists already", target.display(), partial.display());
    }
    let dir = ctx.root.join("target").join("remote").join(&run_id);
    fs::create_dir_all(&dir)?;
    println!("try {run_id}: windows release build of console, consoled, console-host at {commit}");
    let infra = Infra::lookup(ctx)?;
    let image = ami::current(ctx, Os::Windows)?
        .context("no image for windows; run `cargo xtask remote ami build --os windows`")?;
    let (_, size) = remote_run::upload_bundle(ctx, &run_id, &dir)?;
    println!("try {run_id}: bundle of HEAD uploaded ({} KiB)", size / 1024);

    let requested = Instant::now();
    let machine = builder::launch(ctx, &infra, &trial_launch(&image, &purpose))?;
    let store = S3Store::new(&ctx.aws, ctx.bucket());
    let ttl = u64::from(args.timeout) * 60 + lease::TTL_MARGIN_SECS;
    let held = match lease::acquire(&store, &machine.id, &run_id, clock::now(), ttl) {
        Ok(Some(held)) => held,
        other => {
            terminate(ctx, &machine.id);
            bail!("no lease on the new builder {}: {other:?}", machine.id);
        }
    };
    let built = build_on(ctx, &machine, &run_id, args.timeout, &dir, requested);
    if built.as_ref().is_ok_and(|(outcome, _)| outcome.releases_lease())
        && let Err(error) = lease::release(&store, &held)
    {
        eprintln!("warning: releasing the lease on {} failed: {error:#}", machine.id);
    }
    terminate(ctx, &machine.id);
    let (outcome, kept) = built?;

    // The job's log and the results, for reading only: nothing below trusts them.
    let results = format!("s3://{}/results/{run_id}/", ctx.bucket());
    if let Err(error) = download(ctx, &results, &dir, &["--recursive", "--exclude", "package/*"]) {
        eprintln!("warning: downloading the log of {run_id} failed: {error:#}");
    }
    let code = match outcome {
        Outcome::Finished { code, .. } => code,
        Outcome::Lost(reason) => {
            bail!("builder {} lost ({reason}); run `remote try` again", machine.id)
        }
        Outcome::Abandoned(reason) => bail!("build abandoned on {} ({reason})", machine.id),
    };
    if code != 0 {
        let summary = format!(
            "try {run_id}: the build failed, exit code {code} (SSM); see {}\n",
            dir.join("job.log").display()
        );
        print!("{summary}");
        fs::write(dir.join("summary.txt"), &summary)?;
        return Ok(if code == -1 { 1 } else { code });
    }
    let kept = kept.context("the build succeeded but its list was not read")??;
    let list = parse_kept(&kept).map_err(|e| anyhow!("the list SSM reported: {e}"))?;
    if list.commit != commit {
        bail!("the builder built {}, not the commit sent ({commit})", list.commit);
    }

    let prefix = format!("results/{run_id}/package/");
    let listing = ctx.aws.json([
        "s3api",
        "list-objects-v2",
        "--bucket",
        &ctx.bucket(),
        "--prefix",
        &prefix,
        "--max-items",
        &(MAX_FILES + 1).to_string(),
    ])?;
    let objects = parse_listing(&listing, &prefix).map_err(anyhow::Error::msg)?;
    same_files(&objects, &list.entries).map_err(anyhow::Error::msg)?;

    fs::create_dir_all(&root)?;
    fs::create_dir(&partial).with_context(|| format!("creating {}", partial.display()))?;
    let bucket = ctx.bucket();
    let fetched = objects.iter().try_for_each(|listed| {
        let file = partial.join(&listed.path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        download_listed(ctx, &bucket, &format!("{prefix}{}", listed.path), listed, &file)
    });
    if let Err(error) = fetched {
        return Err(match remove_retrying(&partial) {
            Ok(()) => error.context(format!("downloading the package of {run_id}")),
            Err(remove) => anyhow!("downloading the package of {run_id}: {error:#}; {remove:#}"),
        });
    }
    let notes = Notes {
        run_id: &run_id,
        commit: &list.commit,
        subject: &subject,
        built_at: clock::now(),
        dir: &target,
        data_dir: &root.join(DATA_DIR),
        entries: &list.entries,
    };
    let taken = Taken { readme: &readme(&notes), installed: notes.built_at };
    take_package(&partial, &target, &list.entries, &Allowed::pinned(), &taken)
        .with_context(|| format!("the package of {run_id} is not taken"))?;
    let summary = format!(
        "try {run_id}: {} files verified against the list SSM reported, in {}\n\
         start: & {} --channel {CHANNEL} --data-dir {}\n\
         (see README.txt there for how to stop it; nothing was started)\n",
        list.entries.len(),
        target.display(),
        ps_quote(&target.join("console.exe").display().to_string()),
        ps_quote(&root.join(DATA_DIR).display().to_string()),
    );
    print!("{summary}");
    fs::write(dir.join("summary.txt"), &summary)?;
    Ok(0)
}

/// The builder of a trial build: a new Windows instance of the current image, launched for this
/// build alone. It is never reused (`ConsoleReuse=no`: no later run takes it, and it is
/// terminated after the build), so the only code that ever ran on it as `console-runner` is
/// the trial's own; not a desktop builder; on demand, since the build runs for most of an hour
/// and a spot interruption would lose all of it; the GPUI memory floor for the GUI application.
pub fn trial_launch<'a>(image: &'a ami::Image, purpose: &'a str) -> Launch<'a> {
    Launch {
        os: Os::Windows,
        gpui: true,
        image,
        purpose,
        lifetime_minutes: MAX_LIFETIME_MINUTES,
        reusable: false,
        desktop: false,
        spot: false,
        instance_type: None,
    }
}

/// The output of `git <args>` in the checkout, trimmed.
fn git(ctx: &Ctx, args: &[&str]) -> anyhow::Result<String> {
    let output = Command::new("git").current_dir(&ctx.root).args(args).output().context("git")?;
    if !output.status.success() {
        bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&output.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `aws s3 cp <from> <to>` with `extra` options.
fn download(ctx: &Ctx, from: &str, to: &Path, extra: &[&str]) -> anyhow::Result<()> {
    let mut words: Vec<&OsStr> = vec![
        OsStr::new("s3"),
        OsStr::new("cp"),
        OsStr::new(from),
        to.as_os_str(),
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

/// Waits for the builder, sends the job and follows it into `dir/log.txt`; after a build that
/// succeeded (by SSM's exit code), reads the list SYSTEM kept, through SSM's report of a second
/// command on the same builder.
fn build_on(
    ctx: &Ctx,
    machine: &Builder,
    run_id: &str,
    timeout_minutes: u32,
    dir: &Path,
    requested: Instant,
) -> anyhow::Result<(Outcome, Option<anyhow::Result<String>>)> {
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
    let outcome = builder::follow(ctx, machine, &command, &mut log)?;
    let kept = match &outcome {
        Outcome::Finished { code: 0, .. } => Some(builder::run_short(
            ctx,
            machine,
            Os::Windows,
            &scripts::read_kept(run_id),
            &format!("console remote try {run_id}: the package list"),
        )),
        _ => None,
    };
    Ok((outcome, kept))
}

/// One line of a package's list: a file and its SHA-256.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Lowercase hex SHA-256 of the file.
    pub sha256: String,
    /// The file's path below the package, with `/` between its parts.
    pub path: String,
}

/// The list a trial build's job kept: the commit it built and the package's files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct List {
    /// The full commit ID the builder checked out.
    pub commit: String,
    /// The package's files.
    pub entries: Vec<Entry>,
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

/// Parses the lines of `SHA256SUMS`: `<64 lowercase hex digits>  <path>` per line, at least one
/// file and at most [`MAX_FILES`], each path plain and listed once (names differing only in
/// case count as one, as on Windows), and neither the list itself, nor the notes, nor the
/// build marker.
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
        let reserved = [package::MANIFEST, README, BUILD_MARKER];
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

/// Parses the output of [`scripts::read_kept`] for a trial build: exactly one block between
/// [`scripts::KEPT_BEGIN`] and [`scripts::KEPT_END`], holding `commit <40 hex digits>` and then
/// the lines of `SHA256SUMS`.
pub fn parse_kept(output: &str) -> Result<List, String> {
    let lines: Vec<&str> = output.lines().map(|l| l.trim_end_matches('\r')).collect();
    let begins: Vec<usize> =
        (0..lines.len()).filter(|&i| lines[i] == scripts::KEPT_BEGIN).collect();
    let ends: Vec<usize> = (0..lines.len()).filter(|&i| lines[i] == scripts::KEPT_END).collect();
    let (begin, end) = match (begins.as_slice(), ends.as_slice()) {
        ([begin], [end]) if begin < end => (*begin, *end),
        _ => return Err("not exactly one complete list in the output".into()),
    };
    let body = &lines[begin + 1..end];
    let commit = body
        .first()
        .and_then(|line| line.strip_prefix("commit "))
        .filter(|id| id.len() == 40 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .ok_or("the list does not start with `commit <40 hex digits>`")?;
    let entries = parse_manifest(&body[1..].join("\n"))?;
    Ok(List { commit: commit.to_string(), entries })
}

/// One object of a package's listing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    /// The path below the package's prefix.
    pub path: String,
    /// Its size in bytes.
    pub size: u64,
    /// Its ETag as S3 lists it (with the quotes), which the download requires (`--if-match`).
    pub etag: String,
}

/// An S3 ETag: hex digits (a multipart upload adds `-<parts>`) in double quotes.
fn plain_etag(etag: &str) -> bool {
    let Some(inner) = etag.strip_prefix('"').and_then(|e| e.strip_suffix('"')) else {
        return false;
    };
    let (hex, parts) = inner.split_once('-').unwrap_or((inner, "1"));
    (1..=64).contains(&hex.len())
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
        && !parts.is_empty()
        && parts.len() <= 5
        && parts.bytes().all(|b| b.is_ascii_digit())
}

/// Parses `list-objects-v2` of `prefix`: every key is `prefix` plus a plain path with a size
/// and a plain ETag, at most [`MAX_FILES`] keys (a longer listing is cut and carries
/// `NextToken`) and [`MAX_BYTES`] in all.
pub fn parse_listing(value: &Value, prefix: &str) -> Result<Vec<Listed>, String> {
    if value.get("NextToken").is_some() || value.get("IsTruncated") == Some(&Value::Bool(true)) {
        return Err(format!("more than {MAX_FILES} objects below {prefix}"));
    }
    let mut objects: Vec<Listed> = Vec::new();
    for object in array_at(value, "/Contents") {
        let key = str_at(object, "/Key").ok_or("an object without a key")?;
        let path = key
            .strip_prefix(prefix)
            .filter(|path| plain_path(path))
            .ok_or_else(|| format!("not a plain key below {prefix}: {key:?}"))?;
        let size = object.get("Size").and_then(Value::as_u64).ok_or("an object without a size")?;
        let etag = str_at(object, "/ETag")
            .filter(|etag| plain_etag(etag))
            .ok_or_else(|| format!("{path}: no plain ETag"))?;
        if objects.iter().any(|o| o.path.eq_ignore_ascii_case(path)) {
            return Err(format!("{path} twice"));
        }
        objects.push(Listed { path: path.to_string(), size, etag: etag.to_string() });
    }
    let total: u64 = objects.iter().map(|o| o.size).sum();
    if objects.is_empty() || objects.len() > MAX_FILES || total > MAX_BYTES {
        return Err(format!(
            "{} objects, {total} bytes below {prefix}; 1 to {MAX_FILES} and at most {MAX_BYTES} expected",
            objects.len()
        ));
    }
    Ok(objects)
}

/// Downloads one listed object to `file` with `get-object --if-match` its listed ETag: S3
/// refuses an object replaced since the listing, so no more bytes arrive than the listing
/// showed; the size S3 reports and the size on disk must both be the listed one.
fn download_listed(
    ctx: &Ctx,
    bucket: &str,
    key: &str,
    listed: &Listed,
    file: &Path,
) -> anyhow::Result<()> {
    let words: [&OsStr; 9] = [
        OsStr::new("s3api"),
        OsStr::new("get-object"),
        OsStr::new("--bucket"),
        OsStr::new(bucket),
        OsStr::new("--key"),
        OsStr::new(key),
        OsStr::new("--if-match"),
        OsStr::new(&listed.etag),
        file.as_os_str(),
    ];
    let response = ctx.aws.json(words)?;
    let reported = response.get("ContentLength").and_then(Value::as_u64);
    let on_disk = fs::metadata(file).with_context(|| format!("{}", file.display()))?.len();
    if reported != Some(listed.size) || on_disk != listed.size {
        bail!(
            "{}: {on_disk} bytes arrived ({reported:?} reported), the listing showed {}",
            listed.path,
            listed.size
        );
    }
    Ok(())
}

/// The objects in the bucket are exactly the files on the list.
fn same_files(objects: &[Listed], entries: &[Entry]) -> Result<(), String> {
    let mut listed: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    let mut stored: Vec<&str> = objects.iter().map(|o| o.path.as_str()).collect();
    listed.sort_unstable();
    stored.sort_unstable();
    if listed != stored {
        return Err(format!("the bucket holds {stored:?}, the list names {listed:?}"));
    }
    Ok(())
}

/// Every file below `dir`, as sorted `/`-separated relative paths. Anything that is neither a
/// file nor a directory (a symbolic link, a junction) is an error.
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
            if kind.is_symlink() {
                bail!("{} is a link", entry.path().display());
            } else if kind.is_dir() {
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

/// What a package may hold besides the three programs: the ConPTY pair at its path, and the
/// runtime libraries, each with its pinned SHA-256.
pub struct Allowed {
    /// (path below the package, SHA-256) of the ConPTY pair; both required.
    pub conpty: Vec<(String, String)>,
    /// (file name, lower case, SHA-256) of the runtime libraries a package may hold.
    pub runtime: Vec<(String, String)>,
}

impl Allowed {
    /// The pins: `console_pty::pin` for the ConPTY pair, [`pins::VC_RUNTIME`] for the runtime.
    pub fn pinned() -> Allowed {
        use console_pty::pin;
        let dir = package::conpty_dir().replace('\\', "/");
        Allowed {
            conpty: vec![
                (format!("{dir}/{}", pin::DLL_NAME), pin::X64.dll_sha256.to_string()),
                (format!("{dir}/{}", pin::HOST_NAME), pin::X64.host_sha256.to_string()),
            ],
            runtime: pins::VC_RUNTIME
                .iter()
                .map(|(name, sha)| (name.to_string(), sha.to_string()))
                .collect(),
        }
    }
}

/// Checks a downloaded package: `dir` holds exactly the files of `entries` (no links), each
/// with its listed SHA-256; every file is one of the three programs, the ConPTY pair, or a
/// runtime library of `allowed`, the last two with their pinned SHA-256; the programs and the
/// pair are all there.
pub fn verify(dir: &Path, entries: &[Entry], allowed: &Allowed) -> anyhow::Result<()> {
    let mut listed: Vec<String> = entries.iter().map(|e| e.path.clone()).collect();
    listed.sort();
    let present = files_below(dir)?;
    if listed != present {
        let missing: Vec<&String> = listed.iter().filter(|p| !present.contains(p)).collect();
        let extra: Vec<&String> = present.iter().filter(|p| !listed.contains(p)).collect();
        bail!("the files do not match the list: missing {missing:?}, not listed {extra:?}");
    }
    for entry in entries {
        let pinned = if package::PROGRAMS.contains(&entry.path.as_str()) {
            None
        } else if let Some((_, sha)) = allowed.conpty.iter().find(|(path, _)| *path == entry.path) {
            Some(sha)
        } else if let Some((_, sha)) = allowed.runtime.iter().find(|(name, _)| *name == entry.path)
        {
            Some(sha)
        } else {
            bail!("{} is not a file a trial package may hold", entry.path);
        };
        if let Some(pinned) = pinned
            && *pinned != entry.sha256
        {
            bail!(
                "{}: the list says SHA-256 {}, not the pinned {pinned}",
                entry.path,
                entry.sha256
            );
        }
        let actual = sha256_file(&dir.join(&entry.path))?;
        if actual != entry.sha256 {
            bail!("{}: SHA-256 {actual}, but the list says {}", entry.path, entry.sha256);
        }
    }
    let required = package::PROGRAMS
        .iter()
        .map(|p| p.to_string())
        .chain(allowed.conpty.iter().map(|(path, _)| path.clone()));
    for path in required {
        if !entries.iter().any(|e| e.path == path) {
            bail!("the package has no {path}");
        }
    }
    Ok(())
}

/// Deletes `path` and everything below it (links as links), retrying a few times: a scanner
/// may hold a new file for a moment. Fails, naming the folder, if it stays.
fn remove_retrying(path: &Path) -> anyhow::Result<()> {
    let mut last = None;
    for attempt in 0..5_u64 {
        match fs::remove_dir_all(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => last = Some(error),
        }
        std::thread::sleep(Duration::from_millis(500 * (attempt + 1)));
    }
    Err(anyhow!(
        "{} could not be deleted ({}); it is not a verified package: delete it by hand",
        path.display(),
        last.map_or_else(String::new, |e| e.to_string())
    ))
}

/// What [`take_package`] writes into a package besides its list.
pub struct Taken<'a> {
    /// The text of `README.txt`.
    pub readme: &'a str,
    /// When the build was installed here (seconds since the epoch), for its build marker.
    pub installed: u64,
}

/// Takes a downloaded package: [`verify`] the files in `partial`, write `SHA256SUMS` (from
/// `entries`), the notes, and the build marker, and rename `partial` to `target`: only then
/// is it a build directory under its name, complete. If anything fails, `partial` is deleted
/// (see [`remove_retrying`]) and nothing is at `target`.
pub fn take_package(
    partial: &Path,
    target: &Path,
    entries: &[Entry],
    allowed: &Allowed,
    taken: &Taken<'_>,
) -> anyhow::Result<()> {
    let taken = (|| -> anyhow::Result<()> {
        verify(partial, entries, allowed)?;
        let list: String = entries.iter().map(|e| format!("{}  {}\n", e.sha256, e.path)).collect();
        fs::write(partial.join(package::MANIFEST), list)?;
        fs::write(partial.join(README), taken.readme)?;
        fs::write(partial.join(BUILD_MARKER), build_marker(taken.installed))?;
        if target.exists() {
            bail!("{} exists already", target.display());
        }
        fs::rename(partial, target)
            .with_context(|| format!("renaming {} to {}", partial.display(), target.display()))
    })();
    match taken {
        Ok(()) => Ok(()),
        Err(error) => match remove_retrying(partial) {
            Ok(()) => Err(error),
            Err(remove) => Err(anyhow!("{error:#}; {remove:#}")),
        },
    }
}

/// What the notes of a package say.
pub struct Notes<'a> {
    /// The run ID (names the build's folder).
    pub run_id: &'a str,
    /// The full commit ID that was built (from the list SSM reported).
    pub commit: &'a str,
    /// Its subject line.
    pub subject: &'a str,
    /// When the package was checked (seconds since the epoch).
    pub built_at: u64,
    /// The package's folder.
    pub dir: &'a Path,
    /// The data folder of the trial builds (`DATA_DIR` beside the packages).
    pub data_dir: &'a Path,
    /// The list of its files (all checked).
    pub entries: &'a [Entry],
}

/// The text of `README.txt`: what the build is, how to start, stop, and remove it.
pub fn readme(notes: &Notes<'_>) -> String {
    let dir = notes.dir.display().to_string();
    let data = notes.data_dir.display().to_string();
    let mut files = String::from(
        "  console.exe        the application (its window)\n\
         \x20 consoled.exe       the daemon; the application starts it when none is running\n\
         \x20 console-host.exe   the session host; the daemon starts one per shell session\n",
    );
    files.push_str(&format!(
        "  {}\\   the pinned ConPTY pair (conpty.dll, OpenConsole.exe), SHA-256 checked\n",
        package::conpty_dir()
    ));
    for entry in notes.entries.iter().filter(|e| !e.path.contains('/') && e.path.ends_with(".dll"))
    {
        files.push_str(&format!(
            "  {:<18} Microsoft Visual C++ runtime library, from the build machine's Build\n\
             \x20                    Tools, SHA-256 pinned and checked\n",
            entry.path
        ));
    }
    files.push_str(&format!(
        "  {:<18} the SHA-256 of every file above, as the build machine reported them;\n\
         \x20                    each file was checked against it when this folder was made\n",
        package::MANIFEST
    ));
    files.push_str(&format!(
        "  {BUILD_MARKER:<18} marks this folder as one build of Console; its programs hold it\n\
         \x20                    in use while they run\n"
    ));
    format!(
        "Console trial build {run}\n\
         \n\
         What it is\n\
         \x20 Console at commit {commit} (\"{subject}\"), built for Windows x64 by\n\
         \x20 `cargo xtask remote try` on a build machine of its own and checked here on {date}:\n\
         \x20 a release build of that commit's source (no compiler cache, a new target directory).\n\
         \x20 A development build, not a release.\n\
         \n\
         {files}\
         \n\
         Start (in PowerShell)\n\
         \x20 & {console} --channel {CHANNEL} --data-dir {data_quoted}\n\
         \n\
         \x20 Only this line uses the release channel of the trial builds, {CHANNEL}, and keeps\n\
         \x20 what they store in {data}, apart from any other Console (a development\n\
         \x20 instance on the dev channel included). Every trial build started this way shares\n\
         \x20 that channel and that folder. While the engine (consoled) of an older trial build\n\
         \x20 runs, a newer trial build's window works with it; when no engine runs, the newer\n\
         \x20 build's engine starts and takes over the shell sessions that are still running, which\n\
         \x20 keep running from the older build's folder. An engine that starts removes the folders\n\
         \x20 of older trial builds that nothing runs from any more. Started any other way (a\n\
         \x20 double-click on console.exe, or without these options), it runs on the stable channel\n\
         \x20 with Console's default per-user data folder, as an installed Console would.\n\
         \n\
         Stop\n\
         \x20 Close the window. By default the daemon ends by itself 10 minutes after its last\n\
         \x20 window has closed and its last shell session has ended. To stop everything started\n\
         \x20 from this folder at once (this matches only programs started from this folder):\n\
         \x20 Get-Process console, consoled, console-host -ErrorAction SilentlyContinue | Where-Object {{ $_.Path -and $_.Path.StartsWith({prefix}, 'OrdinalIgnoreCase') }} | Stop-Process\n\
         \n\
         Remove\n\
         \x20 Stop it, then delete this folder. What the trial builds stored is in {data}.\n",
        run = notes.run_id,
        commit = notes.commit,
        subject = notes.subject,
        date = clock::format_utc(notes.built_at),
        console = ps_quote(&format!("{dir}\\console.exe")),
        data_quoted = ps_quote(&data),
        prefix = ps_quote(&format!("{dir}\\")),
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use serde_json::json;

    use super::*;

    #[derive(clap::Parser)]
    struct Cli {
        #[command(flatten)]
        args: Args,
    }

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn the_channel_is_the_trials_own_and_a_valid_channel_name() {
        // console_protocol::Channel: at most 32 bytes of a-z, 0-9, '-', not starting with '-'.
        assert!(CHANNEL.len() <= 32);
        assert!(CHANNEL.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'));
        for installed in ["stable", "preview", "dev"] {
            assert_ne!(CHANNEL, installed);
        }
    }

    /// `console_platform::builds`: the marker's name and text, and a run ID is a build name
    /// (ASCII letters, digits, `.`, `_`, `-`, not starting with `.`).
    #[test]
    fn a_package_is_a_build_directory_named_by_its_run() {
        assert_eq!(BUILD_MARKER, "console-build");
        assert_eq!(build_marker(1_794_769_445), "console-build 1\ninstalled 1794769445\n");
        let run = clock::new_id();
        assert!(!run.starts_with('.') && run.len() <= 64, "{run}");
        assert!(run.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')));
    }

    #[test]
    fn a_trial_runs_on_a_new_on_demand_builder_that_is_never_reused() {
        let image = ami::Image {
            id: "ami-1".into(),
            name: "console-windows-x".into(),
            os: Some(Os::Windows),
            created_at: 0,
            state: "available".into(),
            root_device: "/dev/sda1".into(),
            snapshots: vec![],
        };
        let launch = trial_launch(&image, "M1-06");
        // Never reused: the only code that ran there as console-runner is the trial's own.
        assert!(!launch.reusable);
        assert_eq!(builder::reuse_tag(&launch), "no");
        assert!(!launch.desktop);
        // On demand: a spot interruption would lose the build.
        assert!(!launch.spot);
        assert_eq!((launch.os, launch.gpui, launch.instance_type), (Os::Windows, true, None));
        assert_eq!((launch.image.id.as_str(), launch.purpose), ("ami-1", "M1-06"));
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

    #[test]
    fn the_kept_list_is_one_block_with_the_commit_first() {
        let block = format!(
            "{}\n\ncommit {COMMIT}\n{A}  console.exe\n{}\n",
            scripts::KEPT_BEGIN,
            scripts::KEPT_END
        );
        let output = format!("noise\r\n{}", block.replace("\n\n", "\n").replace('\n', "\r\n"));
        let list = parse_kept(&output).unwrap();
        assert_eq!(list.commit, COMMIT);
        assert_eq!(list.entries, [Entry { sha256: A.into(), path: "console.exe".into() }]);
        let begin = scripts::KEPT_BEGIN;
        let end = scripts::KEPT_END;
        for bad in [
            // Cut off (SSM keeps the first 24,000 characters), twice, out of order, no commit.
            format!("{begin}\ncommit {COMMIT}\n{A}  console.exe\n"),
            format!(
                "{begin}\ncommit {COMMIT}\n{A}  a.exe\n{end}\n{begin}\ncommit {COMMIT}\n{A}  b.exe\n{end}\n"
            ),
            format!("{end}\ncommit {COMMIT}\n{A}  console.exe\n{begin}\n"),
            format!("{begin}\n{A}  console.exe\n{end}\n"),
            format!("{begin}\ncommit {}\n{A}  console.exe\n{end}\n", &COMMIT[..12]),
            format!("{begin}\ncommit {COMMIT}\n{end}\n"),
        ] {
            assert!(parse_kept(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_listing_holds_plain_keys_within_the_limits() {
        let prefix = "results/r/package/";
        let etag = "\"0123456789abcdef0123456789abcdef\"";
        let object = |key: &str, size: u64| json!({"Key": key, "Size": size, "ETag": etag});
        let ok = json!({"Contents": [object("results/r/package/console.exe", 10), object("results/r/package/conpty/1/x64/conpty.dll", 5)]});
        let objects = parse_listing(&ok, prefix).unwrap();
        let listed = |path: &str, size: u64| Listed { path: path.into(), size, etag: etag.into() };
        assert_eq!(objects, [listed("console.exe", 10), listed("conpty/1/x64/conpty.dll", 5)]);
        // ETags: quoted hex, a multipart one with its part count; nothing else.
        assert!(plain_etag("\"0123abcd-12\""));
        for bad_tag in
            ["0123abcd", "\"\"", "\"xyz\"", "\"0123abcd-\"", "\"0123\" --x", "\"ab\"cd\""]
        {
            assert!(!plain_etag(bad_tag), "{bad_tag}");
            let value =
                json!({"Contents": [{"Key": "results/r/package/a", "Size": 1, "ETag": bad_tag}]});
            assert!(parse_listing(&value, prefix).is_err(), "{bad_tag}");
        }
        assert!(
            parse_listing(
                &json!({"Contents": [{"Key": "results/r/package/a", "Size": 1}]}),
                prefix
            )
            .is_err(),
            "an object without an ETag"
        );
        for bad in [
            json!({"Contents": []}),
            json!({}),
            json!({"Contents": [object("results/r/package/console.exe", 1)], "NextToken": "x"}),
            json!({"Contents": [object("results/r/package/../x", 1)]}),
            json!({"Contents": [object("results/other/package/x", 1)]}),
            json!({"Contents": [object("results/r/package/a//b", 1)]}),
            json!({"Contents": [object("results/r/package/a", 1), object("results/r/package/A", 1)]}),
            json!({"Contents": [object("results/r/package/big", MAX_BYTES + 1)]}),
        ] {
            assert!(parse_listing(&bad, prefix).is_err(), "{bad}");
        }
        let many: Vec<Value> =
            (0..=MAX_FILES).map(|n| object(&format!("results/r/package/f{n}"), 1)).collect();
        assert!(parse_listing(&json!({ "Contents": many }), prefix).is_err());
        let entries = vec![Entry { sha256: A.into(), path: "console.exe".into() }];
        assert!(same_files(&objects, &entries).is_err(), "the bucket holds more than the list");
        assert!(same_files(&objects[..1], &entries).is_ok());
    }

    /// A downloaded package with stand-ins for the pinned files, and the pins that fit them.
    struct Fixture {
        root: tempfile::TempDir,
        entries: Vec<Entry>,
        allowed: Allowed,
    }

    impl Fixture {
        fn partial(&self) -> std::path::PathBuf {
            self.root.path().join(".r.partial")
        }
        fn target(&self) -> std::path::PathBuf {
            self.root.path().join("r")
        }
        fn take(&self) -> anyhow::Result<()> {
            let taken = Taken { readme: "notes\n", installed: 7 };
            take_package(&self.partial(), &self.target(), &self.entries, &self.allowed, &taken)
        }
    }

    fn fixture() -> Fixture {
        let root = tempfile::tempdir().unwrap();
        let partial = root.path().join(".r.partial");
        let conpty = package::conpty_dir().replace('\\', "/");
        let mut files: Vec<(String, Vec<u8>)> =
            package::PROGRAMS.iter().map(|p| (p.to_string(), p.as_bytes().to_vec())).collect();
        files.push((format!("{conpty}/conpty.dll"), b"dll".to_vec()));
        files.push((format!("{conpty}/OpenConsole.exe"), b"host".to_vec()));
        files.push(("vcruntime140.dll".to_string(), b"runtime".to_vec()));
        let mut entries = Vec::new();
        for (path, bytes) in &files {
            let file = partial.join(path);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, bytes).unwrap();
            entries.push(Entry { sha256: sha256_file(&file).unwrap(), path: path.clone() });
        }
        let sha = |path: &str| entries.iter().find(|e| e.path == path).unwrap().sha256.clone();
        let allowed = Allowed {
            conpty: vec![
                (format!("{conpty}/conpty.dll"), sha(&format!("{conpty}/conpty.dll"))),
                (format!("{conpty}/OpenConsole.exe"), sha(&format!("{conpty}/OpenConsole.exe"))),
            ],
            runtime: vec![("vcruntime140.dll".to_string(), sha("vcruntime140.dll"))],
        };
        Fixture { root, entries, allowed }
    }

    /// Nothing of a refused package is left, and nothing is at the final path.
    fn assert_refused(fixture: &Fixture, expected: &str) {
        let error = fixture.take().unwrap_err().to_string();
        assert!(error.contains(expected), "{error}");
        assert!(!fixture.partial().exists(), "the partial folder is deleted");
        assert!(!fixture.target().exists(), "nothing at the final path");
    }

    #[test]
    fn a_checked_package_is_renamed_with_its_list_and_notes() {
        let fixture = fixture();
        fixture.take().unwrap();
        assert!(!fixture.partial().exists());
        let target = fixture.target();
        let list = fs::read_to_string(target.join(package::MANIFEST)).unwrap();
        assert_eq!(parse_manifest(&list).unwrap(), fixture.entries);
        assert_eq!(fs::read_to_string(target.join(README)).unwrap(), "notes\n");
        assert_eq!(fs::read_to_string(target.join(BUILD_MARKER)).unwrap(), build_marker(7));
        // The real pins are the ConPTY pins and the pinned runtime.
        let pinned = Allowed::pinned();
        assert_eq!(pinned.conpty[0].1, console_pty::pin::X64.dll_sha256);
        assert!(pinned.runtime.iter().any(|(name, _)| name == "vcruntime140.dll"));
    }

    #[test]
    fn a_failed_check_removes_everything() {
        let changed = fixture();
        fs::write(changed.partial().join("console.exe"), b"changed").unwrap();
        assert_refused(&changed, "console.exe: SHA-256");
        let extra = fixture();
        fs::write(extra.partial().join("extra.dll"), b"x").unwrap();
        assert_refused(&extra, "not listed [\"extra.dll\"]");
        let missing = fixture();
        fs::remove_file(missing.partial().join("consoled.exe")).unwrap();
        assert_refused(&missing, "missing [\"consoled.exe\"]");
        // A file the list names that a package may not hold, consistent hashes or not.
        let mut foreign = fixture();
        fs::write(foreign.partial().join("evil.dll"), b"x").unwrap();
        let sha = sha256_file(&foreign.partial().join("evil.dll")).unwrap();
        foreign.entries.push(Entry { sha256: sha, path: "evil.dll".into() });
        assert_refused(&foreign, "evil.dll is not a file a trial package may hold");
        // A runtime library or ConPTY file whose listed hash is not the pinned one.
        let mut unpinned = fixture();
        unpinned.allowed.runtime[0].1 = A.into();
        assert_refused(&unpinned, "not the pinned");
        let mut no_pair = fixture();
        let conpty_host = no_pair.allowed.conpty[1].0.clone();
        fs::remove_file(no_pair.partial().join(&conpty_host)).unwrap();
        no_pair.entries.retain(|e| e.path != conpty_host);
        assert_refused(&no_pair, &format!("the package has no {conpty_host}"));
    }

    #[test]
    fn links_in_a_package_are_refused_and_not_followed_when_it_is_deleted() {
        let fixture = fixture();
        // Outside the package: what a link points at must survive the deletion.
        let outside = fixture.root.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("keep.txt"), b"keep").unwrap();
        let link = fixture.partial().join("linked");
        // Any user can make one (a junction on Windows), so the check is always exercised.
        assert!(make_dir_link(&outside, &link), "no directory link could be made");
        assert_refused(&fixture, "is a link");
        assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
        // A file link (where this user may make one).
        let fixture = self::fixture();
        let target = fixture.root.path().join("outside.txt");
        fs::write(&target, b"keep").unwrap();
        if make_file_link(&target, &fixture.partial().join("console-link.exe")) {
            assert_refused(&fixture, "is a link");
            assert_eq!(fs::read(&target).unwrap(), b"keep");
        } else {
            eprintln!("SKIP: this user may not make a file link");
        }
    }

    /// A directory link: a junction on Windows (any user may make one), a symbolic link on
    /// unix. Returns whether it was made.
    #[cfg(windows)]
    fn make_dir_link(target: &Path, link: &Path) -> bool {
        Command::new(r"C:\Windows\System32\cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|out| out.status.success())
            && link.exists()
    }

    #[cfg(unix)]
    fn make_dir_link(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    /// A symbolic link to a file (Windows: needs the privilege or developer mode).
    #[cfg(windows)]
    fn make_file_link(target: &Path, link: &Path) -> bool {
        std::os::windows::fs::symlink_file(target, link).is_ok()
    }

    #[cfg(unix)]
    fn make_file_link(target: &Path, link: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[test]
    fn the_notes_give_the_trial_channel_line_and_say_what_any_other_start_does() {
        let entries = vec![
            Entry { sha256: A.into(), path: "console.exe".into() },
            Entry { sha256: A.into(), path: "vcruntime140.dll".into() },
        ];
        let notes = Notes {
            run_id: "20261119-101500-ab12",
            commit: COMMIT,
            subject: "a change",
            built_at: 1_794_769_445,
            dir: Path::new(r"C:\Users\x\AppData\Local\console-dev\try\20261119-101500-ab12"),
            data_dir: Path::new(r"C:\Users\x\AppData\Local\console-dev\try\data"),
            entries: &entries,
        };
        let text = readme(&notes);
        let dir_text = r"C:\Users\x\AppData\Local\console-dev\try\20261119-101500-ab12";
        let data_text = r"C:\Users\x\AppData\Local\console-dev\try\data";
        assert!(text.starts_with("Console trial build 20261119-101500-ab12\n"));
        assert!(text.contains(&format!("commit {COMMIT} (\"a change\")")));
        assert!(text.contains("2026-11-15T19:04:05Z"));
        assert!(text.contains(&format!(
            "  & '{dir_text}\\console.exe' --channel try --data-dir '{data_text}'\n"
        )));
        assert!(text.contains("Only this line uses the release channel of the trial builds, try"));
        assert!(text.contains("Every trial build started this way shares"));
        assert!(text.contains("takes over the shell sessions that are still running"));
        assert!(
            text.contains("removes the folders\n  of older trial builds that nothing runs from")
        );
        assert!(text.contains("  console-build      marks this folder as one build of Console"));
        assert!(text.contains("(a\n  double-click on console.exe"));
        assert!(
            text.contains(
                "runs on the stable channel\n  with Console's default per-user data folder"
            )
        );
        assert!(text.contains(&format!("$_.Path.StartsWith('{dir_text}\\', 'OrdinalIgnoreCase')")));
        assert!(text.contains("| Stop-Process\n"));
        assert!(text.contains("  vcruntime140.dll   Microsoft Visual C++ runtime library"));
        assert!(text.contains("delete this folder"));
        // A quote in the folder's name cannot end the PowerShell string it is in.
        let quoted = Notes { dir: Path::new(r"C:\Users\o'neil\try\r"), ..notes };
        assert!(readme(&quoted).contains(r"& 'C:\Users\o''neil\try\r\console.exe'"));
    }
}
