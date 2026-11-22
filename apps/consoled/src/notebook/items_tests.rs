//! Typed output items and their assets in the notebook (module `items`): where an item goes,
//! what an item may name, the quotas, and the end of a session.

use console_domain::document::{CellKind, Document};
use console_domain::env::ExecEnv;
use console_domain::ids::{
    AssetId, DocumentId, ItemId, KernelSessionId, ProfileId, RunId, SurfaceId,
};
use console_domain::item::{AssetRef, ItemState};
use console_domain::kernel::{KernelExit, KernelLevel, LaunchSpec, Profile, TerminalSize};
use console_domain::output::OutputSource;
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_protocol::common::ConvertError;
use console_protocol::host::{
    CropAssetPart, CropItem, CropMessage, CropReceipt, HostEvent, HostStatus,
};

use super::super::{Effect, HostRequest, Notebook, Now, Plan, Tunables};
use super::AssetQuotas;
use crate::storage::{Step, Write};

fn at(ms: u64) -> Now {
    Now { wall: Timestamp(ms), mono: tokio::time::Instant::now() }
}

/// A notebook with one surface of a Raw profile and its kernel started, its run started (seq 1).
fn running(tunables: Tunables) -> (Notebook, DocumentId, KernelSessionId, RunId) {
    let mut notebook = Notebook::new(tunables);
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "kernel".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Raw,
    };
    let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
    let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
        .expect("a valid surface");
    notebook.profiles.insert(profile.id, profile);
    let (id, document) = (surface.id, surface.document);
    notebook.documents.insert(document, Document::new(document, id));
    notebook.surfaces.insert(id, surface);
    let size = TerminalSize::new(80, 24).expect("a valid size");
    let (info, _) = notebook.start_kernel(id, size, None, at(1)).expect("started");
    let kernel = info.id;
    let status = HostStatus {
        kernel_session: kernel,
        launched: false,
        next_seq: 1,
        size,
        run: None,
        last_input_seq: 0,
    };
    notebook.host_connected(kernel, &status, console_protocol::host::V1_3, at(2));
    let run = notebook.live(kernel).raw_run().expect("a Raw run");
    notebook.host_event(
        kernel,
        1,
        HostEvent::RunStarted { run, at: Timestamp(10), cwd: None, type_ahead_discarded: 0 },
        0,
        at(10),
    );
    (notebook, document, kernel, run)
}

fn item(run: Option<RunId>, assets: Vec<AssetRef>) -> CropItem {
    CropItem {
        id: ItemId::new(),
        run,
        kind: "console.text".into(),
        schema_version: 1,
        fallback_text: "the fallback".into(),
        payload: "{}".into(),
        state: ItemState::Ok,
        assets,
        producer_pid: Some(77),
        at: Timestamp(20),
    }
}

fn store(message: CropMessage) -> CropReceipt {
    CropReceipt::Store(message)
}

fn writes(plan: &Plan) -> Vec<&Write> {
    plan.steps()
        .iter()
        .flat_map(|step| match step {
            Step::Commit(commit) => commit.writes.iter().collect(),
            _ => Vec::new(),
        })
        .collect()
}

fn acked(plan: &Plan) -> Vec<u64> {
    plan.steps()
        .iter()
        .flat_map(|step| match step {
            Step::Effects(effects) => effects.iter().collect(),
            _ => Vec::new(),
        })
        .filter_map(|effect| match effect {
            Effect::Host { request: HostRequest::Durable { seq, .. }, .. } => Some(*seq),
            _ => None,
        })
        .collect()
}

/// A whole asset of `size` bytes in one part, as the host relays it.
fn part(asset: AssetId, size: usize) -> CropMessage {
    CropMessage::AssetPart(CropAssetPart {
        asset,
        offset: 0,
        data: vec![7; size],
        size: size as u64,
        media_type: "image/png".into(),
    })
}

fn named(asset: AssetId, size: u64) -> AssetRef {
    AssetRef { id: asset, media_type: "image/png".into(), size }
}

/// Host.md "Rich output (1.3)", client.md "Where an item goes": an item goes to the run the host
/// named, with its content in the same commit and its acknowledgement after it; without a run to
/// the session's `Output` cell (a new one, then the same while it is the last cell); an item for
/// a run of no session of its own, and a message found invalid, are dropped and acknowledged.
#[test]
fn an_item_goes_to_its_run_or_to_an_output_cell_and_is_acknowledged() {
    let (mut notebook, document, kernel, run) = running(Tunables::default());
    let first = item(Some(run), Vec::new());
    let plan = notebook.host_crop(kernel, 2, store(CropMessage::Item(first.clone())), 40, at(21));
    let doc = notebook.document(document).unwrap();
    let added = doc.item(first.id).expect("attached");
    assert_eq!(added.target, OutputSource::Run(run));
    assert_eq!(
        (added.provenance.kernel_session, added.provenance.producer_pid),
        (kernel, Some(77))
    );
    assert!(writes(&plan).iter().any(|write| matches!(write, Write::ItemContent { item, fallback_text, .. } if *item == first.id && fallback_text == "the fallback")));
    assert_eq!(acked(&plan), [2]);

    let loose = item(None, Vec::new());
    notebook.host_crop(kernel, 3, store(CropMessage::Item(loose.clone())), 40, at(22));
    let again = item(None, Vec::new());
    notebook.host_crop(kernel, 4, store(CropMessage::Item(again.clone())), 40, at(23));
    let doc = notebook.document(document).unwrap();
    let cell = match doc.item(loose.id).expect("attached").target {
        OutputSource::Cell(cell) => cell,
        other => panic!("an Output cell, not {other:?}"),
    };
    assert!(matches!(doc.cell(cell).map(|c| &c.kind), Some(CellKind::Output(_))));
    assert_eq!(doc.item(again.id).map(|item| item.target), Some(OutputSource::Cell(cell)));

    let stray = item(Some(RunId::new()), Vec::new());
    let plan = notebook.host_crop(kernel, 5, store(CropMessage::Item(stray.clone())), 40, at(24));
    assert!(notebook.document(document).unwrap().item(stray.id).is_none(), "dropped");
    assert_eq!(acked(&plan), [5], "and acknowledged");
    let plan =
        notebook.host_crop(kernel, 6, CropReceipt::Drop(ConvertError::Missing("id")), 10, at(25));
    assert_eq!(acked(&plan), [6]);
}

