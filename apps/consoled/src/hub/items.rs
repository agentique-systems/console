//! Typed output items in the hub (spec §2.3, §7.4 kind 1, §9.1; host.md "Rich output (1.3)";
//! client.md "Typed output items and assets"): the CROP messages of a host's connection, which
//! the notebook stores and attaches (`crate::notebook::items`), and the fetches of an item's
//! content and an asset's bytes, read on the store thread in order with the writes before them.
//!
//! * `fetch_item(item)` answers the payload and the whole fallback text, at most 1 MB together,
//!   so one frame; `NOT_FOUND` for an item no document holds (never added, or removed), or one
//!   of a surface being deleted (spec §10.5).
//! * `fetch_asset(asset, offset, len)` answers at most `len` (0: the daemon's choice) and
//!   768 KiB from `offset`, at least one byte while any remain, with the asset's size;
//!   `NOT_FOUND` for an asset the store does not hold whole (never complete, or evicted for a
//!   quota), and for one of no item a document holds; `UNSUPPORTED` for an offset beyond its
//!   size. A fetch counts as a use of the asset for the quotas' least-recent order.

use console_domain::ids::{AssetId, ItemId, KernelSessionId};
use console_domain::limits::MAX_ASSET_PART_BYTES;
use console_protocol::client::pb;
use console_protocol::common::convert::id;
use console_protocol::common::{ErrorCode, RemoteError, WireId as _};
use console_protocol::host::CropReceipt;

use super::{ConnId, Hub, Next, Outcome, message};
use crate::notebook::Plan;
use crate::ops::Answer;
use crate::serving::FETCH_REPLY_BYTES;
use crate::storage::{Permit, Step};

fn refuse(error: RemoteError) -> Outcome {
    Outcome::Now(Answer::Error(error.into()), Next::Continue)
}

fn not_found(what: &str) -> RemoteError {
    RemoteError::new(ErrorCode::NotFound, format!("no such {what}"))
}

fn internal(error: impl std::fmt::Display) -> RemoteError {
    RemoteError::new(ErrorCode::Internal, error.to_string())
}

impl Hub {
    /// One reliable CROP message of the host of `kernel` (host 1.3), with the place in the
    /// store's queue its caller reserved.
    pub fn host_crop(
        &mut self,
        kernel: KernelSessionId,
        seq: u64,
        receipt: CropReceipt,
        credit: u64,
        permit: Permit,
    ) {
        self.plan_with(permit, |notebook, now| {
            notebook.host_crop(kernel, seq, receipt, credit, now)
        });
    }

    /// Whether a document of a surface that is not being deleted holds `item`.
    fn holds_item(&self, item: ItemId) -> bool {
        self.core.as_ref().is_some_and(|core| {
            core.notebook.documents.values().any(|document| {
                document.item(item).is_some()
                    && !core.notebook.deleting.contains(&document.surface())
            })
        })
    }

    /// `fetch_item` (module documentation).
    pub(super) fn fetch_item(
        &mut self,
        conn: ConnId,
        request_id: u64,
        fetch: &pb::FetchItem,
    ) -> Outcome {
        let item: ItemId = match id("item", &fetch.item) {
            Ok(item) => item,
            Err(error) => {
                return refuse(RemoteError::new(ErrorCode::Unsupported, error.to_string()));
            }
        };
        if !self.holds_item(item) {
            return refuse(not_found("item"));
        }
        let Some(reply) = self.reply_slot(conn, FETCH_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let answer = match store.item_content(item) {
                Ok(Some((payload, fallback_text))) => Answer::ItemContent(pb::ItemContent {
                    item: item.to_wire(),
                    payload,
                    fallback_text,
                }),
                Ok(None) => Answer::Error(not_found("item").into()),
                Err(error) => Answer::Error(internal(error).into()),
            };
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }

    /// `fetch_asset` (module documentation).
    pub(super) fn fetch_asset(
        &mut self,
        conn: ConnId,
        request_id: u64,
        fetch: &pb::FetchAsset,
    ) -> Outcome {
        let asset: AssetId = match id("asset", &fetch.asset) {
            Ok(asset) => asset,
            Err(error) => {
                return refuse(RemoteError::new(ErrorCode::Unsupported, error.to_string()));
            }
        };
        let served = self.core.as_ref().is_some_and(|core| {
            core.notebook.documents.values().any(|document| {
                !core.notebook.deleting.contains(&document.surface())
                    && document.items().any(|item| item.assets.iter().any(|held| held.id == asset))
            })
        });
        if !served {
            return refuse(not_found("asset"));
        }
        if let Some(core) = self.core.as_mut() {
            core.notebook.asset_used(asset);
        }
        let len = match usize::try_from(fetch.len).unwrap_or(usize::MAX) {
            0 => MAX_ASSET_PART_BYTES,
            len => len.min(MAX_ASSET_PART_BYTES),
        };
        let offset = fetch.offset;
        let Some(reply) = self.reply_slot(conn, FETCH_REPLY_BYTES) else {
            return Outcome::Read(Plan::default());
        };
        let mut plan = Plan::default();
        plan.step(Step::Read(Box::new(move |store| {
            let answer = match store.read_asset(asset, offset, len) {
                Ok(Some(bytes)) if offset > bytes.size => Answer::Error(
                    RemoteError::new(ErrorCode::Unsupported, "an offset beyond the asset").into(),
                ),
                Ok(Some(bytes)) => Answer::AssetPart(pb::AssetPart {
                    asset: asset.to_wire(),
                    offset,
                    data: bytes.data,
                    size: bytes.size,
                }),
                Ok(None) => Answer::Error(not_found("asset").into()),
                Err(error) => Answer::Error(internal(error).into()),
            };
            let _ = reply.reply(message(request_id, answer));
        })));
        Outcome::Read(plan)
    }
}
