//! The first run (spec §18 Scenario A, §10.6 "Profiles are auto-detected on first run"): when
//! the GUI connects and the store holds no workspace and no profile, the daemon stores the
//! detected profiles and creates a default workspace with one view whose one pane shows a
//! notebook surface, and starts that surface's kernel from the default profile (Windows:
//! PowerShell 7, else Windows PowerShell; Linux and macOS: the login shell).
//!
//! The integration level of a profile follows ADR-102 and the M1 plan: PowerShell, bash, and
//! zsh on the host run at Full level; Git Bash, MSYS2, cmd, and fish at Prompt level; any other
//! program at Raw level. WSL profiles are not stored yet (their shell is found inside the
//! distribution, spec §6.10).

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{DocumentId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::{KernelLevel, LaunchSpec, Profile};
use console_domain::workspace::{LayoutNode, Pane, Surface, View, Workspace};
use console_platform::profiles::{DetectedProfile, Detection, HostOs, ProfileSource, ShellFamily};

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
        (ShellFamily::Cmd | ShellFamily::Fish | ShellFamily::Bash | ShellFamily::Zsh, _) => {
            KernelLevel::Prompt
        }
        (ShellFamily::Other, _) => KernelLevel::Raw,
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
            self.profiles.insert(profile.id, profile);
        }
        let Some(default) = default.or_else(|| self.profiles.keys().next().copied()) else {
            tracing::warn!("no shell was detected: no default workspace is created");
            return plan;
        };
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
