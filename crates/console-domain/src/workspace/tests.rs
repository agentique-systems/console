//! Tests for workspaces, views, surfaces, and lifecycle rules (spec §2.2, §3.9, §3.10).

use std::path::PathBuf;

use super::lifecycle::{CloseImpact, LifecycleError, check_surface_deletion, close_impact};
use super::*;
use crate::env::ExecEnv;
use crate::kernel::{KernelEvent, KernelExit, KernelLevel, LaunchSpec, TerminalSize};

fn view_with(surfaces: &[SurfaceId]) -> View {
    let mut view = View::new(ViewId::new(), WorkspaceId::new(), "v".into(), None).unwrap();
    for surface in surfaces {
        let pane = Pane::new(*surface);
        let revision = view.revision;
        view.edit_layout(revision, |layout| match layout {
            None => {
                *layout = Some(LayoutNode::single(pane));
                Ok(())
            }
            Some(tree) => {
                let target = tree.panes()[0].id;
                tree.split(target, Edge::Right, pane)
            }
        })
        .unwrap();
    }
    view
}

fn kernel_for(surface: SurfaceId) -> KernelSession {
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "bash".into(),
        args: Vec::new(),
        cwd: Some(EnvPath::Host(PathBuf::from("/home/u"))),
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    KernelSession::new(KernelSessionId::new(), surface, launch, TerminalSize::new(80, 24).unwrap())
        .unwrap()
}

#[test]
fn layout_transactions_carry_revisions_and_stale_ones_change_nothing() {
    // Spec §3.9: a write carrying a stale revision is rejected.
    let mut view = view_with(&[SurfaceId::new()]);
    let before = view.clone();
    let err = view.apply_layout(view.revision + 1, None).unwrap_err();
    assert_eq!(
        err,
        EditError::StaleRevision { expected: before.revision + 1, actual: before.revision }
    );
    assert_eq!(view, before);
    view.apply_layout(before.revision, None).unwrap();
    assert_eq!(view.revision, before.revision + 1);
    assert!(view.panes().is_empty(), "a view may have no panes");
}

#[test]
fn a_failed_or_non_canonical_layout_leaves_the_view_untouched() {
    let mut view = view_with(&[SurfaceId::new(), SurfaceId::new()]);
    let before = view.clone();
    let stranger = PaneId::new();
    let err = view
        .edit_layout(view.revision, |layout| {
            let tree = layout.as_mut().ok_or(LayoutError::PaneNotFound(stranger))?;
            let first = tree.panes()[0].id;
            tree.split(first, Edge::Bottom, Pane::new(SurfaceId::new()))?;
            tree.remove(stranger).map(|_| ())
        })
        .unwrap_err();
    assert_eq!(err, EditError::Layout(LayoutError::PaneNotFound(stranger)));
    let lone = LayoutNode::Split {
        axis: Axis::Vertical,
        children: vec![(1.0, LayoutNode::single(Pane::new(SurfaceId::new())))],
    };
    assert!(view.apply_layout(view.revision, Some(lone)).is_err());
    assert_eq!(view, before);
}

#[test]
fn pane_state_is_per_placement_and_persisted_with_the_view() {
    // Spec §2.1 "Pane", §3.3: scroll anchor, follow mode, and input draft belong to the pane.
    let surface = SurfaceId::new();
    let mut view = view_with(&[surface, surface]);
    let panes: Vec<PaneId> = view.panes().iter().map(|p| p.id).collect();
    let anchor = ScrollAnchor { cell: crate::ids::CellId::new(), line: 12 };
    view.set_pane_state(panes[0], Some(anchor), false, "cargo b".into()).unwrap();
    assert_eq!(view.panes()[0].scroll, Some(anchor));
    assert_eq!(view.panes()[0].draft, "cargo b");
    assert!(
        view.panes()[1].follow && view.panes()[1].draft.is_empty(),
        "the other placement is untouched"
    );
    assert!(view.set_pane_state(PaneId::new(), None, true, String::new()).is_err());
}

#[test]
fn closing_a_pane_unplaces_its_surface_but_the_surface_survives() {
    // Spec §2.2, §3.10 "Close pane": nothing here ends a kernel session.
    let (s1, s2) = (SurfaceId::new(), SurfaceId::new());
    let mut view = view_with(&[s1, s2]);
    let pane = view.panes().iter().find(|p| p.surface == s2).unwrap().id;
    assert!(placements([&view]).contains_key(&s2));
    view.edit_layout(view.revision, |l| l.as_mut().unwrap().remove(pane)).unwrap();
    let placed = placements([&view]);
    assert!(!placed.contains_key(&s2), "s2 is unplaced");
    assert!(placed.contains_key(&s1));
}

#[test]
fn archived_views_place_nothing() {
    let surface = SurfaceId::new();
    let mut view = view_with(&[surface]);
    view.archive(view.revision, Timestamp(5)).unwrap();
    assert!(placements([&view]).is_empty());
}

