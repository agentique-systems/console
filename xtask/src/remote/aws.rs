//! The AWS CLI v2 as a subprocess: discovery, invocation, and error classification.
//!
//! Every call adds `--profile`, `--region`, `--output json`, and `--no-cli-pager`, closes
//! stdin, and returns the parsed JSON. A failed call becomes an [`AwsError`] whose
//! [`ErrorKind`] is read from the CLI's message. After the first "SSO session expired" error the
//! value refuses every further call without starting the CLI: the tool stops using AWS and the
//! caller prints the login command.

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

/// The AWS CLI bound to one profile and region.
pub struct Aws {
    cli: PathBuf,
    profile: String,
    region: String,
    expired: Cell<bool>,
}

/// What kind of failure an AWS CLI call reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// The SSO session (or the temporary credentials) expired or never existed: log in again.
    ExpiredToken,
    /// The resource does not exist.
    NotFound,
    /// The resource already exists.
    AlreadyExists,
    /// A conditional request failed (HTTP 412, or a concurrent conditional write).
    PreconditionFailed,
    /// EC2 has no capacity (or quota) for this instance type, market, or zone.
    Capacity,
    /// Anything else.
    Other,
}

/// A failed AWS CLI call.
#[derive(Debug)]
pub struct AwsError {
    /// The classification of the failure.
    pub kind: ErrorKind,
    /// The operation and the CLI's message.
    pub detail: String,
}

impl fmt::Display for AwsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for AwsError {}

impl Aws {
    /// Binds the CLI at `cli` to `profile` and `region`.
    pub fn new(cli: PathBuf, profile: String, region: String) -> Aws {
        Aws { cli, profile, region, expired: Cell::new(false) }
    }

    /// The same CLI and profile in another region (a service with a fixed endpoint, such as the
    /// Price List API). An expired session stays expired.
    pub fn in_region(&self, region: &str) -> Aws {
        Aws {
            cli: self.cli.clone(),
            profile: self.profile.clone(),
            region: region.to_string(),
            expired: Cell::new(self.expired.get()),
        }
    }

    /// Runs `aws <args>` and parses its JSON output (`Value::Null` for empty output).
    pub fn json<I, S>(&self, args: I) -> Result<Value, AwsError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args.into_iter().map(|a| a.as_ref().to_os_string()).collect();
        let operation = args.iter().take(2).map(|a| a.to_string_lossy()).collect::<Vec<_>>();
        let operation = operation.join(" ");
        if self.expired.get() {
            return Err(self.expired_error());
        }
        let output = Command::new(&self.cli)
            .args(["--profile", &self.profile, "--region", &self.region])
            .args(["--output", "json", "--no-cli-pager"])
            .args(&args)
            .env("AWS_PAGER", "")
            .env("AWS_CLI_AUTO_PROMPT", "off")
            // The CLI is a Python program: without UTF-8 mode it encodes its output in the
            // console code page on Windows and fails on any other character (log events).
            .env("PYTHONUTF8", "1")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| AwsError {
                kind: ErrorKind::Other,
                detail: format!("cannot start {}: {error}", self.cli.display()),
            })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let kind = classify(&stderr);
            if kind == ErrorKind::ExpiredToken {
                self.expired.set(true);
                return Err(self.expired_error());
            }
            return Err(AwsError { kind, detail: format!("aws {operation}: {}", stderr.trim()) });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        if stdout.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&stdout).map_err(|error| AwsError {
            kind: ErrorKind::Other,
            detail: format!("aws {operation}: output is not JSON: {error}"),
        })
    }

    fn expired_error(&self) -> AwsError {
        AwsError {
            kind: ErrorKind::ExpiredToken,
            detail: format!(
                "the AWS SSO session of profile `{p}` has expired; stopped using AWS. \
                 Log in yourself and retry:\n    aws sso login --profile {p}",
                p = self.profile
            ),
        }
    }
}

/// True when `error` is (or wraps) an expired SSO session: the one failure that must stop
/// everything instead of being retried or tolerated.
pub fn is_expired(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AwsError>().is_some_and(|e| e.kind == ErrorKind::ExpiredToken)
}

