//! Typed output items and their assets in the notebook (spec §2.3, §9.1, §9.5, §10.1; host.md
//! "Rich output (1.3)"; client.md "Typed output items and assets").
//!
//! What a session host relays from its kernel session's CROP endpoint arrives here validated
//! again (`console_protocol::host::CropReceipt`; spec §12.1: untrusted):
//!
//! * **Uploads.** An asset arrives in parts, which go to the store thread in order
//!   ([`Step::AssetPart`]); the store makes them durable, and records how far each upload is, in
//!   the commit before the session host is told they are stored, so that an upload goes on after
//!   a daemon restart from where it was durable (`console_store::PendingAsset`). A kernel session
//!   has at most [`MAX_UPLOADS`] uploads unfinished at a time. An upload's whole declared size
//!   counts against the quotas from its first part on: room is made then, as for a stored asset,
//!   and an upload that does not fit even then, or that would be one too many, is refused (its
//!   parts are ignored and the item that names it becomes an ERROR item). An upload that
//!   receives no part for [`super::Tunables::upload_idle`] is given up, and so is one that a part
//!   does not continue (another size or media type, out of order). A part that ends where the
//!   upload already is (resent after a restart, before its acknowledgement) is skipped; a part of
//!   an asset complete already, or of another session's, is ignored.
//! * **Quotas** (client.md "Asset quotas"): at most 256 MB of assets per kernel session, 512 MB
//!   per document, 1 GB in all, counting stored assets and unfinished uploads; an item's content
//!   (payload and whole fallback text) counts against its document's and the total quota too. To
//!   make room, the least recently used stored assets of the quota's scope go, those of pinned
//!   or bookmarked runs' items last; their items keep their descriptors (`fetch_asset` is then
//!   `NOT_FOUND`, and a client shows the fallback text). Nothing goes unless room can be made.
//! * **Items** are checked again for their kind (`console_crop::message::check`, for the kinds
//!   this build knows) and stored in their canonical form; one that fails becomes an ERROR item
//!   that keeps its fallback text. An item whose content does not fit the quotas even after room
//!   was made keeps only the start of its fallback text, as an ERROR item. Items go to the run
//!   the host named (a run of this host's kernel session that has started) or, without one, to
//!   the document's `Output` cell for the session's items (`Document::output_cell_for_item`, a
//!   new one if needed). An item may name only complete assets this session uploaded, each once,
//!   with the size and media type it gives (`CropItem::with_assets_checked`); otherwise it
//!   becomes an ERROR item without assets. Its descriptor goes into the document
//!   (`Document::add_item`: older items make room first, in deltas of their own), its content
//!   into the store with it. An item whose run is gone or not of this session is dropped
//!   (acknowledged all the same).
//! * **The session's end** drops its assets no item names and its unfinished uploads (the store
//!   does the same for the rows, `schema_v8.sql`). At most [`MAX_PENDING_ASSETS`] assets of a
//!   kernel session wait for an item; beyond them the oldest goes.
//!
//! The book of assets in memory ([`AssetBook`]) is what the quotas count: every asset the store
//! holds, every upload, every item's content, with their owners and last use. It is loaded at
//! start and forgets what went with its item, its cell, its run's output, or its document.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use console_crop::message::{AssetInfo, ItemMessage};
use console_domain::document::Document;
use console_domain::ids::{AssetId, CellId, DocumentId, ItemId, KernelSessionId};
use console_domain::item::{ItemState, fallback_preview, sanitize_error_reason};
use console_domain::limits::{
    MAX_ASSET_BYTES_PER_DOCUMENT, MAX_ASSET_BYTES_PER_SESSION, MAX_ASSET_BYTES_TOTAL,
};
use console_domain::output::OutputSource;
use console_protocol::host::{CropAssetPart, CropItem, UploadedAsset};
use console_store::{PendingAsset, StoredAsset};
use tokio::time::Instant;

use super::{Notebook, Now, Plan};
use crate::storage::{Step, Write};

