//! `console ls` (spec §6.1, F-044): the workspaces with their views and the notebooks each view
//! shows, then every notebook with its profile and kernel. It never starts a daemon.
//!
//! ```text
//! Workspaces
//!   Default  (0193…)
//!     Main  (0193…): Tests, Notes
//!     Old  (0193…, closed)
//! Notebooks
//!   Tests  (0193…)  PowerShell 7, kernel idle
//!   Notes  (0193…)  PowerShell 7, no kernel
//! ```
//!
//! IDs are printed whole: `console runbook export` takes a notebook's ID where titles repeat.

use std::collections::HashMap;

use console_domain::ids::{KernelSessionId, SurfaceId};
use console_domain::kernel::{KernelSessionInfo, KernelState, Profile};
use console_domain::workspace::{Surface, View, Workspace};

use super::{Failure, Global, connect, plain};

/// The longest name printed, in characters.
const NAME_MAX: usize = 60;

/// Runs `console ls`.
///
/// # Errors
///
/// A [`Failure`] with its exit status.
pub fn run(global: &Global) -> Result<(), Failure> {
    let client = connect(global)?;
    let failed = |error| Failure::client("ls", &error, &global.channel);
    let workspaces = client.list_workspaces().map_err(failed)?;
    let mut views = Vec::new();
    for workspace in &workspaces {
        views.extend(client.list_views(workspace.id).map_err(failed)?);
    }
    let surfaces = client.list_surfaces().map_err(failed)?;
    let profiles = client.list_profiles().map_err(failed)?;
    let kernels = client.list_kernel_sessions().map_err(failed)?;
    print!("{}", listing(&workspaces, &views, &surfaces, &profiles, &kernels));
    Ok(())
}

/// What a kernel's state is called.
fn state_word(state: KernelState) -> &'static str {
    match state {
        KernelState::Starting => "starting",
        KernelState::Idle => "idle",
        KernelState::Busy(_) => "running a command",
        KernelState::Ending(_) => "ending",
        KernelState::Ended(_) => "ended",
        KernelState::Failed(_) => "failed to start",
        KernelState::Lost(_) => "lost",
    }
}

/// The listing `console ls` prints (see the module documentation).
#[must_use]
pub fn listing(
    workspaces: &[Workspace],
    views: &[View],
    surfaces: &[Surface],
    profiles: &[Profile],
    kernels: &[KernelSessionInfo],
) -> String {
    let titles: HashMap<SurfaceId, &str> =
        surfaces.iter().map(|surface| (surface.id, surface.title.as_str())).collect();
    let states: HashMap<KernelSessionId, KernelState> =
        kernels.iter().map(|kernel| (kernel.id, kernel.state)).collect();
    let mut out = String::from("Workspaces\n");
    if workspaces.is_empty() {
        out.push_str("  (none)\n");
    }
    for workspace in workspaces {
        out.push_str(&format!("  {}  ({})\n", plain(&workspace.name, NAME_MAX), workspace.id));
        for view in views.iter().filter(|view| view.workspace == workspace.id) {
            let shown: Vec<String> = view
                .panes()
                .iter()
                .map(|pane| plain(titles.get(&pane.surface).copied().unwrap_or("?"), NAME_MAX))
                .collect();
            let closed = if view.archived_at.is_some() { ", closed" } else { "" };
            let panes =
                if shown.is_empty() { String::new() } else { format!(": {}", shown.join(", ")) };
            out.push_str(&format!(
                "    {}  ({}{closed}){panes}\n",
                plain(&view.name, NAME_MAX),
                view.id
            ));
        }
    }
    out.push_str("Notebooks\n");
    if surfaces.is_empty() {
        out.push_str("  (none)\n");
    }
    for surface in surfaces {
        let profile = profiles
            .iter()
            .find(|profile| profile.id == surface.profile)
            .map_or_else(|| "unknown profile".to_owned(), |p| plain(&p.name, NAME_MAX));
        let kernel = match surface.kernel.and_then(|kernel| states.get(&kernel)) {
            Some(state) => format!("kernel {}", state_word(*state)),
            None if surface.kernel.is_some() => "kernel ended".to_owned(),
            None => "no kernel".to_owned(),
        };
        out.push_str(&format!(
            "  {}  ({})  {profile}, {kernel}\n",
            plain(&surface.title, NAME_MAX),
            surface.id
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use console_domain::env::ExecEnv;
    use console_domain::ids::{DocumentId, ProfileId, ViewId, WorkspaceId};
    use console_domain::kernel::{KernelLevel, LaunchSpec};
    use console_domain::workspace::{LayoutNode, Pane};

    use super::*;

    #[test]
    fn the_listing_names_workspaces_views_and_notebooks_safely() {
        let profile = Profile {
            id: ProfileId::new(),
            name: "PowerShell 7".to_owned(),
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "pwsh".to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
        };
        // Not a name the daemon accepts; printed safely all the same.
        let tests = Surface {
            id: SurfaceId::new(),
            title: "Tests\u{1b}[2J".to_owned(),
            document: DocumentId::new(),
            profile: profile.id,
            kernel: None,
            revision: 1,
        };
        let workspace =
            Workspace::new(WorkspaceId::new(), "Default".to_owned(), Vec::new()).unwrap();
        let view = View::new(
            ViewId::new(),
            workspace.id,
            "Main".to_owned(),
            Some(LayoutNode::single(Pane::new(tests.id))),
        )
        .unwrap();
        let text = listing(
            std::slice::from_ref(&workspace),
            std::slice::from_ref(&view),
            std::slice::from_ref(&tests),
            std::slice::from_ref(&profile),
            &[],
        );
        assert_eq!(
            text,
            format!(
                "Workspaces\n  Default  ({})\n    Main  ({}): Tests?[2J\nNotebooks\n  \
                 Tests?[2J  ({})  PowerShell 7, no kernel\n",
                workspace.id, view.id, tests.id
            )
        );
        assert_eq!(listing(&[], &[], &[], &[], &[]), "Workspaces\n  (none)\nNotebooks\n  (none)\n");
    }
}