/// Classifies a failure from the CLI's standard error.
///
/// API errors carry their code as `An error occurred (<Code>)`; SSO problems are reported by
/// the CLI itself before any API call, so they are recognised by their message.
pub fn classify(stderr: &str) -> ErrorKind {
    let lower = stderr.to_ascii_lowercase();
    let sso_expired = [
        "token has expired",
        "sso session associated with this profile has expired",
        "error loading sso token",
        "the sso session has expired",
    ];
    if sso_expired.iter().any(|text| lower.contains(text)) {
        return ErrorKind::ExpiredToken;
    }
    let code = stderr
        .split("An error occurred (")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .unwrap_or("");
    match code {
        "ExpiredToken" | "ExpiredTokenException" => ErrorKind::ExpiredToken,
        "PreconditionFailed" | "412" | "ConditionalRequestConflict" => {
            ErrorKind::PreconditionFailed
        }
        "InsufficientInstanceCapacity"
        | "InsufficientCapacity"
        | "SpotMaxPriceTooLow"
        | "MaxSpotInstanceCountExceeded"
        | "VcpuLimitExceeded"
        | "Unsupported"
        | "InsufficientFreeAddressesInSubnet" => ErrorKind::Capacity,
        "404" | "InvocationDoesNotExist" | "ParameterNotFound" | "ResourceNotFoundException" => {
            ErrorKind::NotFound
        }
        "BucketAlreadyOwnedByYou" | "ResourceAlreadyExistsException" | "EntityAlreadyExists" => {
            ErrorKind::AlreadyExists
        }
        _ if code.starts_with("NoSuch") || code.ends_with("NotFound") => ErrorKind::NotFound,
        _ if code.ends_with("NotFoundError") => ErrorKind::NotFound,
        _ if code.ends_with(".Duplicate") || code.contains("AlreadyExists") => {
            ErrorKind::AlreadyExists
        }
        _ => ErrorKind::Other,
    }
}

/// Finds the AWS CLI: `PATH`, then `CONSOLE_AWS_CLI`, then the standard install locations.
pub fn find_cli() -> Option<PathBuf> {
    let exe = format!("aws{}", std::env::consts::EXE_SUFFIX);
    let mut standard = Vec::new();
    if std::env::consts::OS == "windows" {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            standard.push(PathBuf::from(local).join(r"Programs\Amazon\AWSCLIV2\aws.exe"));
        }
        for var in ["ProgramFiles", "ProgramW6432"] {
            if let Some(dir) = std::env::var_os(var) {
                standard.push(PathBuf::from(dir).join(r"Amazon\AWSCLIV2\aws.exe"));
            }
        }
    } else {
        standard.push(PathBuf::from("/usr/local/bin/aws"));
        standard.push(PathBuf::from("/opt/homebrew/bin/aws"));
    }
    locate(
        std::env::var_os("PATH").as_deref(),
        &exe,
        std::env::var_os("CONSOLE_AWS_CLI").map(PathBuf::from),
        &standard,
        |path| path.is_file(),
    )
}

/// The search order of [`find_cli`], with the file system passed in for tests.
fn locate(
    path_var: Option<&OsStr>,
    exe: &str,
    explicit: Option<PathBuf>,
    standard: &[PathBuf],
    exists: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let on_path = path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        .map(|dir| dir.join(exe))
        .find(|candidate| exists(candidate));
    on_path
        .or_else(|| explicit.filter(|path| exists(path)))
        .or_else(|| standard.iter().find(|path| exists(path)).cloned())
}

/// The string at a JSON pointer, for example `/Instances/0/InstanceId`.
pub fn str_at<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer).and_then(Value::as_str)
}

/// The array at a JSON pointer, or an empty slice.
pub fn array_at<'a>(value: &'a Value, pointer: &str) -> &'a [Value] {
    value.pointer(pointer).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

/// The value of tag `key` in an EC2-style `Tags: [{Key, Value}]` list of `resource`.
pub fn tag<'a>(resource: &'a Value, key: &str) -> Option<&'a str> {
    array_at(resource, "/Tags")
        .iter()
        .find(|t| t.get("Key").and_then(Value::as_str) == Some(key))
        .and_then(|t| t.get("Value").and_then(Value::as_str))
}

/// A temporary file passed to the CLI as `file://<path>`; deleted when dropped.
pub struct ArgFile {
    path: tempfile::TempPath,
}

impl ArgFile {
    /// Writes `contents` to a new temporary file.
    pub fn new(contents: &str) -> anyhow::Result<ArgFile> {
        use std::io::Write as _;
        let mut file = tempfile::Builder::new().prefix("console-remote-").tempfile()?;
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        Ok(ArgFile { path: file.into_temp_path() })
    }

