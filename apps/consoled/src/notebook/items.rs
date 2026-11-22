//! Typed output items and their assets in the notebook (spec §2.3, §9.1, §9.5, §10.1; host.md
//! "Rich output (1.3)"; client.md "Typed output items and assets").
//!
//! What a session host relays from its kernel session's CROP endpoint arrives here validated
//! again (`console_protocol::host::CropReceipt`; spec §12.1: untrusted):
//!
//! * **Asset parts** go to the store thread in order ([`Step::AssetPart`]), which writes them to
//!   the asset's upload; the part that completes an asset records it
//!   ([`Write::InsertAsset`]) once it fits the quotas. A part that does not continue its asset
//!   (another session's, another size or media type, out of order, or of an asset not known
//!   since a daemon restart) drops that asset. At most [`MAX_PENDING_ASSETS`] assets of a
//!   kernel session wait for an item; beyond them the oldest goes.
//! * **Quotas** (client.md "Asset quotas"): at most 256 MB of stored assets per kernel session,
//!   512 MB per document, 1 GB in all. An asset that would exceed one makes room first: the
//!   least recently used assets of that quota's scope go, those of pinned or bookmarked runs'
//!   items last; their items keep their descriptors (`fetch_asset` is then `NOT_FOUND`, and a
//!   client shows the fallback text). An asset that does not fit even then is not stored, and
//!   the item that names it becomes an ERROR item ("over its quota").
//! * **Items** go to the run the host named (a run of this host's kernel session that has
//!   started) or, without one, to the document's `Output` cell for the session's items
//!   (`Document::output_cell_for_item`, a new one if needed). An item may name only complete
//!   assets this session uploaded, each once, with the size and media type it gives
//!   (`CropItem::with_assets_checked`); otherwise it becomes an ERROR item without assets. Its
//!   descriptor goes into the document (`Document::add_item`: older items make room first, in
//!   deltas of their own), its content into the store with it. An item whose run is gone or not
//!   of this session is dropped (acknowledged all the same).
//! * **The session's end** drops the assets no item names (the store does the same for the
//!   rows, `schema_v8.sql`).
//!
//! The book of assets in memory ([`AssetBook`]) is what the quotas count: every asset the store
//! holds or receives, with its size, owner, and last use. It is loaded at start and forgets an
//! asset whose item has gone (with its cell, its run's output, or to make room).

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use console_domain::document::Document;
use console_domain::ids::{AssetId, CellId, DocumentId, ItemId, KernelSessionId};
use console_domain::item::ItemState;
use console_domain::limits::{
    MAX_ASSET_BYTES_PER_DOCUMENT, MAX_ASSET_BYTES_PER_SESSION, MAX_ASSET_BYTES_TOTAL,
};
use console_domain::output::OutputSource;
use console_protocol::host::{CropAssetPart, CropItem, UploadedAsset};
use console_store::StoredAsset;

use super::{Notebook, Now, Plan};
use crate::storage::{Step, Write};

/// Most assets of one kernel session that wait for an item *(tunable)*: an item names at most
/// 16, and a session's producers may upload for several items at once.
pub const MAX_PENDING_ASSETS: usize = 256;

/// The quotas of stored assets, in bytes (client.md "Asset quotas"; spec §9.5, §10.1).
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

/// Which assets a quota counts.
type Scope = Box<dyn Fn(&Asset) -> bool>;

/// One asset the daemon holds or receives.
#[derive(Debug, Clone)]
struct Asset {
    kernel_session: KernelSessionId,
    document: DocumentId,
    media_type: String,
    size: u64,
    /// Bytes received so far.
    received: u64,
    /// Complete and recorded in the store.
    stored: bool,
    /// Complete but refused for a quota: not stored.
    over_quota: bool,
    /// The item that names it.
    item: Option<ItemId>,
    /// When it was last used, on the book's clock.
    used: u64,
}

/// The assets of CROP items the daemon holds (module documentation).
#[derive(Debug, Default)]
pub struct AssetBook {
    assets: HashMap<AssetId, Asset>,
    /// A counter for least-recent use.
    clock: u64,
}