/// Most assets of one kernel session that wait for an item *(tunable)*: an item names at most
/// 16, and a session's producers may upload for several items at once.
pub const MAX_PENDING_ASSETS: usize = 256;

/// Most uploads of one kernel session unfinished at a time *(tunable)*: the endpoint of a
/// session serves at most 16 producer connections, each uploading one asset at a time.
pub const MAX_UPLOADS: usize = 16;

/// How long an upload may receive no part before it is given up *(tunable)*.
pub const UPLOAD_IDLE: Duration = Duration::from_secs(60);

/// Why an item is an ERROR item: an asset it names did not fit a quota.
const OVER_QUOTA: &str = "an asset of the item is over its quota";
/// Why an item is an ERROR item: an asset it names came while its session had as many uploads
/// unfinished as it may.
const TOO_MANY_UPLOADS: &str = "an asset of the item came while too many others were unfinished";
/// Why an item is an ERROR item: an asset it names stopped arriving.
const STOPPED: &str = "an asset of the item stopped arriving";
/// Why an item is an ERROR item: its content did not fit its document's or the total quota.
const ITEM_OVER_QUOTA: &str = "the item is over its document's quota";

/// The quotas of stored CROP data, in bytes (client.md "Asset quotas"; spec §9.5, §10.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssetQuotas {
    /// Per kernel session: 256 MB.
    pub per_session: u64,
    /// Per document: 512 MB.
    pub per_document: u64,
    /// In all: 1 GB.
    pub total: u64,
}

impl Default for AssetQuotas {
    fn default() -> Self {
        Self {
            per_session: MAX_ASSET_BYTES_PER_SESSION,
            per_document: MAX_ASSET_BYTES_PER_DOCUMENT,
            total: MAX_ASSET_BYTES_TOTAL,
        }
    }
}

/// What a quota counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// One kernel session's assets and uploads.
    Session(KernelSessionId),
    /// One document's assets, uploads, and item contents.
    Document(DocumentId),
    /// Everything.
    Total,
}

impl Scope {
    fn holds(self, session: KernelSessionId, document: DocumentId) -> bool {
        match self {
            Scope::Session(id) => id == session,
            Scope::Document(id) => id == document,
            Scope::Total => true,
        }
    }
}

/// An asset complete and stored, or refused and never stored.
#[derive(Debug, Clone)]
struct Asset {
    kernel_session: KernelSessionId,
    document: DocumentId,
    media_type: String,
    size: u64,
    /// Why it was refused (the reason its item gives); `None`: stored.
    refused: Option<&'static str>,
    /// The item that names it.
    item: Option<ItemId>,
    /// When it was last used, on the book's clock.
    used: u64,
}

/// An asset being received.
#[derive(Debug, Clone)]
struct Upload {
    kernel_session: KernelSessionId,
    document: DocumentId,
    media_type: String,
    /// Its declared size: what it counts against the quotas.
    size: u64,
    /// Bytes received so far.
    received: u64,
    /// When its last part came.
    last_part: Instant,
}

/// The content of an item: what it counts against its document's and the total quota.
#[derive(Debug, Clone, Copy)]
struct Content {
    document: DocumentId,
    bytes: u64,
}

/// The assets, uploads, and item contents of CROP the daemon holds (module documentation).
#[derive(Debug, Default)]
pub struct AssetBook {
    assets: HashMap<AssetId, Asset>,
    uploads: HashMap<AssetId, Upload>,
    contents: HashMap<ItemId, Content>,
    /// A counter for least-recent use.
    clock: u64,
}

