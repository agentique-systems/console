//! The window's own cache of the workbench (spec §10.4: "the GUI shows the last layout
//! immediately from its own cache, then reconciles with the daemon").
//!
//! One file, `workbench.cache`, in the directory the application gives
//! ([`crate::AppOptions::cache_dir`]): the workspaces, views, surfaces, and profiles as the daemon
//! last listed them, in the client protocol's own encoding, and the window set as text: for each
//! window its bounds and its selection (the shown view, the focused and maximized pane of each
//! view, the collapsed workspaces; [`super::windows`]). Which windows show which views is the
//! GUI's own state (spec §2.2, §10.4); the daemon never sees it.
//!
//! The cache is never trusted beyond showing it: whatever the daemon lists replaces it, and a
//! file that does not decode is ignored, as if there were none. It holds names and titles the
//! user gave, so it is written in a directory private to the user (the application creates it
//! so, spec §10.5). It is bounded ([`MAX_BYTES`], at most
//! [`MAX_WINDOWS`](super::windows::MAX_WINDOWS) windows) and replaced atomically: written next
//! to the old one and renamed over it.

use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use console_domain::kernel::Profile;
use console_domain::workspace::{Surface, View, Workspace};
use console_protocol::client::pb;
use console_protocol::common::pb as common_pb;
use prost::Message as _;

use super::windows::{SavedWindow, parse_windows, windows_text};
use crate::daemon::WorkbenchState;

/// The cache file's name in its directory.
pub const CACHE_FILE: &str = "workbench.cache";

/// The first bytes of a cache file of this format.
const MAGIC: &[u8] = b"CONSOLE-GUI-CACHE 2\n";

/// The first bytes of a cache file of the format before: the same parts, the last one the
/// selection of a single window (which [`parse_windows`] reads as one window).
const MAGIC_ONE_WINDOW: &[u8] = b"CONSOLE-GUI-CACHE 1\n";

/// A cache file larger than this is not read *(tunable)*.
pub const MAX_BYTES: u64 = 16 * 1024 * 1024;

/// The cache file in `dir`.
#[must_use]
pub fn cache_path(dir: &Path) -> PathBuf {
    dir.join(CACHE_FILE)
}

/// Encodes the workbench and the windows.
#[must_use]
pub fn encode(state: &WorkbenchState, windows: &[SavedWindow]) -> Vec<u8> {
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
        windows_text(windows).into_bytes(),
    ] {
        // Lists of a frame each (client.md): far below 4 GiB. A part that is not is not
        // cached, and the file says nothing.
        let Ok(len) = u32::try_from(part.len()) else { return Vec::new() };
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(&part);
    }
    out
}

/// Decodes what [`encode`] wrote (or a cache of one window, of the format before); `None` for
/// anything else. Items that do not decode are left out.
#[must_use]
pub fn decode(bytes: &[u8]) -> Option<(WorkbenchState, Vec<SavedWindow>)> {
    let mut rest = bytes.strip_prefix(MAGIC).or_else(|| bytes.strip_prefix(MAGIC_ONE_WINDOW))?;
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
    let windows = parse_windows(std::str::from_utf8(parts[4]).ok()?);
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
    Some((state, windows))
}