impl AssetBook {
    /// The book of the assets the store holds, used in the order they were made.
    #[must_use]
    pub fn load(mut stored: Vec<StoredAsset>) -> AssetBook {
        stored.sort_by_key(|asset| (asset.created_at, asset.id));
        let mut book = AssetBook::default();
        for asset in stored {
            book.clock += 1;
            book.assets.insert(
                asset.id,
                Asset {
                    kernel_session: asset.kernel_session,
                    document: asset.document,
                    media_type: asset.media_type,
                    size: asset.size,
                    received: asset.size,
                    stored: true,
                    over_quota: false,
                    item: asset.item,
                    used: book.clock,
                },
            );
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

    /// Bytes of stored assets that `counts` selects.
    fn stored_bytes(&self, counts: impl Fn(&Asset) -> bool) -> u64 {
        self.assets
            .values()
            .filter(|asset| asset.stored && counts(asset))
            .map(|asset| asset.size)
            .fold(0, u64::saturating_add)
    }

    /// Stored bytes of the whole book, of one kernel session, of one document (for tests and
    /// diagnostics).
    #[must_use]
    pub fn totals(&self, session: KernelSessionId, document: DocumentId) -> (u64, u64, u64) {
        (
            self.stored_bytes(|_| true),
            self.stored_bytes(|asset| asset.kernel_session == session),
            self.stored_bytes(|asset| asset.document == document),
        )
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

    /// Forgets the assets whose items have gone (their rows went with them).
    fn forget_gone_assets(&mut self) {
        let documents = &self.documents;
        self.assets.assets.retain(|_, asset| match asset.item {
            None => documents.contains_key(&asset.document),
            Some(item) => {
                documents.get(&asset.document).is_some_and(|doc| doc.item(item).is_some())
            }
        });
    }

    /// Drops `asset` from the book and the store (its upload, or its row).
    fn drop_asset(&mut self, id: AssetId, plan: &mut Plan) {
        let Some(asset) = self.assets.assets.remove(&id) else { return };
        if asset.stored {
            plan.write(Write::DeleteAsset(id));
        } else if !asset.over_quota {
            plan.step(Step::AssetDrop(id));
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
        // A part of an asset already recorded: resent after a restart, before its
        // acknowledgement. Nothing to do.
        if self
            .assets
            .assets
            .get(&part.asset)
            .is_some_and(|held| held.kernel_session == id && held.stored)
        {
            return;
        }
        let continues = match self.assets.assets.get(&part.asset) {
            None => part.offset == 0,
            Some(asset) => {
                asset.kernel_session == id
                    && !asset.stored
                    && !asset.over_quota
                    && asset.received == part.offset
                    && asset.size == part.size
                    && asset.media_type == part.media_type
            }
        };
        if !continues {
            tracing::debug!(kernel_session = %id, "an asset part that continues no asset was dropped");
            if self.assets.assets.get(&part.asset).is_some_and(|asset| asset.kernel_session == id) {
                self.drop_asset(part.asset, plan);
            }
            return;
        }
        if !self.assets.assets.contains_key(&part.asset) {
            self.limit_pending(id, plan);
            let used = self.assets.tick();
            self.assets.assets.insert(
                part.asset,
                Asset {
                    kernel_session: id,
                    document,
                    media_type: part.media_type.clone(),
                    size: part.size,
                    received: 0,
                    stored: false,
                    over_quota: false,
                    item: None,
                    used,
                },
            );
        }
        let completes = part.completes();
        let CropAssetPart { asset, offset, data, size, .. } = part;
        if let Some(held) = self.assets.assets.get_mut(&asset) {
            held.received = held.received.saturating_add(data.len() as u64);
        }
        plan.step(Step::AssetPart { asset, offset, size, data });
        if completes {
            self.asset_complete(asset, plan, now);
        }
    }

    /// Keeps a kernel session's assets that wait for an item below [`MAX_PENDING_ASSETS`] by
    /// dropping its oldest one, before a new one starts.
    fn limit_pending(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let pending: Vec<(u64, AssetId)> = self
            .assets
            .assets
            .iter()
            .filter(|(_, asset)| asset.kernel_session == id && asset.item.is_none())
            .map(|(asset_id, asset)| (asset.used, *asset_id))
            .collect();
        if pending.len() >= MAX_PENDING_ASSETS
            && let Some((_, oldest)) = pending.iter().min()
        {
            self.drop_asset(*oldest, plan);
        }
    }

    /// The last part of `asset` arrived: it is recorded once it fits the quotas, else refused.
    fn asset_complete(&mut self, asset: AssetId, plan: &mut Plan, now: Now) {
        self.forget_gone_assets();
        let Some((session, document, size)) =
            self.assets.assets.get(&asset).map(|new| (new.kernel_session, new.document, new.size))
        else {
            return;
        };
        let limits = self.tunables.asset_quotas;
        let quotas: [(Scope, u64); 3] = [
            (Box::new(move |held: &Asset| held.kernel_session == session), limits.per_session),
            (Box::new(move |held: &Asset| held.document == document), limits.per_document),
            (Box::new(|_: &Asset| true), limits.total),
        ];
        let mut evicted = Vec::new();
        // An asset larger than a quota never fits: refused without removing anything.
        let mut fits = quotas.iter().all(|(_, quota)| size <= *quota);
        for (scope, quota) in &quotas {
            if !fits {
                break;
            }
            while self.assets.stored_bytes(scope).saturating_add(size) > *quota {
                // The least recently used of the scope, those of marked runs' items last.
                let victim = self
                    .assets
                    .assets
                    .iter()
                    .filter(|(_, held)| held.stored && scope(held))
                    .min_by_key(|(_, held)| (on_marked_run(&self.documents, held), held.used))
                    .map(|(id, _)| *id);
                let Some(victim) = victim else {
                    fits = false;
                    break;
                };
                if let Some(held) = self.assets.assets.get_mut(&victim) {
                    held.stored = false;
                }
                evicted.push(victim);
            }
            if !fits {
                break;
            }
        }
        for victim in evicted {
            self.assets.assets.remove(&victim);
            plan.write(Write::DeleteAsset(victim));
        }
        let Some(held) = self.assets.assets.get_mut(&asset) else { return };
        if fits {
            held.stored = true;
            plan.write(Write::InsertAsset(StoredAsset {
                id: asset,
                kernel_session: held.kernel_session,
                document: held.document,
                item: None,
                media_type: held.media_type.clone(),
                size: held.size,
                created_at: now.wall,
            }));
        } else {
            tracing::info!(kernel_session = %held.kernel_session, size = held.size, "an asset over its quota was not stored");
            held.over_quota = true;
            plan.step(Step::AssetDrop(asset));
        }
    }

    /// An item of kernel session `id` (module documentation).
    pub(super) fn attach_item(&mut self, id: KernelSessionId, item: CropItem, plan: &mut Plan) {
        let Some(document) = self.document_of_kernel(id) else { return };
        // Assets that are incomplete when an item names them are dropped.
        for asset in &item.assets {
            let incomplete =
                self.assets.assets.get(&asset.id).is_some_and(|held| {
                    held.kernel_session == id && !held.stored && !held.over_quota
                });
            if incomplete {
                self.drop_asset(asset.id, plan);
            }
        }
        let over_quota = item.assets.iter().any(|asset| {
            self.assets
                .assets
                .get(&asset.id)
                .is_some_and(|held| held.kernel_session == id && held.over_quota)
        });
        let item = if over_quota {
            CropItem {
                payload: String::new(),
                state: ItemState::Error("an asset of the item is over its quota".into()),
                assets: Vec::new(),
                ..item
            }
        } else {
            let book = &self.assets.assets;
            item.with_assets_checked(id, |asset| {
                book.get(&asset).filter(|held| held.item.is_none()).map(|held| UploadedAsset {
                    kernel_session: held.kernel_session,
                    media_type: held.media_type.clone(),
                    size: held.size,
                    complete: held.stored,
                })
            })
        };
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
        plan.write(Write::ItemContent {
            item: item.id,
            payload: item.payload,
            fallback_text: item.fallback_text,
        });
    }

    /// Kernel session `id` ended: the assets no item names go (the store drops their rows with
    /// the session's end, `schema_v8.sql`; uploads still open are given up).
    pub(super) fn session_assets_end(&mut self, id: KernelSessionId, plan: &mut Plan) {
        let pending: Vec<(AssetId, bool)> = self
            .assets
            .assets
            .iter()
            .filter(|(_, asset)| asset.kernel_session == id && asset.item.is_none())
            .map(|(asset_id, asset)| (*asset_id, asset.stored || asset.over_quota))
            .collect();
        for (asset, done) in pending {
            self.assets.assets.remove(&asset);
            if !done {
                plan.step(Step::AssetDrop(asset));
            }
        }
    }
}

#[cfg(test)]
#[path = "items_tests.rs"]
mod tests;
