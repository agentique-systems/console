//! Profile, region, and budget name: `--profile`/`--region`, then `AWS_PROFILE`/`AWS_REGION`,
//! then `.console-dev/remote.toml` in the **main** checkout, so that every worktree shares one
//! setting. Nothing account-specific lives in the repository.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, bail};

/// The budget `remote cost` reads and the launch guard enforces, unless `remote.toml` names
/// another one.
pub const DEFAULT_BUDGET: &str = "console-build-farm";

/// Resolved settings.
#[derive(Debug, PartialEq, Eq)]
pub struct Settings {
    /// AWS CLI profile.
    pub profile: String,
    /// AWS region.
    pub region: String,
    /// Budget name.
    pub budget: String,
    /// `.console-dev/` of the main checkout.
    pub dev_dir: PathBuf,
}

/// The optional keys of `remote.toml`.
#[derive(Debug, Default, PartialEq, Eq)]
struct FileSettings {
    profile: Option<String>,
    region: Option<String>,
    budget: Option<String>,
}

/// Loads the settings for the checkout at `root`.
pub fn load(
    root: &Path,
    profile: Option<String>,
    region: Option<String>,
) -> anyhow::Result<Settings> {
    let dev_dir = main_checkout(root)?.join(".console-dev");
    let file_path = dev_dir.join("remote.toml");
    let file = match std::fs::read_to_string(&file_path) {
        Ok(text) => parse_file(&text).with_context(|| format!("{}", file_path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => FileSettings::default(),
        Err(error) => return Err(error).with_context(|| format!("{}", file_path.display())),
    };
    let env = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    let profile = first([profile, env("AWS_PROFILE"), file.profile]);
    let region = first([region, env("AWS_REGION"), file.region]);
    let (Some(profile), Some(region)) = (profile, region) else {
        bail!(
            "no AWS profile or region configured. Pass --profile and --region, set AWS_PROFILE \
             and AWS_REGION, or create {} with:\n    profile = \"<profile name>\"\n    region = \
             \"<region>\"",
            file_path.display()
        );
    };
    let budget = file.budget.unwrap_or_else(|| DEFAULT_BUDGET.to_string());
    Ok(Settings { profile, region, budget, dev_dir })
}

/// The main checkout of the repository that contains `root` (the parent of the common git
/// directory, as `scripts/cargo-slot.ps1` finds it).
pub fn main_checkout(root: &Path) -> anyhow::Result<PathBuf> {
    let output = Command::new("git")
        .current_dir(root)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!("git rev-parse --git-common-dir failed in {}", root.display());
    }
    let common = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    common.parent().map(Path::to_path_buf).context("git common dir has no parent")
}

/// The first value in precedence order: flag, environment, settings file.
fn first(candidates: [Option<String>; 3]) -> Option<String> {
    candidates.into_iter().flatten().next()
}

fn parse_file(text: &str) -> anyhow::Result<FileSettings> {
    let table: toml::Table = text.parse()?;
    let mut settings = FileSettings::default();
    for (key, value) in table {
        let Some(text) = value.as_str() else { bail!("`{key}` must be a string") };
        let text = Some(text.to_string());
        match key.as_str() {
            "profile" => settings.profile = text,
            "region" => settings.region = text,
            "budget" => settings.budget = text,
            _ => bail!("unknown key `{key}` (known: profile, region, budget)"),
        }
    }
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_win_over_the_environment_which_wins_over_the_file() {
        let s = |v: &str| Some(v.to_string());
        assert_eq!(first([s("flag"), s("env"), s("file")]), s("flag"));
        assert_eq!(first([None, s("env"), s("file")]), s("env"));
        assert_eq!(first([None, None, s("file")]), s("file"));
        assert_eq!(first([None, None, None]), None);
    }

    #[test]
    fn the_settings_file_has_three_optional_string_keys() {
        let parsed = parse_file("profile = \"lab\"\nregion = \"eu-north-1\"\n").unwrap();
        assert_eq!(
            parsed,
            FileSettings {
                profile: Some("lab".into()),
                region: Some("eu-north-1".into()),
                budget: None
            }
        );
        assert_eq!(parse_file("").unwrap(), FileSettings::default());
        assert!(parse_file("profile = 3").is_err());
        assert!(parse_file("profiel = \"x\"").is_err());
        assert!(parse_file("budget = \"b\"").unwrap().budget.is_some());
    }
}