impl AssetBook {
    /// The book of what the store holds: its assets, used in the order they were made; the
    /// uploads it went on with, as if their last part came `now`; and the size of every item's
    /// content.
    #[must_use]
    pub fn load(
        mut stored: Vec<StoredAsset>,
        uploads: Vec<PendingAsset>,
        contents: Vec<(ItemId, DocumentId, u64)>,
        now: Instant,
    ) -> AssetBook {
        stored.sort_by_key(|asset| (asset.created_at, asset.id));
        let mut book = AssetBook::default();
        for asset in stored {
            let used = book.tick();
            book.assets.insert(
                asset.id,
                Asset {
                    kernel_session: asset.kernel_session,
                    document: asset.document,
                    media_type: asset.media_type,
                    size: asset.size,
                    refused: None,
                    item: asset.item,
                    used,
                },
            );
        }
        for upload in uploads {
            book.uploads.insert(
                upload.id,
                Upload {
                    kernel_session: upload.kernel_session,
                    document: upload.document,
                    media_type: upload.media_type,
                    size: upload.size,
                    received: upload.received,
                    last_part: now,
                },
            );
        }
        for (item, document, bytes) in contents {
            book.contents.insert(item, Content { document, bytes });
        }
        book
    }

    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    /// `asset` was used (fetched): it goes last of its peers for a quota.
    pub fn touch(&mut self, asset: AssetId) {
        let now = self.tick();
        if let Some(asset) = self.assets.get_mut(&asset) {
            asset.used = now;
        }
    }

    /// Bytes that `scope`'s quota counts and no eviction frees: unfinished uploads (their
    /// declared sizes) and, but for a session's quota, item contents.
    fn fixed(&self, scope: Scope) -> u64 {
        let uploads = self
            .uploads
            .values()
            .filter(|upload| scope.holds(upload.kernel_session, upload.document))
            .map(|upload| upload.size)
            .fold(0, u64::saturating_add);
        let contents = match scope {
            Scope::Session(_) => 0,
            Scope::Document(document) => self
                .contents
                .values()
                .filter(|content| content.document == document)
                .map(|content| content.bytes)
                .fold(0, u64::saturating_add),
            Scope::Total => {
                self.contents.values().map(|content| content.bytes).fold(0, u64::saturating_add)
            }
        };
        uploads.saturating_add(contents)
    }

    /// Bytes that `scope`'s quota counts: stored assets, and what [`AssetBook::fixed`] counts.
    fn used(&self, scope: Scope) -> u64 {
        self.assets
            .values()
            .filter(|asset| {
                asset.refused.is_none() && scope.holds(asset.kernel_session, asset.document)
            })
            .map(|asset| asset.size)
            .fold(self.fixed(scope), u64::saturating_add)
    }

    /// What the whole book, one kernel session, and one document count against their quotas
    /// (for tests and diagnostics).
    #[must_use]
    pub fn totals(&self, session: KernelSessionId, document: DocumentId) -> (u64, u64, u64) {
        (
            self.used(Scope::Total),
            self.used(Scope::Session(session)),
            self.used(Scope::Document(document)),
        )
    }

    /// Unfinished uploads of `session` (for tests and diagnostics).
    #[must_use]
    pub fn uploads_of(&self, session: KernelSessionId) -> usize {
        self.uploads.values().filter(|upload| upload.kernel_session == session).count()
    }

    /// When the first upload of `session` that receives nothing more is given up.
    #[must_use]
    pub fn idle_deadline(&self, session: KernelSessionId, idle: Duration) -> Option<Instant> {
        self.uploads
            .values()
            .filter(|upload| upload.kernel_session == session)
            .map(|upload| upload.last_part + idle)
            .min()
    }
}

/// Whether `asset`'s item is attached to a pinned or bookmarked run.
fn on_marked_run(documents: &BTreeMap<DocumentId, Document>, asset: &Asset) -> bool {
    let Some(item) = asset.item else { return false };
    let Some(document) = documents.get(&asset.document) else { return false };
    match document.item(item).map(|item| item.target) {
        Some(OutputSource::Run(run)) => document.run(run).is_some_and(|run| run.marks.any()),
        _ => false,
    }
}

/// The bytes of an item's content: its payload and its whole fallback text.
fn content_bytes(item: &CropItem) -> u64 {
    u64::try_from(item.payload.len().saturating_add(item.fallback_text.len())).unwrap_or(u64::MAX)
}