/// Client.md "Asset quotas": an asset that would exceed a quota makes room by removing the least
/// recently used ones (their items keep their descriptors); one that does not fit even then is
/// not stored and the item that names it is an ERROR item; an item may name only complete
/// assets of its own session, with their size and media type.
#[test]
fn assets_fit_the_quotas_and_items_name_only_their_sessions_complete_assets() {
    let quotas = AssetQuotas { per_session: 10, per_document: 10, total: 10 };
    let (mut notebook, document, kernel, run) =
        running(Tunables { asset_quotas: quotas, ..Tunables::default() });
    let (a, b, c) = (AssetId::new(), AssetId::new(), AssetId::new());
    let plan = notebook.host_crop(kernel, 2, store(part(a, 6)), 10, at(21));
    assert!(
        plan.steps()
            .iter()
            .any(|step| matches!(step, Step::AssetPart { asset, .. } if *asset == a))
    );
    assert!(
        writes(&plan)
            .iter()
            .any(|write| matches!(write, Write::InsertAsset(stored) if stored.id == a))
    );
    let with_a = item(Some(run), vec![named(a, 6)]);
    notebook.host_crop(kernel, 3, store(CropMessage::Item(with_a.clone())), 10, at(22));
    assert_eq!(notebook.document(document).unwrap().item(with_a.id).unwrap().state, ItemState::Ok);

    // Six more bytes do not fit ten: the least recently used asset goes, its item stays.
    let plan = notebook.host_crop(kernel, 4, store(part(b, 6)), 10, at(23));
    let written = writes(&plan);
    assert!(written.iter().any(|write| matches!(write, Write::DeleteAsset(gone) if *gone == a)));
    assert!(
        written.iter().any(|write| matches!(write, Write::InsertAsset(stored) if stored.id == b))
    );
    assert!(notebook.document(document).unwrap().item(with_a.id).is_some());

    // Eleven bytes never fit: not stored, and its item is an error item without assets.
    let plan = notebook.host_crop(kernel, 5, store(part(c, 11)), 10, at(24));
    assert!(!writes(&plan).iter().any(|write| matches!(write, Write::InsertAsset(_))));
    assert!(plan.steps().iter().any(|step| matches!(step, Step::AssetDrop(asset) if *asset == c)));
    let with_c = item(Some(run), vec![named(c, 11)]);
    notebook.host_crop(kernel, 6, store(CropMessage::Item(with_c.clone())), 10, at(25));
    let added = notebook.document(document).unwrap().item(with_c.id).unwrap().clone();
    assert!(
        matches!(&added.state, ItemState::Error(reason) if reason.contains("quota")),
        "{:?}",
        added.state
    );
    assert!(added.assets.is_empty());

    // Another size than uploaded, an asset never uploaded, an evicted one: error items.
    let cases = [vec![named(b, 5)], vec![named(AssetId::new(), 6)], vec![named(a, 6)]];
    for (n, refs) in cases.into_iter().enumerate() {
        let bad = item(Some(run), refs);
        notebook.host_crop(kernel, 7 + n as u64, store(CropMessage::Item(bad.clone())), 10, at(26));
        let added = notebook.document(document).unwrap().item(bad.id).unwrap().clone();
        assert!(matches!(added.state, ItemState::Error(_)) && added.assets.is_empty(), "{n}");
    }
    // An asset is named by one item only.
    let with_b = item(Some(run), vec![named(b, 6)]);
    notebook.host_crop(kernel, 10, store(CropMessage::Item(with_b.clone())), 10, at(27));
    assert_eq!(notebook.document(document).unwrap().item(with_b.id).unwrap().state, ItemState::Ok);
    let twice = item(Some(run), vec![named(b, 6)]);
    notebook.host_crop(kernel, 11, store(CropMessage::Item(twice.clone())), 10, at(28));
    assert!(matches!(
        notebook.document(document).unwrap().item(twice.id).unwrap().state,
        ItemState::Error(_)
    ));
}

/// Module `items`: when a session ends, its assets that no item names go; an upload still open
/// is given up.
#[test]
fn a_sessions_unclaimed_assets_go_with_it() {
    let (mut notebook, document, kernel, _) = running(Tunables::default());
    let (whole, partial) = (AssetId::new(), AssetId::new());
    notebook.host_crop(kernel, 2, store(part(whole, 4)), 10, at(21));
    let half = CropMessage::AssetPart(CropAssetPart {
        asset: partial,
        offset: 0,
        data: vec![1; 4],
        size: 8,
        media_type: "image/png".into(),
    });
    notebook.host_crop(kernel, 3, store(half), 10, at(22));
    assert_eq!(notebook.assets().totals(kernel, document), (4, 4, 4));
    let plan = notebook.host_event(
        kernel,
        4,
        HostEvent::KernelExited { exit: KernelExit::Code(0), at: Timestamp(30) },
        0,
        at(30),
    );
    assert!(
        plan.steps().iter().any(|step| matches!(step, Step::AssetDrop(asset) if *asset == partial))
    );
    assert_eq!(notebook.assets().totals(kernel, document), (0, 0, 0));
}
