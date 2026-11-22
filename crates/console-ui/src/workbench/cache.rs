//! The window's own cache of the workbench (spec §10.4: "the GUI shows the last layout
//! immediately from its own cache, then reconciles with the daemon").
//!
//! One file, `workbench.cache`, in the directory the application gives
//! ([`crate::AppOptions::cache_dir`]): the workspaces, views, surfaces, and profiles as the daemon
//! last listed them, in the client protocol's own encoding, and the window's selection (the
//! shown view, the focused and maximized pane of each view, the collapsed workspaces) as text.
//!
//! The cache is never trusted beyond showing it: whatever the daemon lists replaces it, and a
//! file that does not decode is ignored. It holds names and titles the user gave, so it is
//! written in a directory private to the user (the application creates it so, spec §10.5). It
//! is replaced atomically: written next to the old one and renamed over it.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use console_domain::ids::{PaneId, ViewId, WorkspaceId};
use console_domain::kernel::Profile;
use console_domain::workspace::{Surface, View, Workspace};
use console_protocol::client::pb;
use console_protocol::common::pb as common_pb;
use prost::Message as _;

use super::model::Selection;
use crate::daemon::WorkbenchState;

/// The cache file's name in its directory.
pub const CACHE_FILE: &str = "workbench.cache";

/// The first bytes of a cache file of this format.
const MAGIC: &[u8] = b"CONSOLE-GUI-CACHE 1\n";

/// A cache file larger than this is not read *(tunable)*.
const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The cache file in `dir`.
#[must_use]
pub fn cache_path(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

/// Encodes the workbench and the selection.
#[must_use]
pub fn encode(state: &WorkbenchState, selection: &Selection) -> Vec<u8> {
    let workspaces = pb::Workspaces {
        workspaces: state
            .workspaces
            .iter()
            .filter_map(|workspace| common_pb::Workspace::try_from(workspace).ok())
            .collect(),
        more: false,
    };
    let views =
        pb::Views { views: state.views.iter().map(common_pb::View::from).collect(), more: false };
    let surfaces = pb::Surfaces {
        surfaces: state.surfaces.iter().map(common_pb::Surface::from).collect(),
        more: false,
    };
    let profiles = pb::Profiles {
        profiles: state
            .profiles
            .iter()
            .filter_map(|profile| common_pb::Profile::try_from(profile).ok())
            .collect(),
        more: false,
        default_profile: Vec::new(),
    };
    let mut out = MAGIC.to_vec();
    for part in [
        workspaces.encode_to_vec(),
        views.encode_to_vec(),
        surfaces.encode_to_vec(),
        profiles.encode_to_vec(),
        selection_text(selection).into_bytes(),
    ] {
        // Lists of a frame each (client.md): far below 4 GiB. A part that is not is not
        // cached, and the file says nothing.
        let Ok(len) = u32::try_from(part.len()) else { return Vec::new() };
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&part);
    }
    out
}

/// Decodes what [`encode`] wrote; `None` for anything else. Items that do not decode are left
/// out.
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<(WorkbenchState, Selection)> {
    let mut rest = bytes.strip_prefix(MAGIC)?;
    let mut parts: Vec<&[u8]> = Vec::with_capacity(5);
    for _ in 0..5 {
        let (len, tail) = rest.split_first_chunk::<4>()?;
        let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
        if tail.len() < len {
            return None;
        }
        let (part, tail) = tail.split_at(len);
        parts.push(part);
        rest = tail;
    }
    let workspaces = pb::Workspaces::decode(parts[0]).ok()?;
    let views = pb::Views::decode(parts[1]).ok()?;
    let surfaces = pb::Surfaces::decode(parts[2]).ok()?;
    let profiles = pb::Profiles::decode(parts[3]).ok()?;
    let selection = parse_selection(std::str::from_utf8(parts[4]).ok()?);
    let state = WorkbenchState {
        workspaces: workspaces
            .workspaces
            .into_iter()
            .filter_map(|w| Workspace::try_from(w).ok())
            .collect(),
        views: views.views.into_iter().filter_map(|v| View::try_from(v).ok()).collect(),
        surfaces: surfaces.surfaces.into_iter().filter_map(|s| Surface::try_from(s).ok()).collect(),
        profiles: profiles.profiles.into_iter().filter_map(|p| Profile::try_from(p).ok()).collect(),
    };
    Some((state, selection))
}

/// The selection as lines of text: `active <view>`, `focus <view> <pane>`, `max <view> <pane>`,
/// `collapsed <workspace>`.
fn selection_text(selection: &Selection) -> String {
    let mut text = String::new();
    if let Some(view) = selection.active {
        text.push_str(&format!("active {view}\n"));
    }
    for (view, pane) in &selection.focused {
        text.push_str(&format!("focus {view} {pane}\n"));
    }
    for (view, pane) in &selection.maximized {
        text.push_str(&format!("max {view} {pane}\n"));
    }
    for workspace in &selection.collapsed {
        text.push_str(&format!("collapsed {workspace}\n"));
    }
    text
}