    /// The `file://` argument for the CLI.
    pub fn uri(&self) -> String {
        format!("file://{}", self.path.display())
    }

    /// The plain path (for arguments such as `--body` that take a path).
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expired_sso_sessions_are_recognised_in_every_wording() {
        for text in [
            "Error when retrieving token from sso: Token has expired and refresh failed",
            "The SSO session associated with this profile has expired or is otherwise invalid. \
             To refresh this SSO session run aws sso login with the corresponding profile.",
            "Error loading SSO Token: Token for my-sso does not exist",
            "An error occurred (ExpiredToken) when calling the GetCallerIdentity operation: \
             The security token included in the request is expired",
            "An error occurred (ExpiredTokenException) when calling the DescribeBudget operation",
        ] {
            assert_eq!(classify(text), ErrorKind::ExpiredToken, "{text}");
        }
    }

    #[test]
    fn api_error_codes_are_classified() {
        let cases = [
            ("(InsufficientInstanceCapacity) when calling the RunInstances", ErrorKind::Capacity),
            ("(SpotMaxPriceTooLow) when calling", ErrorKind::Capacity),
            ("(VcpuLimitExceeded) when calling", ErrorKind::Capacity),
            ("(Unsupported) when calling the RunInstances", ErrorKind::Capacity),
            ("(NoSuchEntity) when calling the GetRole", ErrorKind::NotFound),
            ("(NoSuchBucket) when calling", ErrorKind::NotFound),
            ("(404) when calling the HeadBucket operation: Not Found", ErrorKind::NotFound),
            ("(InvalidInstanceID.NotFound) when calling", ErrorKind::NotFound),
            ("(InvocationDoesNotExist) when calling", ErrorKind::NotFound),
            ("(ServerSideEncryptionConfigurationNotFoundError) when", ErrorKind::NotFound),
            ("(EntityAlreadyExists) when calling the CreateRole", ErrorKind::AlreadyExists),
            ("(InvalidGroup.Duplicate) when calling", ErrorKind::AlreadyExists),
            ("(ResourceAlreadyExistsException) when calling", ErrorKind::AlreadyExists),
            ("(PreconditionFailed) when calling the PutObject", ErrorKind::PreconditionFailed),
            ("(ConditionalRequestConflict) when calling", ErrorKind::PreconditionFailed),
            ("(412) when calling the HeadObject operation", ErrorKind::PreconditionFailed),
            ("(AccessDenied) when calling the PutObject", ErrorKind::Other),
            ("Could not connect to the endpoint URL", ErrorKind::Other),
        ];
        for (code, kind) in cases {
            let text = format!("\naws: [ERROR]: An error occurred {code} operation: x\n");
            assert_eq!(classify(&text), kind, "{code}");
        }
    }

    #[test]
    fn the_cli_is_found_on_path_first_then_the_override_then_standard_places() {
        let dir_a = PathBuf::from("a");
        let dir_b = PathBuf::from("b");
        let path_var = std::env::join_paths([&dir_a, &dir_b]).unwrap();
        let in_b = dir_b.join("aws");
        let explicit = PathBuf::from("x/aws");
        let standard = [PathBuf::from("s/aws")];

        let all = |p: &Path| p == in_b || p == explicit || p == standard[0];
        let found = locate(Some(&path_var), "aws", Some(explicit.clone()), &standard, all);
        assert_eq!(found, Some(in_b.clone()));

        let no_path = |p: &Path| p == explicit || p == standard[0];
        let found = locate(Some(&path_var), "aws", Some(explicit.clone()), &standard, no_path);
        assert_eq!(found, Some(explicit.clone()));

        let only_standard = |p: &Path| p == standard[0];
        let found = locate(None, "aws", Some(explicit.clone()), &standard, only_standard);
        assert_eq!(found, Some(standard[0].clone()));

        assert_eq!(locate(None, "aws", None, &standard, |_| false), None);
    }

    #[test]
    fn tags_are_read_from_ec2_style_lists() {
        let resource = serde_json::json!({
            "Tags": [{"Key": "Project", "Value": "console"}, {"Key": "Purpose", "Value": "ami"}]
        });
        assert_eq!(tag(&resource, "Purpose"), Some("ami"));
        assert_eq!(tag(&resource, "Owner"), None);
        assert_eq!(tag(&serde_json::json!({}), "Project"), None);
    }
}