#[test]
fn scenario_l_close_view_separates_exclusive_and_shared_kernels() {
    // Spec §3.10 "Close view", Scenario L.
    let (exclusive, shared) = (SurfaceId::new(), SurfaceId::new());
    let closing = view_with(&[exclusive, shared, exclusive]);
    let other = view_with(&[shared]);
    let impact = close_impact(&[&closing], [&closing, &other]);
    assert_eq!(impact, CloseImpact { exclusive: vec![exclusive], shared: vec![shared] });

    let (k_exclusive, k_shared) = (KernelSessionId::new(), KernelSessionId::new());
    let live = |s: SurfaceId| {
        if s == exclusive {
            Some(k_exclusive)
        } else if s == shared {
            Some(k_shared)
        } else {
            None
        }
    };
    assert_eq!(impact.check_end(&[], live), Ok(()), "Keep running is the default");
    assert_eq!(impact.check_end(&[k_exclusive], live), Ok(()));
    assert_eq!(impact.check_end(&[k_shared], live), Err(LifecycleError::NotEndable(k_shared)));
    let stranger = KernelSessionId::new();
    assert_eq!(impact.check_end(&[stranger], live), Err(LifecycleError::NotEndable(stranger)));
}

#[test]
fn deleting_a_workspace_aggregates_its_views() {
    // Spec §3.10 "Delete workspace": as closing all its views.
    let (a, b, c) = (SurfaceId::new(), SurfaceId::new(), SurfaceId::new());
    let (v1, v2) = (view_with(&[a, b]), view_with(&[b, c]));
    let elsewhere = view_with(&[c]);
    let impact = close_impact(&[&v1, &v2], [&v1, &v2, &elsewhere]);
    assert_eq!(impact.exclusive, vec![a, b]);
    assert_eq!(impact.shared, vec![c]);
}

#[test]
fn a_surface_binds_at_most_one_live_kernel_and_restart_binds_a_new_one() {
    // Spec §2.2, §6.6: a restarted kernel is a new kernel session on the same surface.
    let mut surface =
        Surface::new(SurfaceId::new(), "API".into(), DocumentId::new(), ProfileId::new()).unwrap();
    let mut first = kernel_for(surface.id);
    surface.bind_kernel(&first, None).unwrap();
    assert_eq!(surface.kernel, Some(first.id()));

    let mut second = kernel_for(surface.id);
    assert_eq!(
        surface.bind_kernel(&second, Some(&first)),
        Err(EditError::Binding(second.id())),
        "first is live"
    );
    assert_eq!(surface.bind_kernel(&second, None), Err(EditError::Binding(second.id())));

    first.apply(KernelEvent::Exited(KernelExit::Code(0))).unwrap();
    second = first.restart(KernelSessionId::new()).unwrap();
    let revision = surface.revision;
    surface.bind_kernel(&second, Some(&first)).unwrap();
    assert_eq!(surface.kernel, Some(second.id()));
    assert_eq!(surface.revision, revision + 1);

    let foreign = kernel_for(SurfaceId::new());
    second.apply(KernelEvent::Lost(crate::kernel::LostReason::HostLost)).unwrap();
    assert_eq!(surface.bind_kernel(&foreign, Some(&second)), Err(EditError::Binding(foreign.id())));
}

#[test]
fn a_surface_is_deleted_only_with_its_kernel_ended() {
    // Spec §3.10 "Delete surface".
    let mut surface =
        Surface::new(SurfaceId::new(), "API".into(), DocumentId::new(), ProfileId::new()).unwrap();
    assert_eq!(check_surface_deletion(&surface, None, None), Ok(()));
    let kernel = kernel_for(surface.id);
    surface.bind_kernel(&kernel, None).unwrap();
    assert_eq!(
        check_surface_deletion(&surface, Some(kernel.id()), None),
        Err(LifecycleError::KernelLive(kernel.id()))
    );
    assert_eq!(check_surface_deletion(&surface, Some(kernel.id()), Some(kernel.id())), Ok(()));
    let other = KernelSessionId::new();
    assert_eq!(
        check_surface_deletion(&surface, Some(kernel.id()), Some(other)),
        Err(LifecycleError::KernelLive(kernel.id()))
    );
}

#[test]
fn names_and_revisions_of_workspaces_views_and_surfaces() {
    let mut ws = Workspace::new(WorkspaceId::new(), "Backend".into(), Vec::new()).unwrap();
    assert_eq!(ws.revision, 1);
    ws.rename(1, "Backend 2".into()).unwrap();
    assert_eq!(ws.rename(1, "x".into()), Err(EditError::StaleRevision { expected: 1, actual: 2 }));
    assert_eq!(ws.rename(2, "bad\u{1b}".into()), Err(EditError::InvalidName));
    let view = ViewId::new();
    ws.add_view(view);
    ws.add_view(view);
    assert_eq!(ws.views, vec![view]);
    assert!(
        Workspace::new(
            WorkspaceId::new(),
            "n".repeat(crate::limits::MAX_TITLE_CHARS + 1),
            Vec::new()
        )
        .is_err()
    );

    let mut surface =
        Surface::new(SurfaceId::new(), "Tests".into(), DocumentId::new(), ProfileId::new())
            .unwrap();
    surface.rename(1, "Tests (WSL)".into()).unwrap();
    assert_eq!(surface.revision, 2);
}