/// `item` checked again for its kind (module documentation): a valid item of a kind this build
/// knows with its canonical payload, or an ERROR item without payload or assets that keeps its
/// fallback text. An item of a kind this build does not know, or an ERROR item, is left as it
/// is.
fn checked_again(item: CropItem) -> CropItem {
    if item.state != ItemState::Ok || !console_crop::KINDS.contains(&item.kind.as_str()) {
        return item;
    }
    let checked = match serde_json::from_str::<serde_json::Value>(&item.payload) {
        Err(_) => Err("the payload is not JSON".to_owned()),
        Ok(payload) => {
            let message = ItemMessage {
                kind: item.kind.clone(),
                schema_version: item.schema_version,
                fallback_text: String::new(),
                payload,
                assets: Vec::new(),
            };
            let assets: Vec<AssetInfo<'_>> = item
                .assets
                .iter()
                .map(|asset| AssetInfo { media_type: &asset.media_type, size: asset.size })
                .collect();
            console_crop::message::check(&message, &assets)
        }
    };
    let limit = console_domain::limits::MAX_CROP_MESSAGE_BYTES;
    match checked {
        Ok(payload) if payload.len().saturating_add(item.fallback_text.len()) <= limit => {
            CropItem { payload, ..item }
        }
        Ok(_) => CropItem {
            payload: String::new(),
            state: ItemState::Error(format!("the item is larger than {limit} bytes")),
            assets: Vec::new(),
            ..item
        },
        Err(reason) => CropItem {
            payload: String::new(),
            state: ItemState::Error(sanitize_error_reason(&reason)),
            assets: Vec::new(),
            ..item
        },
    }
}

impl Notebook {
    /// The asset book (module documentation).
    #[must_use]
    pub fn assets(&self) -> &AssetBook {
        &self.assets
    }

    /// A client fetched `asset` (spec §10.1 "LRU").
    pub fn asset_used(&mut self, asset: AssetId) {
        self.assets.touch(asset);
    }

    /// Forgets the assets and item contents whose items have gone (their rows went with them).
    fn forget_gone(&mut self) {
        let documents = &self.documents;
        self.assets.assets.retain(|_, asset| match asset.item {
            None => documents.contains_key(&asset.document),
            Some(item) => {
                documents.get(&asset.document).is_some_and(|doc| doc.item(item).is_some())
            }
        });
        self.assets.contents.retain(|item, content| {
            documents.get(&content.document).is_some_and(|doc| doc.item(*item).is_some())
        });
    }

    /// Makes room for `need` more bytes in each quota of `scopes` (module documentation),
    /// keeping the assets `keep` names. Returns whether there is room; when there is none even
    /// then, nothing is removed.
    fn make_room(
        &mut self,
        scopes: &[(Scope, u64)],
        need: u64,
        keep: &[AssetId],
        plan: &mut Plan,
    ) -> bool {
        self.forget_gone();
        let mut chosen: HashSet<AssetId> = HashSet::new();
        for &(scope, quota) in scopes {
            let mut used = self.assets.used(scope);
            for victim in &chosen {
                if let Some(held) = self.assets.assets.get(victim)
                    && scope.holds(held.kernel_session, held.document)
                {
                    used = used.saturating_sub(held.size);
                }
            }
            if used.saturating_add(need) <= quota {
                continue;
            }
            // The least recently used of the scope, those of marked runs' items last.
            let mut candidates: Vec<((bool, u64), AssetId, u64)> = self
                .assets
                .assets
                .iter()
                .filter(|(id, held)| {
                    held.refused.is_none()
                        && scope.holds(held.kernel_session, held.document)
                        && !keep.contains(id)
                        && !chosen.contains(*id)
                })
                .map(|(id, held)| {
                    ((on_marked_run(&self.documents, held), held.used), *id, held.size)
                })
                .collect();
            candidates.sort_unstable_by_key(|(key, _, _)| *key);
            for (_, victim, size) in candidates {
                if used.saturating_add(need) <= quota {
                    break;
                }
                chosen.insert(victim);
                used = used.saturating_sub(size);
            }
            if used.saturating_add(need) > quota {
                return false;
            }
        }
        for victim in chosen {
            self.assets.assets.remove(&victim);
            plan.write(Write::DeleteAsset(victim));
        }
        true
    }