/// Reads [`selection_text`]; lines it does not understand are skipped.
fn parse_selection(text: &str) -> Selection {
    let mut selection = Selection::default();
    for line in text.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        match words.as_slice() {
            ["active", view] => selection.active = view.parse::<ViewId>().ok(),
            ["focus", view, pane] => {
                if let (Ok(view), Ok(pane)) = (view.parse::<ViewId>(), pane.parse::<PaneId>()) {
                    selection.focused.insert(view, pane);
                }
            }
            ["max", view, pane] => {
                if let (Ok(view), Ok(pane)) = (view.parse::<ViewId>(), pane.parse::<PaneId>()) {
                    selection.maximized.insert(view, pane);
                }
            }
            ["collapsed", workspace] => {
                if let Ok(workspace) = workspace.parse::<WorkspaceId>() {
                    selection.collapsed.insert(workspace);
                }
            }
            _ => {}
        }
    }
    selection
}

/// Reads the cache in `dir`; `None` when there is none or it does not decode.
#[must_use]
pub fn load(dir: &Path) -> Option<(WorkbenchState, Selection)> {
    let path = cache_path(dir);
    let size = std::fs::metadata(&path).ok()?.len();
    if size > MAX_BYTES {
        tracing::debug!(size, "the workbench cache is too large; it is not read");
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let decoded = decode(&bytes);
    if decoded.is_none() {
        tracing::debug!("the workbench cache does not decode; it is ignored");
    }
    decoded
}

/// Writes the cache in `dir` (which must exist), replacing the old one atomically.
///
/// # Errors
///
/// When the file cannot be written or renamed.
pub fn save(dir: &Path, state: &WorkbenchState, selection: &Selection) -> io::Result<()> {
    let bytes = encode(state, selection);
    let path = cache_path(dir);
    let temporary = dir.join(format!("{CACHE_FILE}.{}.tmp", std::process::id()));
    {
        let mut file = create_private(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })
}

/// Creates (or truncates) `path`. The directory is private to the user (the application
/// creates it so, spec §10.5), which keeps the file private on every platform.
fn create_private(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)
}

#[cfg(test)]
mod tests {
    use console_domain::env::ExecEnv;
    use console_domain::ids::{DocumentId, ProfileId, SurfaceId};
    use console_domain::kernel::{KernelLevel, LaunchSpec};
    use console_domain::workspace::{LayoutNode, Pane};

    use super::*;

    fn state() -> (WorkbenchState, Selection) {
        let profile = Profile {
            id: ProfileId::new(),
            name: "Git Bash".to_owned(),
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "bash.exe".to_owned(),
                args: vec!["--login".to_owned()],
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Prompt,
            },
        };
        let surface =
            Surface::new(SurfaceId::new(), "Tests".to_owned(), DocumentId::new(), profile.id)
                .unwrap();
        let pane = Pane::new(surface.id);
        let mut workspace =
            Workspace::new(WorkspaceId::new(), "Backend".to_owned(), Vec::new()).unwrap();
        let view = View::new(
            ViewId::new(),
            workspace.id,
            "Development".to_owned(),
            Some(LayoutNode::single(pane.clone())),
        )
        .unwrap();
        workspace.views.push(view.id);
        let selection = Selection {
            active: Some(view.id),
            focused: [(view.id, pane.id)].into_iter().collect(),
            maximized: Default::default(),
            collapsed: [workspace.id].into_iter().collect(),
        };
        let state = WorkbenchState {
            workspaces: vec![workspace],
            views: vec![view],
            surfaces: vec![surface],
            profiles: vec![profile],
        };
        (state, selection)
    }

    #[test]
    fn what_is_written_is_read_back() {
        let (state, selection) = state();
        let bytes = encode(&state, &selection);
        assert_eq!(decode(&bytes), Some((state, selection)));
    }

    #[test]
    fn anything_else_is_ignored() {
        let (state, selection) = state();
        let bytes = encode(&state, &selection);
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(b"something else"), None);
        assert_eq!(decode(&bytes[..bytes.len() - 3]), None, "a cut file");
        let mut wrong = bytes.clone();
        wrong[MAGIC.len() + 4] ^= 0xff;
        // A broken part either does not decode or decodes to something the daemon replaces;
        // it never panics.
        let _ = decode(&wrong);
        assert_eq!(parse_selection("active nonsense\nfocus a b\n\u{0}"), Selection::default());
    }

    #[test]
    fn the_cache_is_replaced_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        let (state, selection) = state();
        save(dir.path(), &state, &selection).unwrap();
        assert_eq!(load(dir.path()), Some((state.clone(), selection.clone())));
        let empty = (WorkbenchState::default(), Selection::default());
        save(dir.path(), &empty.0, &empty.1).unwrap();
        assert_eq!(load(dir.path()), Some(empty));
        let names: Vec<_> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [CACHE_FILE], "no temporary file is left");
    }
}
