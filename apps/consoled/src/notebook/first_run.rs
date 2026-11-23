//! The first run (spec §18 Scenario A, §10.6 "Profiles are auto-detected on first run"): when
//! the GUI connects and the store holds no workspace and no profile, the daemon stores the
//! detected profiles and creates a default workspace with one view whose one pane shows a
//! notebook surface, and starts that surface's kernel from the default profile (Windows:
//! PowerShell 7, else Windows PowerShell; Linux and macOS: the login shell), which it keeps as
//! the default profile. Profiles are detected again on demand (client 2.3 `detect_profiles`,
//! [`Notebook::profiles_detected`]).
//!
//! The integration level of a profile follows ADR-102 and the M1 plan: PowerShell, bash, and
//! zsh on the host run at Full level; Git Bash, MSYS2, and cmd at Prompt level; fish and any
//! other program at Raw level. fish has a Full-level kernel, but it cannot keep the kernel
//! channel from every program fish starts (command substitutions and the handlers fish calls
//! itself inherit its descriptors; K.md), so it is not adopted (spec §13.6). Its Prompt-level
//! integration (`console-kernel`'s `prompt.fish`, spec §4.2: "shells where Full fails Spike K")
//! marks fish's prompts, but the session host does not take fish's first prompt yet: fish
//! moves its cursor back over the prompt line after the input marker (a carriage return), which
//! the host takes for text after the prompt, so the prompt never settles and the session would
//! wait for one. Until the host takes it, fish runs at the level it reaches: Raw. WSL profiles
//! are not stored yet (their shell is found inside the distribution, spec §6.10).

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

/// The integration level Console runs a detected shell at (spec §4.2, ADR-102).
#[must_use]
pub fn level_of(profile: &DetectedProfile) -> KernelLevel {
    match (profile.family, profile.source) {
        (ShellFamily::Pwsh | ShellFamily::WindowsPowerShell, _) => KernelLevel::Full,
        (ShellFamily::Bash, ProfileSource::GitBash | ProfileSource::Msys2) => KernelLevel::Prompt,
        // bash on Windows outside Git for Windows and MSYS2 is WSL's launcher.
        (ShellFamily::Bash | ShellFamily::Zsh, ProfileSource::HostShell)
            if HostOs::current() != HostOs::Windows =>
        {
            KernelLevel::Full
        }
        (ShellFamily::Cmd | ShellFamily::Bash | ShellFamily::Zsh, _) => KernelLevel::Prompt,
        (ShellFamily::Fish | ShellFamily::Other, _) => KernelLevel::Raw,
    }
}

/// The profile Console stores for a detected shell; `None` for one it cannot start yet (a WSL
/// distribution, whose program is found inside it).
#[must_use]
pub fn profile_of(detected: &DetectedProfile) -> Option<Profile> {
    if detected.launch.env != ExecEnv::Host || detected.launch.program.is_empty() {
        return None;
    }
    let launch = LaunchSpec {
        env: ExecEnv::Host,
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