    /// Drops a complete or refused asset from the book, and a stored one from the store.
    fn drop_asset(&mut self, id: AssetId, plan: &mut Plan) {
        let Some(asset) = self.assets.assets.remove(&id) else { return };
        if asset.refused.is_none() {
            plan.write(Write::DeleteAsset(id));
        }
    }

    /// Gives up the upload of `asset`, its file and its record; with a `reason`, the item that
    /// names it says why.
    fn drop_upload(&mut self, asset: AssetId, reason: Option<&'static str>, plan: &mut Plan) {
        let Some(upload) = self.assets.uploads.remove(&asset) else { return };
        plan.step(Step::AssetDrop(asset));
        if let Some(reason) = reason {
            let used = self.assets.tick();
            self.assets.assets.insert(
                asset,
                Asset {
                    kernel_session: upload.kernel_session,
                    document: upload.document,
                    media_type: upload.media_type,
                    size: upload.size,
                    refused: Some(reason),
                    item: None,
                    used,
                },
            );
        }
    }

    /// Gives up the uploads (of `session`, or of every session) that received no part for
    /// [`super::Tunables::upload_idle`].
    pub(super) fn expire_uploads(
        &mut self,
        session: Option<KernelSessionId>,
        plan: &mut Plan,
        now: Now,
    ) {
        let idle = self.tunables.upload_idle;
        let stale: Vec<AssetId> = self
            .assets
            .uploads
            .iter()
            .filter(|(_, upload)| {
                session.is_none_or(|id| id == upload.kernel_session)
                    && now.mono.saturating_duration_since(upload.last_part) >= idle
            })
            .map(|(asset, _)| *asset)
            .collect();
        for asset in stale {
            tracing::info!("an asset that stopped arriving was given up");
            self.drop_upload(asset, Some(STOPPED), plan);
        }
    }

    /// A part of an asset of kernel session `id` (module documentation).
    pub(super) fn asset_part(
        &mut self,
        id: KernelSessionId,
        part: CropAssetPart,
        plan: &mut Plan,
        now: Now,
    ) {
        let Some(document) = self.document_of_kernel(id) else { return };
        if let Some(held) = self.assets.assets.get(&part.asset) {
            // Complete already (resent after a restart, before its acknowledgement), refused,
            // or another session's: nothing to do.
            if held.kernel_session != id {
                tracing::debug!(kernel_session = %id, "a part of another session's asset was ignored");
            }
            return;
        }
        let len = u64::try_from(part.data.len()).unwrap_or(u64::MAX);
        match self.assets.uploads.get(&part.asset) {
            Some(upload) if upload.kernel_session != id => {
                tracing::debug!(kernel_session = %id, "a part of another session's asset was ignored");
                return;
            }
            Some(upload) if upload.size != part.size || upload.media_type != part.media_type => {
                tracing::debug!(kernel_session = %id, "an asset part of another size or type gave its upload up");
                self.drop_upload(part.asset, None, plan);
                return;
            }
            // Resent after a restart, before its acknowledgement: held already.
            Some(upload) if part.offset.saturating_add(len) <= upload.received => return,
            Some(upload) if part.offset != upload.received => {
                tracing::debug!(kernel_session = %id, "an asset part out of order gave its upload up");
                self.drop_upload(part.asset, None, plan);
                return;
            }
            Some(_) => {}
            None if part.offset != 0 => {
                tracing::debug!(kernel_session = %id, "a part of an asset not being received was ignored");
                return;
            }
            None => {
                if !self.start_upload(id, document, &part, plan, now) {
                    return;
                }
            }
        }
        let completes = part.completes();
        let CropAssetPart { asset, offset, data, size, media_type } = part;
        let start = (offset == 0).then_some(PendingAsset {
            id: asset,
            kernel_session: id,
            document,
            media_type,
            size,
            received: 0,
        });
        if let Some(upload) = self.assets.uploads.get_mut(&asset) {
            upload.received = upload.received.saturating_add(len);
            upload.last_part = now.mono;
        }
        plan.step(Step::AssetPart { asset, offset, data, start });
        if completes {
            self.asset_complete(asset, plan, now);
        }
    }