/// Reads the cache in `dir`; `None` when there is none, it is too large, or it does not decode
/// (a corrupt cache is no cache).
#[must_use]
pub fn load(dir: &Path) -> Option<(WorkbenchState, Vec<SavedWindow>)> {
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

/// Numbers the writes of the process's windows.
static WRITES: AtomicU64 = AtomicU64::new(0);

/// The number of a cache write, taken when the contents to write are taken. Several windows
/// write the cache, each on a background thread: [`save`] never replaces what a write numbered
/// later put there.
#[must_use]
pub fn next_write() -> u64 {
    WRITES.fetch_add(1, Ordering::Relaxed) + 1
}

/// Writes the cache in `dir` (which must exist), replacing the old one atomically, unless a
/// write numbered after `write` ([`next_write`]) was written there already.
///
/// # Errors
///
/// When the file cannot be written or renamed.
pub fn save(
    dir: &Path,
    state: &WorkbenchState,
    windows: &[SavedWindow],
    write: u64,
) -> io::Result<()> {
    // The last write of each directory this process wrote (one in the application).
    static WRITTEN: Mutex<BTreeMap<PathBuf, u64>> = Mutex::new(BTreeMap::new());
    let mut written = WRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
    if written.get(dir).is_some_and(|last| *last >= write) {
        return Ok(());
    }
    let bytes = encode(state, windows);
    let path = cache_path(dir);
    let temporary = dir.join(format!("{CACHE_FILE}.{}.{write}.tmp", std::process::id()));
    {
        let mut file = create_private(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    std::fs::rename(&temporary, &path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temporary);
    })?;
    written.insert(dir.to_owned(), write);
    Ok(())
}

/// Creates (or truncates) `path`. The directory is private to the user (the application
/// creates it so, spec §10.5), which keeps the file private on every platform.
fn create_private(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new().write(true).create(true).truncate(true).open(path)
}

#[cfg(test)]
mod tests {
    use console_domain::env::ExecEnv;
    use console_domain::ids::{DocumentId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
    use console_domain::kernel::{KernelLevel, LaunchSpec};
    use console_domain::workspace::{LayoutNode, Pane};

    use super::super::model::Selection;
    use super::super::windows::{MAX_WINDOWS, SavedBounds, WindowState};
    use super::*;

    fn state() -> (WorkbenchState, Vec<SavedWindow>) {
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
        let first = SavedWindow {
            selection: Selection {
                active: Some(view.id),
                focused: [(view.id, pane.id)].into_iter().collect(),
                maximized: Default::default(),
                collapsed: [workspace.id].into_iter().collect(),
            },
            bounds: Some(SavedBounds {
                x: 10.,
                y: 20.,
                width: 1100.,
                height: 700.,
                state: WindowState::Windowed,
            }),
        };
        // A second window on the same view, maximized.
        let second = SavedWindow {
            selection: Selection { active: Some(view.id), ..Selection::default() },
            bounds: Some(SavedBounds {
                x: 1200.,
                y: 0.,
                width: 800.,
                height: 600.,
                state: WindowState::Maximized,
            }),
        };
        let state = WorkbenchState {
            workspaces: vec![workspace],
            views: vec![view],
            surfaces: vec![surface],
            profiles: vec![profile],
        };
        (state, vec![first, second])
    }

    #[test]
    fn what_is_written_is_read_back() {
        let (state, windows) = state();
        let bytes = encode(&state, &windows);
        assert_eq!(decode(&bytes), Some((state, windows)));
    }

    /// A corrupt cache is no cache (spec §10.4: the daemon's listing is what counts): anything
    /// that does not decode is ignored, and nothing panics.
    #[test]
    fn anything_else_is_ignored() {
        let (state, windows) = state();
        let bytes = encode(&state, &windows);
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(b"something else"), None);
        assert_eq!(decode(b"CONSOLE-GUI-CACHE 3\n"), None, "a format this window does not know");
        assert_eq!(decode(&bytes[..bytes.len() - 3]), None, "a cut file");
        let mut wrong = bytes.clone();
        wrong[MAGIC.len() + 4] ^= 0xff;
        // A broken part either does not decode or decodes to something the daemon replaces.
        let _ = decode(&wrong);
        // A part whose length runs past the end.
        let mut long = MAGIC.to_vec();
        long.extend_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(decode(&long), None);
        for end in 0..bytes.len() {
            let _ = decode(&bytes[..end]);
        }
    }

    /// The cache of a GUI that had one window (the format before) is read as that window.
    #[test]
    fn a_cache_of_one_window_is_read_as_one_window() {
        let (state, _) = state();
        let view = state.views[0].id;
        let pane = PaneId::new();
        let mut bytes = encode(&state, &[]);
        bytes[..MAGIC.len()].copy_from_slice(MAGIC_ONE_WINDOW);
        // The last part, empty here: the selection of the one window, as that format wrote it.
        bytes.truncate(bytes.len() - 4);
        let text = format!("active {view}\nfocus {view} {pane}\n");
        bytes.extend_from_slice(&u32::try_from(text.len()).unwrap().to_be_bytes());
        bytes.extend_from_slice(text.as_bytes());
        let (read, windows) = decode(&bytes).expect("the format before is read");
        assert_eq!(read, state);
        assert_eq!(windows.len(), 1);
        assert_eq!(windows[0].selection.active, Some(view));
        assert_eq!(windows[0].selection.focused.get(&view), Some(&pane));
        assert_eq!(windows[0].bounds, None);
    }

    #[test]
    fn the_cache_is_bounded_written_in_order_and_replaced_in_its_directory() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(dir.path()), None);
        let (state, windows) = state();
        save(dir.path(), &state, &windows, next_write()).unwrap();
        assert_eq!(load(dir.path()), Some((state.clone(), windows.clone())));
        let empty = (WorkbenchState::default(), Vec::new());
        save(dir.path(), &empty.0, &empty.1, next_write()).unwrap();
        assert_eq!(load(dir.path()), Some(empty.clone()));
        let names: Vec<_> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names, [CACHE_FILE], "no temporary file is left");

        // A write whose contents were taken before the last one written is not written.
        let (older, newer) = (next_write(), next_write());
        save(dir.path(), &state, &windows, newer).unwrap();
        save(dir.path(), &empty.0, &empty.1, older).unwrap();
        assert_eq!(load(dir.path()), Some((state.clone(), windows.clone())));

        // More windows than kept: the first ones are written and read.
        let many = vec![windows[0].clone(); MAX_WINDOWS + 5];
        save(dir.path(), &state, &many, next_write()).unwrap();
        assert_eq!(load(dir.path()).map(|(_, windows)| windows.len()), Some(MAX_WINDOWS));
        // A file over the bound is not read: as if there were none.
        let file = std::fs::OpenOptions::new().write(true).open(cache_path(dir.path())).unwrap();
        file.set_len(MAX_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(load(dir.path()), None);
        // Neither is one that is not a cache.
        std::fs::write(cache_path(dir.path()), b"garbage").unwrap();
        assert_eq!(load(dir.path()), None);
    }
}
