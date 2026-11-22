//! Typed output items and their assets in the notebook (module `items`): where an item goes,
//! what an item may name, items checked again for their kind, the quotas (unfinished uploads and
//! item contents included), uploads that stop or go on after a restart, and the end of a
//! session.

use std::time::Duration;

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

use console_store::PendingAsset;

use super::super::{Effect, HostRequest, Notebook, Now, Plan, Tunables};
use super::{AssetBook, AssetQuotas, MAX_UPLOADS};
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

/// A text item, or an image when it names assets.
fn item(run: Option<RunId>, assets: Vec<AssetRef>) -> CropItem {
    let (kind, payload) = if assets.is_empty() {
        ("console.text", "{}")
    } else {
        ("console.image", r#"{"asset":0}"#)
    };
    CropItem {
        id: ItemId::new(),
        run,
        kind: kind.into(),
        schema_version: 1,
        fallback_text: "the fallback".into(),
        payload: payload.into(),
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
    let quotas = AssetQuotas { per_session: 10, per_document: 1_000, total: 1_000 };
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

    // Eleven bytes never fit: refused at once, and its item is an error item without assets.
    let plan = notebook.host_crop(kernel, 5, store(part(c, 11)), 10, at(24));
    assert!(!writes(&plan).iter().any(|write| matches!(write, Write::InsertAsset(_))));
    assert!(!plan.steps().iter().any(|step| matches!(step, Step::AssetPart { .. })));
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
    // The unfinished upload counts its whole size.
    assert_eq!(notebook.assets().totals(kernel, document), (12, 12, 12));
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

/// ADR-115 "the daemon validates again": an item of a kind this build knows is checked again for
/// that kind and stored in its canonical form; one that fails (a table whose payload is no JSON,
/// an image without its asset) is an ERROR item that keeps its fallback text. An item of a kind
/// this build does not know is stored as the host relayed it.
#[test]
fn items_are_checked_again_for_their_kind_and_stored_canonical() {
    let (mut notebook, document, kernel, run) = running(Tunables::default());
    let broken = CropItem {
        kind: "console.table".into(),
        payload: "not json".into(),
        ..item(Some(run), Vec::new())
    };
    let plan = notebook.host_crop(kernel, 2, store(CropMessage::Item(broken.clone())), 10, at(21));
    let added = notebook.document(document).unwrap().item(broken.id).unwrap().clone();
    assert!(
        matches!(&added.state, ItemState::Error(reason) if reason.contains("JSON")),
        "{:?}",
        added.state
    );
    assert_eq!(added.fallback_preview, "the fallback");
    assert!(writes(&plan).iter().any(|write| matches!(write, Write::ItemContent { item, payload, fallback_text } if *item == broken.id && payload.is_empty() && fallback_text == "the fallback")));

    let table = CropItem {
        kind: "console.table".into(),
        payload:
            r#"{"rows": [[1.0], [2.5]], "columns": [{"type": "number", "name": "n"}], "x": 1}"#
                .into(),
        ..item(Some(run), Vec::new())
    };
    let plan = notebook.host_crop(kernel, 3, store(CropMessage::Item(table.clone())), 10, at(22));
    let canonical = r#"{"columns":[{"name":"n","type":"number"}],"rows":[[1],[2.5]]}"#;
    assert!(writes(&plan).iter().any(|write| matches!(write, Write::ItemContent { item, payload, .. } if *item == table.id && payload == canonical)));
    let added = notebook.document(document).unwrap().item(table.id).unwrap().clone();
    assert_eq!((added.state, added.payload_bytes), (ItemState::Ok, canonical.len() as u64));

    let lonely = CropItem {
        kind: "console.image".into(),
        payload: r#"{"asset":0}"#.into(),
        ..item(Some(run), Vec::new())
    };
    notebook.host_crop(kernel, 4, store(CropMessage::Item(lonely.clone())), 10, at(23));
    let added = notebook.document(document).unwrap().item(lonely.id).unwrap().clone();
    assert!(matches!(added.state, ItemState::Error(_)), "{:?}", added.state);

    let other = CropItem {
        kind: "acme.chart".into(),
        payload: r#"{"x":1}"#.into(),
        ..item(Some(run), Vec::new())
    };
    notebook.host_crop(kernel, 5, store(CropMessage::Item(other.clone())), 10, at(24));
    assert_eq!(notebook.document(document).unwrap().item(other.id).unwrap().state, ItemState::Ok);
}

/// Module `items` (the review's attack): an unfinished upload counts its whole size against the
/// quotas from its first part on, a session has at most sixteen unfinished, and one that receives
/// nothing for a minute is given up. Uploads left one byte short of complete never take more
/// than the quotas, and their room is free again once they are given up.
#[test]
fn unfinished_uploads_count_against_the_quotas_and_are_bounded() {
    let short = |asset: AssetId, size: usize| {
        CropMessage::AssetPart(CropAssetPart {
            asset,
            offset: 0,
            data: vec![7; size - 1],
            size: size as u64,
            media_type: "image/png".into(),
        })
    };
    let started = |plan: &Plan, wanted: AssetId| {
        plan.steps()
            .iter()
            .any(|step| matches!(step, Step::AssetPart { asset, .. } if *asset == wanted))
    };

    // Within ample quotas: sixteen unfinished uploads at most.
    let (mut notebook, document, kernel, run) = running(Tunables::default());
    let mut refused = Vec::new();
    for n in 0..256u64 {
        let asset = AssetId::new();
        let plan = notebook.host_crop(kernel, 2 + n, store(short(asset, 100)), 10, at(21));
        if !started(&plan, asset) {
            refused.push(asset);
        }
    }
    assert_eq!(refused.len(), 256 - MAX_UPLOADS);
    assert_eq!(notebook.assets().uploads_of(kernel), MAX_UPLOADS);
    assert_eq!(notebook.assets().totals(kernel, document).1, 100 * MAX_UPLOADS as u64);
    let with_refused = item(Some(run), vec![named(refused[0], 100)]);
    notebook.host_crop(kernel, 300, store(CropMessage::Item(with_refused.clone())), 10, at(22));
    let added = notebook.document(document).unwrap().item(with_refused.id).unwrap().clone();
    assert!(
        matches!(&added.state, ItemState::Error(reason) if reason.contains("unfinished")),
        "{:?}",
        added.state
    );

    // Within quotas of 1,000 bytes: ten uploads of 100 declared bytes.
    let quotas = AssetQuotas { per_session: 1_000, per_document: 1_000, total: 1_000 };
    let (mut notebook, document, kernel, _) =
        running(Tunables { asset_quotas: quotas, ..Tunables::default() });
    let mut taken = 0;
    for n in 0..256u64 {
        let asset = AssetId::new();
        let plan = notebook.host_crop(kernel, 2 + n, store(short(asset, 100)), 10, at(21));
        if started(&plan, asset) {
            taken += 1;
        }
    }
    assert_eq!(taken, 10);
    assert_eq!(notebook.assets().totals(kernel, document), (1_000, 1_000, 1_000));

    // A minute without a part gives them up, on the session's deadline: the room is free again.
    let idle = notebook.tunables().upload_idle;
    let due = notebook.assets().idle_deadline(kernel, idle).expect("the uploads' deadline");
    assert!(notebook.deadline(kernel).is_some_and(|next| next <= due), "the session's deadline");
    let later = Now { wall: Timestamp(100), mono: due + Duration::from_secs(1) };
    let plan = notebook.tick(kernel, later);
    let dropped = plan.steps().iter().filter(|step| matches!(step, Step::AssetDrop(_))).count();
    assert_eq!(dropped, 10);
    assert_eq!(notebook.assets().uploads_of(kernel), 0);
    assert_eq!(notebook.assets().totals(kernel, document), (0, 0, 0));
    let fresh = AssetId::new();
    let plan = notebook.host_crop(kernel, 300, store(short(fresh, 100)), 10, later);
    assert!(started(&plan, fresh));
}

/// Client.md "Asset quotas": an item's content counts against its document's quota; when it does
/// not fit even after the least recently used assets made room, the item keeps only the start of
/// its fallback text, as an ERROR item.
#[test]
fn item_contents_count_against_their_documents_quota() {
    let quotas = AssetQuotas { per_session: 1_000, per_document: 100, total: 1_000 };
    let (mut notebook, document, kernel, run) =
        running(Tunables { asset_quotas: quotas, ..Tunables::default() });
    let asset = AssetId::new();
    notebook.host_crop(kernel, 2, store(part(asset, 50)), 10, at(21));
    // 64 bytes of content: the unnamed asset of 50 goes to make room.
    let fits = CropItem { fallback_text: "f".repeat(62), ..item(Some(run), Vec::new()) };
    let plan = notebook.host_crop(kernel, 3, store(CropMessage::Item(fits.clone())), 10, at(22));
    assert!(
        writes(&plan)
            .iter()
            .any(|write| matches!(write, Write::DeleteAsset(gone) if *gone == asset))
    );
    assert_eq!(notebook.document(document).unwrap().item(fits.id).unwrap().state, ItemState::Ok);
    assert_eq!(notebook.assets().totals(kernel, document).2, 64);
    // 202 more bytes never fit: the start of the fallback text is kept, as an ERROR item.
    let large = CropItem { fallback_text: "g".repeat(200), ..item(Some(run), Vec::new()) };
    notebook.host_crop(kernel, 4, store(CropMessage::Item(large.clone())), 10, at(23));
    let added = notebook.document(document).unwrap().item(large.id).unwrap().clone();
    assert!(
        matches!(&added.state, ItemState::Error(reason) if reason.contains("quota")),
        "{:?}",
        added.state
    );
    assert_eq!(added.payload_bytes, 0);
}

/// Module `items`, ADR-115 "survives daemon restarts": after a restart the book goes on with the
/// uploads the store went on with. A part resent from before (it ends where the upload already
/// is) is skipped, the next one continues it, and the last one records the asset whole.
#[test]
fn an_upload_goes_on_after_a_restart_where_it_was_durable() {
    let (mut notebook, document, kernel, run) = running(Tunables::default());
    let asset = AssetId::new();
    let pending = PendingAsset {
        id: asset,
        kernel_session: kernel,
        document,
        media_type: "image/png".into(),
        size: 12,
        received: 8,
    };
    notebook.assets =
        AssetBook::load(Vec::new(), vec![pending], Vec::new(), tokio::time::Instant::now());
    assert_eq!(notebook.assets().totals(kernel, document), (12, 12, 12));
    let resent = |offset: u64| {
        CropMessage::AssetPart(CropAssetPart {
            asset,
            offset,
            data: vec![1; 4],
            size: 12,
            media_type: "image/png".into(),
        })
    };
    let plan = notebook.host_crop(kernel, 2, store(resent(4)), 10, at(21));
    assert!(!plan.steps().iter().any(|step| matches!(step, Step::AssetPart { .. })), "held");
    let plan = notebook.host_crop(kernel, 3, store(resent(8)), 10, at(22));
    assert!(
        plan.steps()
            .iter()
            .any(|step| matches!(step, Step::AssetPart { offset: 8, start: None, .. }))
    );
    assert!(writes(&plan).iter().any(|write| matches!(write, Write::InsertAsset(stored) if stored.id == asset && stored.size == 12)));
    let with = item(Some(run), vec![named(asset, 12)]);
    notebook.host_crop(kernel, 4, store(CropMessage::Item(with.clone())), 10, at(23));
    assert_eq!(notebook.document(document).unwrap().item(with.id).unwrap().state, ItemState::Ok);
}