    /// Starts the upload `part` begins, within the limits (module documentation). Returns
    /// whether it started; a refused one is kept as such for the item that names it.
    fn start_upload(
        &mut self,
        id: KernelSessionId,
        document: DocumentId,
        part: &CropAssetPart,
        plan: &mut Plan,
        now: Now,
    ) -> bool {
        self.expire_uploads(None, plan, now);
        self.limit_pending(id, plan);
        let refused = if self.assets.uploads_of(id) >= MAX_UPLOADS {
            Some(TOO_MANY_UPLOADS)
        } else {
            let limits = self.tunables.asset_quotas;
            let scopes = [
                (Scope::Session(id), limits.per_session),
                (Scope::Document(document), limits.per_document),
                (Scope::Total, limits.total),
            ];
            (!self.make_room(&scopes, part.size, &[], plan)).then_some(OVER_QUOTA)
        };
        let used = self.assets.tick();
        if let Some(reason) = refused {
            tracing::info!(kernel_session = %id, size = part.size, reason, "an asset was refused");
            self.assets.assets.insert(
                part.asset,
                Asset {
                    kernel_session: id,
                    document,
                    media_type: part.media_type.clone(),
                    size: part.size,
                    refused: Some(reason),
                    item: None,
                    used,
                },
            );
            return false;
        }
        self.assets.uploads.insert(
            part.asset,
            Upload {
                kernel_session: id,
                document,
                media_type: part.media_type.clone(),
                size: part.size,
                received: 0,
                last_part: now.mono,
            },
        );
        true
    }

    /// Keeps a kernel session's assets that wait for an item below [`MAX_PENDING_ASSETS`] by
    /// dropping its oldest one, before a new upload starts.
    fn limit_pending(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let pending: Vec<(u64, AssetId)> = self
            .assets
            .assets
            .iter()
            .filter(|(_, asset)| asset.kernel_session == id && asset.item.is_none())
            .map(|(asset_id, asset)| (asset.used, *asset_id))
            .collect();
        if pending.len() >= MAX_PENDING_ASSETS
            && let Some((_, oldest)) = pending.iter().min_by_key(|(used, _)| *used)
        {
            self.drop_asset(*oldest, plan);
        }
    }

    /// The last part of `asset` arrived: it is recorded (its room was made when it started).
    fn asset_complete(&mut self, asset: AssetId, plan: &mut Plan, now: Now) {
        let Some(upload) = self.assets.uploads.remove(&asset) else { return };
        let used = self.assets.tick();
        plan.write(Write::InsertAsset(StoredAsset {
            id: asset,
            kernel_session: upload.kernel_session,
            document: upload.document,
            item: None,
            media_type: upload.media_type.clone(),
            size: upload.size,
            created_at: now.wall,
        }));
        self.assets.assets.insert(
            asset,
            Asset {
                kernel_session: upload.kernel_session,
                document: upload.document,
                media_type: upload.media_type,
                size: upload.size,
                refused: None,
                item: None,
                used,
            },
        );
    }

    /// `item` as its document's and the total quota take its content (module documentation).
    fn fit_content(&mut self, document: DocumentId, item: CropItem, plan: &mut Plan) -> CropItem {
        let limits = self.tunables.asset_quotas;
        let scopes =
            [(Scope::Document(document), limits.per_document), (Scope::Total, limits.total)];
        let keep: Vec<AssetId> = item.assets.iter().map(|asset| asset.id).collect();
        if self.make_room(&scopes, content_bytes(&item), &keep, plan) {
            return item;
        }
        tracing::info!(
            "an item over its document's quota keeps only the start of its fallback text"
        );
        CropItem {
            fallback_text: fallback_preview(&item.fallback_text).to_owned(),
            payload: String::new(),
            state: ItemState::Error(ITEM_OVER_QUOTA.into()),
            assets: Vec::new(),
            ..item
        }
    }

