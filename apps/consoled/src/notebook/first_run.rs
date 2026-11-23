//! The first run (spec §18 Scenario A, §10.6 "Profiles are auto-detected on first run"): when
//! the GUI connects and the store holds no workspace and no profile, the daemon stores the
//! detected profiles and creates a default workspace with one view whose one pane shows a
//! notebook surface, and starts that surface's kernel from the default profile (Windows:
//! PowerShell 7, else Windows PowerShell; Linux and macOS: the login shell), which it keeps as
//! the default profile. Profiles are detected again on demand (client 2.3 `detect_profiles`,
//! [`Notebook::profiles_detected`]).
//!
//! The integration level of a profile follows ADR-102 and the M1 plan: PowerShell, bash, and
//! zsh on the host run at Full level; Git Bash, MSYS2, and cmd at Prompt level; fish on a POSIX
//! host at Prompt level; any other program at Raw level. fish has a Full-level kernel, but it
//! cannot keep the kernel channel from every program fish starts (command substitutions and
//! the handlers fish calls itself inherit its descriptors; K.md "M3-05"), so it is not adopted
//! (spec §13.6), and fish runs at Prompt level (spec §4.2: "shells where Full fails Spike K";
//! `console-kernel`'s `prompt.fish`). fish on Windows (an MSYS2 or Cygwin build) has no
//! integration there: Raw. A WSL2 distribution is a profile at Full level whose program is left
//! empty: its user's default shell, found inside it (spec §6.10).

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{DocumentId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelLevel, LaunchSpec, Profile};
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_platform::profiles::{DetectedProfile, Detection, HostOs, ProfileSource, ShellFamily};
use console_protocol::client::{DetectedProfiles, MAX_DETECTED_PROFILES};

use super::{Notebook, Now, Plan};
use crate::storage::Write;

/// The name of the workspace the first run creates.
pub const WORKSPACE_NAME: &str = "Default";

/// The name of its view.
pub const VIEW_NAME: &str = "Main";

/// The integration level Console runs a detected shell at (spec §4.2, ADR-102). A WSL2
/// distribution runs at Full level (spec §6.10): its user's shell is found inside it, and the
/// session host falls back to Raw for a shell without a plan or without the agent.
#[must_use]
pub fn level_of(profile: &DetectedProfile) -> KernelLevel {
    if profile.source == ProfileSource::Wsl {
        return KernelLevel::Full;
    }
    match (profile.family, profile.source) {
        (ShellFamily::Pwsh | ShellFamily::WindowsPowerShell, _) => KernelLevel::Full,
        (ShellFamily::Bash, ProfileSource::GitBash | ProfileSource::Msys2) => KernelLevel::Prompt,
        // bash on Windows outside Git for Windows and MSYS2 is WSL's launcher.
        (ShellFamily::Bash | ShellFamily::Zsh, ProfileSource::HostShell)
            if HostOs::current() != HostOs::Windows =>
        {
            KernelLevel::Full
        }
        (ShellFamily::Fish, ProfileSource::HostShell) if HostOs::current() != HostOs::Windows => {
            KernelLevel::Prompt
        }
        (ShellFamily::Cmd | ShellFamily::Bash | ShellFamily::Zsh, _) => KernelLevel::Prompt,
        (ShellFamily::Fish | ShellFamily::Other, _) => KernelLevel::Raw,
    }
}

/// The profile Console stores for a detected shell, or for a WSL2 distribution ("Ubuntu
/// (WSL)": its user's default shell, found inside it, spec §6.10); `None` for one it cannot
/// start (a host profile without a program).
#[must_use]
pub fn profile_of(detected: &DetectedProfile) -> Option<Profile> {
    let wsl = matches!(detected.launch.env, ExecEnv::Wsl { .. });
    if detected.launch.program.is_empty() && !wsl {
        return None;
    }
    let launch = LaunchSpec {
        env: detected.launch.env.clone(),
        program: detected.launch.program.clone(),
        args: detected.launch.args.clone(),
        cwd: None,
        env_overrides: detected.launch.env_overrides.clone(),
        level: level_of(detected),
    };
    let profile = Profile { id: ProfileId::new(), name: detected.name.clone(), launch };
    profile.validate().is_ok().then_some(profile)
}