    /// An item of kernel session `id` (module documentation).
    pub(super) fn attach_item(&mut self, id: KernelSessionId, item: CropItem, plan: &mut Plan) {
        let Some(document) = self.document_of_kernel(id) else { return };
        // Uploads still unfinished when an item names them are given up.
        for asset in &item.assets {
            if self.assets.uploads.get(&asset.id).is_some_and(|upload| upload.kernel_session == id)
            {
                self.drop_upload(asset.id, None, plan);
            }
        }
        let refused = item.assets.iter().find_map(|asset| {
            self.assets
                .assets
                .get(&asset.id)
                .filter(|held| held.kernel_session == id && held.item.is_none())
                .and_then(|held| held.refused)
        });
        let item = match refused {
            Some(reason) => {
                // The refused assets it names have told their reason.
                for asset in &item.assets {
                    let refused_here =
                        self.assets.assets.get(&asset.id).is_some_and(|held| {
                            held.kernel_session == id && held.refused.is_some()
                        });
                    if refused_here {
                        self.assets.assets.remove(&asset.id);
                    }
                }
                CropItem {
                    payload: String::new(),
                    state: ItemState::Error(reason.into()),
                    assets: Vec::new(),
                    ..item
                }
            }
            None => {
                let book = &self.assets.assets;
                item.with_assets_checked(id, |asset| {
                    book.get(&asset)
                        .filter(|held| held.item.is_none() && held.refused.is_none())
                        .map(|held| UploadedAsset {
                            kernel_session: held.kernel_session,
                            media_type: held.media_type.clone(),
                            size: held.size,
                            complete: true,
                        })
                })
            }
        };
        let item = checked_again(item);
        let item = self.fit_content(document, item, plan);
        let target = match item.run {
            Some(run) => OutputSource::Run(run),
            None => {
                let existing =
                    self.documents.get(&document).and_then(|doc| doc.output_cell_for_item(id));
                match existing {
                    Some(cell) => OutputSource::Cell(cell),
                    None => {
                        let cell = CellId::new();
                        let appended = self.change_document(plan, document, |doc| {
                            doc.append_item_cell(cell, id, item.at)
                        });
                        if let Err(error) = appended {
                            tracing::warn!(kernel_session = %id, %error, "no cell for an item; dropped");
                            return;
                        }
                        OutputSource::Cell(cell)
                    }
                }
            }
        };
        let descriptor = item.descriptor(id, target);
        let Some(doc) = self.documents.get_mut(&document) else { return };
        let deltas = match doc.add_item(descriptor) {
            Ok(deltas) => deltas,
            Err(error) => {
                // A run that is gone, or not of this session (host.md "Rich output (1.3)").
                tracing::info!(kernel_session = %id, %error, "an item for no run of its session was dropped");
                return;
            }
        };
        for delta in deltas {
            self.changes.deltas.push(Arc::new(delta.clone()));
            plan.write(Write::Delta(delta));
        }
        let now = self.assets.tick();
        for asset in &item.assets {
            if let Some(held) = self.assets.assets.get_mut(&asset.id) {
                held.item = Some(item.id);
                held.used = now;
            }
        }
        self.assets.contents.insert(item.id, Content { document, bytes: content_bytes(&item) });
        plan.write(Write::ItemContent {
            item: item.id,
            payload: item.payload,
            fallback_text: item.fallback_text,
        });
    }

    /// Kernel session `id` ended: its assets no item names and its unfinished uploads go (the
    /// store drops their rows with the session's end, `schema_v8.sql`).
    pub(super) fn session_assets_end(&mut self, id: KernelSessionId, plan: &mut Plan) {
        self.assets.assets.retain(|_, asset| asset.kernel_session != id || asset.item.is_some());
        let uploads: Vec<AssetId> = self
            .assets
            .uploads
            .iter()
            .filter(|(_, upload)| upload.kernel_session == id)
            .map(|(asset, _)| *asset)
            .collect();
        for asset in uploads {
            self.drop_upload(asset, None, plan);
        }
    }
}

#[cfg(test)]
#[path = "items_tests.rs"]
mod tests;