impl Notebook {
    /// Profiles detected again on demand (spec §10.6 "auto-detected on first run and on demand",
    /// client 2.3 `detect_profiles`). A detected shell is the profile stored with its detection ID
    /// (`host:pwsh`, [`Notebook::detected`]); a profile stored without one (before the daemon
    /// kept them) is matched by its name once and then gets it. A matched profile is updated
    /// when its launch changed; any other detected shell becomes a new profile. Nothing is
    /// deleted: a profile no longer found stays, because surfaces refer to it. With no default
    /// profile yet, the detection's default becomes it. Returns the IDs added and changed (at
    /// most `client::MAX_DETECTED_PROFILES` each) and the plan that stores them.
    pub fn profiles_detected(&mut self, detection: &Detection) -> (DetectedProfiles, Plan) {
        let mut plan = Plan::default();
        let mut detected = DetectedProfiles::default();
        let mut default = None;
        for found in detection.profiles.iter().filter(|p| !p.hidden) {
            let Some(profile) = profile_of(found) else { continue };
            let by_id = self.detected.iter().find(|(_, id)| **id == found.id).map(|(p, _)| *p);
            let known = by_id
                .or_else(|| {
                    self.profiles
                        .values()
                        .find(|p| p.name == profile.name && !self.detected.contains_key(&p.id))
                        .map(|p| p.id)
                })
                .and_then(|id| self.profiles.get(&id));
            let profile = match known {
                Some(known) if known.launch == profile.launch => known.clone(),
                Some(known) if detected.changed.len() < MAX_DETECTED_PROFILES => {
                    detected.changed.push(known.id);
                    let changed = Profile { id: known.id, ..profile };
                    plan.write(Write::Profile(changed.clone()));
                    changed
                }
                None if detected.added.len() < MAX_DETECTED_PROFILES => {
                    detected.added.push(profile.id);
                    plan.write(Write::Profile(profile.clone()));
                    profile
                }
                _ => continue,
            };
            if detection.default_id.as_deref() == Some(found.id.as_str()) {
                default = Some(profile.id);
            }
            self.record_detected(&mut plan, profile.id, &found.id);
            self.profiles.insert(profile.id, profile);
        }
        if self.default_profile.is_none()
            && let Some(default) = default
        {
            self.default_profile = Some(default);
            plan.write(Write::DefaultProfile(Some(default)));
        }
        (detected, plan)
    }

    /// Records `detected` as the detection ID of `profile`, after the write that stores it, unless
    /// it is recorded already or is no valid ID (1 to 256 bytes).
    fn record_detected(&mut self, plan: &mut Plan, profile: ProfileId, detected: &str) {
        if self.detected.get(&profile).map(String::as_str) == Some(detected)
            || detected.is_empty()
            || detected.len() > 256
        {
            return;
        }
        self.detected.insert(profile, detected.to_owned());
        plan.write(Write::ProfileDetected(profile, detected.to_owned()));
    }
    /// Whether the store holds neither a workspace nor a profile yet: the first run is due. It
    /// stores the detected profiles, so a user who deleted every workspace (spec §3.10) does not
    /// get the default workspace again, nor the profiles twice.
    #[must_use]
    pub fn needs_first_run(&self) -> bool {
        self.workspaces.is_empty() && self.profiles.is_empty()
    }

    /// The first run (see the module documentation). Does nothing when a workspace exists, or
    /// when no shell was detected (logged).
    pub fn first_run(&mut self, detection: &Detection, now: Now) -> Plan {
        let mut plan = Plan::default();
        if !self.needs_first_run() {
            return plan;
        }
        let mut default = None;
        for detected in detection.profiles.iter().filter(|p| !p.hidden) {
            let Some(profile) = profile_of(detected) else { continue };
            if detection.default_id.as_deref() == Some(detected.id.as_str()) {
                default = Some(profile.id);
            }
            plan.write(Write::Profile(profile.clone()));
            self.record_detected(&mut plan, profile.id, &detected.id);
            self.profiles.insert(profile.id, profile);
        }
        let Some(default) = default.or_else(|| self.profiles.keys().next().copied()) else {
            tracing::warn!("no shell was detected: no default workspace is created");
            return plan;
        };
        // The profile that opens by default (spec §10.6), kept until the user picks another.
        self.default_profile = Some(default);
        plan.write(Write::DefaultProfile(Some(default)));
        let Some(name) = self.profiles.get(&default).map(|p| p.name.clone()) else { return plan };
        let Ok(surface) = Surface::new(SurfaceId::new(), name, DocumentId::new(), default) else {
            tracing::warn!("the default profile's name is not a valid surface title");
            return plan;
        };
        let Ok(mut workspace) =
            Workspace::new(WorkspaceId::new(), WORKSPACE_NAME.into(), Vec::new())
        else {
            return plan;
        };
        let layout = Some(LayoutNode::single(Pane::new(surface.id)));
        let Ok(view) = View::new(ViewId::new(), workspace.id, VIEW_NAME.into(), layout) else {
            return plan;
        };
        plan.write(Write::InsertSurface(surface.clone()));
        plan.write(Write::InsertWorkspace(workspace.clone()));
        plan.write(Write::InsertView(view.clone()));
        // The store keeps a workspace's views as rows of their own (its revision does not
        // change when one is added), and so does the copy in memory.
        workspace.views.push(view.id);
        self.documents.insert(surface.document, Document::new(surface.document, surface.id));
        let surface_id = surface.id;
        self.surfaces.insert(surface.id, surface);
        self.views.insert(view.id, view);
        self.workspaces.insert(workspace.id, workspace);
        match self.start_kernel(surface_id, self.tunables.default_size, None, now) {
            Ok((_, started)) => plan.extend(started),
            Err(error) => tracing::warn!(%error, "the first kernel could not be started"),
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use console_domain::kernel::KernelLevel;
    use console_platform::profiles::{DetectedProfile, HostOs, ProfileSource, ShellFamily};

    use super::level_of;

    fn detected(family: ShellFamily, source: ProfileSource) -> DetectedProfile {
        DetectedProfile {
            id: "host:shell".into(),
            name: "shell".into(),
            family,
            source,
            launch: console_domain::LaunchSpec {
                env: console_domain::ExecEnv::Host,
                program: "/usr/bin/shell".into(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
            },
            version: None,
            hidden: false,
            note: None,
        }
    }

    /// fish runs at Prompt level where it has that integration (POSIX hosts) and Raw on
    /// Windows; never at Full level, whose kernel is not adopted (K.md "M3-05", §13.6).
    #[test]
    fn fish_runs_at_prompt_level_on_posix_hosts_and_raw_on_windows() {
        let windows = HostOs::current() == HostOs::Windows;
        let host = level_of(&detected(ShellFamily::Fish, ProfileSource::HostShell));
        assert_eq!(host, if windows { KernelLevel::Raw } else { KernelLevel::Prompt });
        for source in [ProfileSource::GitBash, ProfileSource::Msys2] {
            assert_eq!(level_of(&detected(ShellFamily::Fish, source)), KernelLevel::Raw);
        }
        // bash and zsh keep their Full kernels there.
        for family in [ShellFamily::Bash, ShellFamily::Zsh] {
            let level = level_of(&detected(family, ProfileSource::HostShell));
            assert_eq!(level, if windows { KernelLevel::Prompt } else { KernelLevel::Full });
        }
    }

    /// Spec §6.10, Scenario P: a WSL2 distribution is a profile at Full level; its shell is
    /// found inside it, so the profile names no program.
    #[test]
    fn a_wsl_distribution_is_a_full_level_profile_without_a_program() {
        let wsl = DetectedProfile {
            id: "wsl:Ubuntu".into(),
            name: "Ubuntu (WSL)".into(),
            launch: console_domain::LaunchSpec {
                env: console_domain::ExecEnv::Wsl { distro: "Ubuntu".into() },
                program: String::new(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
            },
            ..detected(ShellFamily::Other, ProfileSource::Wsl)
        };
        assert_eq!(level_of(&wsl), KernelLevel::Full);
        let profile = super::profile_of(&wsl).expect("a profile");
        assert_eq!(profile.name, "Ubuntu (WSL)");
        assert_eq!(profile.launch.env, console_domain::ExecEnv::Wsl { distro: "Ubuntu".into() });
        assert_eq!(
            (profile.launch.program.as_str(), profile.launch.level),
            ("", KernelLevel::Full)
        );
        // A host profile without a program is still none.
        let empty = DetectedProfile {
            launch: console_domain::LaunchSpec { program: String::new(), ..wsl.launch.clone() },
            ..detected(ShellFamily::Bash, ProfileSource::HostShell)
        };
        let empty = DetectedProfile {
            launch: console_domain::LaunchSpec {
                env: console_domain::ExecEnv::Host,
                ..empty.launch
            },
            ..empty
        };
        assert!(super::profile_of(&empty).is_none());
    }
}
