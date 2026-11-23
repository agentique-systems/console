//! What a pane holds of typed output items and recognized output, and the work they need
//! (spec §9.1–§9.5). GPUI-free: the notebook model owns one, the pane runs its [`Work`] on a
//! background thread and hands the [`Done`]s back.
//!
//! # Items
//!
//! An item's descriptor is document metadata; its content is fetched once it is in view
//! ([`DaemonRequest::FetchItem`]) and read off the window's thread ([`Job::Read`]): a table is
//! parsed, Markdown rendered, text wrapped. An image's asset is fetched next
//! ([`DaemonRequest::FetchImage`]; the link refuses it from its first part when its header
//! is over a quota), counted at its decoding's peak against its kernel session's budget
//! ([`peak_bytes`], [`ImageBudget`]), and decoded off the window's thread ([`Job::Decode`]),
//! at most [`MAX_CONCURRENT_DECODES`] at once in the process. Whatever cannot be shown (an
//! error item, a kind or version this window does not know, a payload it cannot read, an image
//! refused or gone, work that failed) shows its fallback text and why.
//!
//! # Bounds shared by the panes (spec §9.5, §10.3)
//!
//! The image budget and what read contents take are per kernel session across every pane of
//! the window's process ([`Shared`]): a pane made by the window shares the one handle
//! ([`RichStore::with_shared`]). An image is evicted for another's room only when no pane has
//! it in view and it is not being decoded; the pane that holds it drops its pixels. A decode's
//! memory stays counted until the decode ends, even when its image is let go meanwhile. Read
//! contents are counted as what they take parsed ([`ItemView::bytes`]); beyond
//! [`MAX_HELD_CONTENT_BYTES`] for a session, the items out of view shown longest ago are let go
//! and fetched again when they come back. Every job runs
//! under `catch_unwind`: a panic on hostile content becomes an error item or no view, never a
//! crash. What a store asked the link for is cancelled when the store goes ([`Cancel`]).
//!
//! # Rows
//!
//! An item takes a title row and its body's rows ([`RichStore::item_rows`]): a table one row
//! for its column names and one per row, an image as many rows as its picture is high, text
//! and Markdown their rows at the pane's width. Before its content is here, an item is counted
//! by the lines of its fallback preview. A cell's items, and its recognized view with the
//! switch that offers it, are laid out as [`Block`]s below its output.
//!
//! # Recognized output (spec §9.3)
//!
//! A finished run's whole output of at most 10 MB is recognized once, while its cell is in
//! view, off the window's thread ([`Job::Recognize`]). A run recognized as JSON, CSV/TSV, or
//! Markdown offers its rendered view in a switch row; the plain output stays the default, and
//! the view never changes the output.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use console_domain::ids::{ItemId, KernelSessionId, RunId};
use console_domain::item::{AssetRef, ItemState, OutputItem};
use console_protocol::client::ItemContent;

use super::image::{
    DecodedImage, ImageBudget, ImageKey, ImageRefusal, decode, fit_size, peak_bytes,
};
use super::recognize::{Format, Recognized, recognize};
use super::table::{Copied, Sort, TableView, next_sort};
use super::text::text_rows;
use crate::daemon::DaemonRequest;
use crate::markdown::{self, Rendered};

/// The tallest an image is drawn, in logical pixels *(tunable)*.
pub const MAX_IMAGE_HEIGHT_PX: f32 = 360.;

/// Rows an image takes while its size is not known *(tunable)*.
pub const DEFAULT_IMAGE_ROWS: u64 = 8;

/// Rendered views of recognized output a pane keeps at once *(tunable)*, also bounded by
/// [`MAX_HELD_CONTENT_BYTES`] together; an older one is recognized again when it is asked for.
pub const RECOGNIZED_VIEWS_KEPT: usize = 2;

/// The most bytes the read contents of one kernel session's items take, parsed, across the
/// panes *(tunable)*: beyond it, items out of view shown longest ago are let go and fetched
/// again when they come back into view (spec §10.3: memory is bounded).
pub const MAX_HELD_CONTENT_BYTES: usize = 64 * 1024 * 1024;

/// The most images decoded at once in the process *(tunable)*: each decode takes its peak.
pub const MAX_CONCURRENT_DECODES: usize = 2;

/// The largest copy of a table, in bytes *(tunable)*; a larger one is cut at a row and the
/// notice says so.
pub const MAX_COPY_BYTES: usize = 16 * 1024 * 1024;

/// The kinds of CROP v1 this window renders (spec §9.1).
const TABLE: &str = "console.table";
const IMAGE: &str = "console.image";
const MARKDOWN: &str = "console.markdown";
const TEXT: &str = "console.text";

/// What the item says when the work that reads it failed.
const READ_FAILED: &str = "the item could not be read";

/// How the pane lays items out: its width in terminal columns, a column's width and a row's
/// height in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RichLayout {
    /// Terminal columns across the pane.
    pub cols: u32,
    /// Width of one terminal column, in logical pixels.
    pub cell_px: f32,
    /// Height of one row, in logical pixels.
    pub row_px: f32,
}

impl Default for RichLayout {
    fn default() -> Self {
        Self { cols: 80, cell_px: 8., row_px: 16. }
    }
}

/// What every pane of the window's process shares (module documentation): the image budget,
/// what the read contents of each kernel session take, and the decodes running.
#[derive(Debug, Default)]
pub struct Shared {
    budget: ImageBudget,
    contents: HashMap<KernelSessionId, usize>,
    decoding: usize,
    /// The window's clock: a tick a frame of any pane (the budget's "shown longest ago").
    clock: u64,
    /// The items each store (pane) has in view: their images are not evicted.
    in_view: HashMap<u64, HashSet<ItemId>>,
    /// The images being decoded: not evicted, their memory is in use.
    running: HashSet<ImageKey>,
    /// Images being decoded whose store is gone: given back when the decode ends.
    orphans: HashSet<ImageKey>,
    /// Images evicted for another's room, by store: the store forgets them.
    evicted: HashMap<u64, Vec<ItemId>>,
}

impl Shared {
    /// Takes `bytes` for `image` of `session` in the budget, evicting the session's images no
    /// pane has in view and not being decoded, least recently shown first; their stores
    /// forget them ([`RichStore::forget_evicted`]).
    fn reserve(
        &mut self,
        session: KernelSessionId,
        image: ImageKey,
        bytes: u64,
    ) -> Result<(), ImageRefusal> {
        let mut kept = self.running.clone();
        for (store, items) in &self.in_view {
            kept.extend(items.iter().map(|item| (*store, *item)));
        }
        for (store, item) in self.budget.reserve(session, image, bytes, self.clock, &kept)? {
            self.evicted.entry(store).or_default().push(item);
        }
        Ok(())
    }

    /// A session's images' bytes, at their peak while decoding and as kept afterwards.
    #[must_use]
    pub fn image_bytes(&self, session: KernelSessionId) -> u64 {
        self.budget.used(session)
    }

    /// What a session's read contents take, across the panes.
    #[must_use]
    pub fn content_bytes(&self, session: KernelSessionId) -> usize {
        self.contents.get(&session).copied().unwrap_or(0)
    }
}

/// A handle on [`Shared`]: the panes of a window's process hold the same one.
pub type SharedRich = Rc<RefCell<Shared>>;

/// A running decode's place among [`MAX_CONCURRENT_DECODES`]: given back when dropped, whether
/// its result arrives or not. The decode's memory is counted until then; when its store is
/// gone, it is given back here.
#[derive(Debug)]
pub struct DecodeSlot {
    shared: SharedRich,
    image: ImageKey,
}

impl Drop for DecodeSlot {
    fn drop(&mut self) {
        let mut shared = self.shared.borrow_mut();
        shared.decoding = shared.decoding.saturating_sub(1);
        shared.running.remove(&self.image);
        if shared.orphans.remove(&self.image) {
            shared.budget.release(self.image);
        }
    }
}

/// Tells the link's thread that what a store asked for is no longer wanted: its pane closed or
/// shows another surface (the fetch of a large asset or output stops between its parts).
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// Whether the store that asked is gone.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Two requests are the same whatever their tokens' state when they name the same one.
impl PartialEq for Cancel {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Cancel {}

/// A table the window shows: an item's, or a run's recognized view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TableKey {
    /// A `console.table` item.
    Item(ItemId),
    /// The table a run's output was recognized as.
    Run(RunId),
}

/// An image item's payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageItem {
    /// Its asset.
    pub asset: AssetRef,
    /// The size the producer declared (untrusted: used only until the image is decoded).
    pub declared: Option<(u32, u32)>,
    /// Its alternative text, when the producer gave one.
    pub alt: String,
}

/// What an item shows.
#[derive(Debug, Clone, PartialEq)]
pub enum Body {
    /// A table.
    Table(Arc<TableView>),
    /// An image, decoded separately.
    Image(ImageItem),
    /// Rendered Markdown.
    Markdown(Arc<Rendered>),
    /// Text: a `console.text` item, or the fallback text of an item that cannot be shown.
    Text(Arc<Rendered>),
}

/// An item, read.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemView {
    /// What it shows.
    pub body: Body,
    /// Why it shows its fallback text, when it does (an error item, an unknown kind or
    /// version, a payload that could not be read).
    pub error: Option<String>,
    /// Its whole fallback text (spec §9.1: for accessibility, search, and copy).
    pub fallback: Arc<str>,
    /// Its fallback text as rows, shown when its body cannot be.
    pub fallback_rows: Arc<Rendered>,
    /// The width its rows were made for.
    pub cols: u32,
    /// What it takes in memory, parsed, about: its texts, rows, and cells.
    pub bytes: usize,
    /// The Markdown or text source of the body, kept to lay it out again at another width.
    source: Option<Arc<str>>,
}

/// Where an item's content is.
#[derive(Debug, Clone)]
enum Content {
    /// Asked for.
    Asked,
    /// Being read off the window's thread.
    Reading,
    /// Read.
    Ready(Arc<ItemView>),
    /// It could not be fetched (`None`: its fallback preview shows) or read (why).
    Failed(Option<String>),
}

/// Where an image's pixels are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageState {
    /// Its asset is being fetched.
    Fetching,
    /// It is waiting for a decode's place, or being decoded off the window's thread.
    Decoding,
    /// Decoded: the pane holds the pixels; this is their size and the image's own.
    Ready {
        /// The image's width.
        width: u32,
        /// The image's height.
        height: u32,
    },
    /// Refused or gone: the item shows its fallback text and why.
    Refused(ImageRefusal),
}

/// One table's sort.
#[derive(Debug, Clone, Default)]
struct TableState {
    /// The sort asked for.
    sort: Option<Sort>,
    /// The order of `shown` (`None`: the producer's).
    order: Option<Arc<Vec<u32>>>,
    /// The sort the order is for.
    shown: Option<Sort>,
    /// The column the keyboard is on.
    column: usize,
    /// A sort is being made off the window's thread: a later one waits for it.
    sorting: bool,
}

/// What a run's output was recognized as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recognition {
    /// To be fetched and recognized.
    Wanted,
    /// Being fetched or recognized.
    Busy,
    /// Recognized: what it is, if anything.
    Done(Option<Format>),
}

/// A recognized run's rendered view.
#[derive(Debug, Clone)]
pub enum RecognizedView {
    /// A table.
    Table(Arc<TableView>),
    /// Rendered Markdown, and the width it was rendered at.
    Markdown {
        /// The output.
        source: Arc<str>,
        /// Its rows.
        rendered: Arc<Rendered>,
        /// The width.
        cols: u32,
    },
}

impl RecognizedView {
    /// What it takes in memory, about.
    #[must_use]
    pub fn bytes(&self) -> usize {
        match self {
            RecognizedView::Table(table) => table.bytes(),
            RecognizedView::Markdown { source, rendered, .. } => {
                source.len().saturating_add(rendered_bytes(rendered))
            }
        }
    }
}

/// What rendered rows take in memory, about.
#[must_use]
pub fn rendered_bytes(rendered: &Rendered) -> usize {
    let spans = |row: &markdown::Row| {
        row.spans
            .iter()
            .map(|span| span.text.len() + size_of::<markdown::Span>())
            .fold(0, usize::saturating_add)
    };
    rendered
        .rows
        .iter()
        .map(|row| spans(row) + size_of::<markdown::Row>())
        .chain(rendered.links.iter().map(String::len))
        .fold(0, usize::saturating_add)
}

/// Work for a background thread.
#[derive(Debug, Clone)]
pub enum Job {
    /// Reads an item's content into what it shows.
    Read {
        /// The item's descriptor.
        item: Box<OutputItem>,
        /// Its content.
        content: Box<ItemContent>,
        /// The pane's width.
        cols: u32,
    },
    /// Lays an item's Markdown or text out again at another width.
    Relayout {
        /// The item.
        item: ItemId,
        /// What it was.
        view: Arc<ItemView>,
        /// The new width.
        cols: u32,
    },
    /// Decodes an image within the quotas.
    Decode {
        /// The item.
        item: ItemId,
        /// The asset's bytes.
        bytes: Arc<Vec<u8>>,
    },
    /// Sorts a table.
    Sort {
        /// The table.
        key: TableKey,
        /// Its rows.
        table: Arc<TableView>,
        /// The sort.
        sort: Option<Sort>,
    },
    /// Copies a table as tab-separated text, at most [`MAX_COPY_BYTES`].
    Copy {
        /// The table.
        key: TableKey,
        /// Its rows.
        table: Arc<TableView>,
        /// The order they are shown in (`None`: the producer's).
        order: Option<Arc<Vec<u32>>>,
    },
    /// Recognizes a run's whole output.
    Recognize {
        /// The run.
        run: RunId,
        /// Its output.
        text: String,
        /// The pane's width (for Markdown).
        cols: u32,
    },
    /// Renders a run's recognized Markdown again at another width.
    Render {
        /// The run.
        run: RunId,
        /// Its output.
        source: Arc<str>,
        /// The new width.
        cols: u32,
    },
}

/// A [`Job`] and, for a decode, its place among the decodes running: the pane keeps the place
/// until the job is done.
#[derive(Debug)]
pub struct Work {
    /// The job, for a background thread.
    pub job: Job,
    /// The decode's place, if it is a decode.
    pub slot: Option<DecodeSlot>,
}

/// Names what a job was about, for when it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKey {
    /// An item's content (read or laid out again).
    Item(ItemId),
    /// An image's decoding.
    Image(ItemId),
    /// A table's sort.
    Sort(TableKey),
    /// A table's copy.
    Copy(TableKey),
    /// A run's recognized output (recognized or rendered again).
    Run(RunId),
}

/// What a [`Job`] found.
#[derive(Debug)]
pub enum Done {
    /// An item, read.
    Read {
        /// The item.
        item: ItemId,
        /// What it shows.
        view: ItemView,
    },
    /// An image, decoded or refused.
    Decoded {
        /// The item.
        item: ItemId,
        /// The pixels, or why not.
        image: Result<DecodedImage, ImageRefusal>,
    },
    /// A table's order.
    Sorted {
        /// The table.
        key: TableKey,
        /// The sort.
        sort: Option<Sort>,
        /// The rows in that order.
        order: Vec<u32>,
    },
    /// A table, copied.
    Copied {
        /// The table.
        key: TableKey,
        /// Its copy.
        copied: Copied,
    },
    /// A run's output, recognized.
    Recognized {
        /// The run.
        run: RunId,
        /// What it is, and its view.
        view: Option<(Format, RecognizedView)>,
    },
    /// A run's recognized Markdown, rendered again.
    Rendered {
        /// The run.
        run: RunId,
        /// The new rendering.
        view: RecognizedView,
    },
    /// The job panicked (hostile content found a bug): what it was about.
    Failed(JobKey),
}

/// What a finished job gives the pane besides what the store keeps.
#[derive(Debug)]
pub enum Outcome {
    /// A decoded image's pixels, for the pane to keep and draw.
    Image(ItemId, DecodedImage),
    /// A table copied, for the clipboard.
    Copied(Copied),
    /// A table could not be copied.
    CopyFailed,
}

impl Job {
    /// What the job is about.
    #[must_use]
    pub fn key(&self) -> JobKey {
        match self {
            Job::Read { item, .. } => JobKey::Item(item.id),
            Job::Relayout { item, .. } => JobKey::Item(*item),
            Job::Decode { item, .. } => JobKey::Image(*item),
            Job::Sort { key, .. } => JobKey::Sort(*key),
            Job::Copy { key, .. } => JobKey::Copy(*key),
            Job::Recognize { run, .. } | Job::Render { run, .. } => JobKey::Run(*run),
        }
    }

    /// Does the work: call it off the window's thread. A panic is caught and becomes
    /// [`Done::Failed`] (a panic must not unwind out of the executor's thread).
    #[must_use]
    pub fn run(self) -> Done {
        let key = self.key();
        guarded(key, move || self.work())
    }

    fn work(self) -> Done {
        match self {
            Job::Read { item, content, cols } => {
                Done::Read { item: item.id, view: read(&item, &content, cols) }
            }
            Job::Relayout { item, view, cols } => Done::Read { item, view: relayout(&view, cols) },
            Job::Decode { item, bytes } => Done::Decoded { item, image: decode(&bytes) },
            Job::Sort { key, table, sort } => {
                Done::Sorted { key, sort, order: table.sorted_order(sort) }
            }
            Job::Copy { key, table, order } => Done::Copied {
                key,
                copied: table.tsv_within(order.as_deref().map(Vec::as_slice), MAX_COPY_BYTES),
            },
            Job::Recognize { run, text, cols } => {
                let view = recognize(&text).map(|recognized| {
                    let format = recognized.format();
                    let view = match recognized {
                        Recognized::Table { table, .. } => RecognizedView::Table(Arc::new(table)),
                        Recognized::Markdown { source } => RecognizedView::Markdown {
                            rendered: Arc::new(markdown::render(&source, cols)),
                            source: source.into(),
                            cols,
                        },
                    };
                    (format, view)
                });
                Done::Recognized { run, view }
            }
            Job::Render { run, source, cols } => {
                let rendered = Arc::new(markdown::render(&source, cols));
                Done::Rendered { run, view: RecognizedView::Markdown { source, rendered, cols } }
            }
        }
    }
}

/// Runs `work`, turning a panic into [`Done::Failed`] of `key`.
pub fn guarded(key: JobKey, work: impl FnOnce() -> Done) -> Done {
    catch_unwind(AssertUnwindSafe(work)).unwrap_or(Done::Failed(key))
}

/// What a read item takes, about: its fallback text and rows, its body, its source.
fn view_bytes(view: &ItemView) -> usize {
    let body = match &view.body {
        Body::Table(table) => table.bytes(),
        Body::Image(image) => image.alt.len(),
        Body::Markdown(rendered) | Body::Text(rendered) => rendered_bytes(rendered),
    };
    view.fallback
        .len()
        .saturating_add(rendered_bytes(&view.fallback_rows))
        .saturating_add(body)
        .saturating_add(view.source.as_ref().map_or(0, |source| source.len()))
}

/// Reads an item's content (module documentation, "Items").
fn read(item: &OutputItem, content: &ItemContent, cols: u32) -> ItemView {
    let fallback: Arc<str> = content.fallback_text.as_str().into();
    let fallback_rows = Arc::new(text_rows(&fallback, cols));
    let shows_fallback = |error: String| ItemView {
        body: Body::Text(Arc::clone(&fallback_rows)),
        error: Some(error),
        fallback: Arc::clone(&fallback),
        fallback_rows: Arc::clone(&fallback_rows),
        cols,
        bytes: 0,
        source: None,
    };
    let view = |body: Body, source: Option<Arc<str>>| ItemView {
        body,
        error: None,
        fallback: Arc::clone(&fallback),
        fallback_rows: Arc::clone(&fallback_rows),
        cols,
        bytes: 0,
        source,
    };
    let mut read = if let ItemState::Error(reason) = &item.state {
        shows_fallback(reason.clone())
    } else if item.schema_version != 1
        || ![TABLE, IMAGE, MARKDOWN, TEXT].contains(&item.kind.as_str())
    {
        shows_fallback(format!(
            "{} version {} is not a kind this window shows",
            item.kind, item.schema_version
        ))
    } else {
        let payload: Option<serde_json::Value> = serde_json::from_str(&content.payload).ok();
        let text_field = |field: &str| -> Option<String> {
            match payload.as_ref()?.get(field)? {
                serde_json::Value::String(text) => Some(text.clone()),
                _ => None,
            }
        };
        match item.kind.as_str() {
            TABLE => match TableView::from_payload(&content.payload) {
                Ok(table) => view(Body::Table(Arc::new(table)), None),
                Err(why) => shows_fallback(why),
            },
            IMAGE => match image_item(item, payload.as_ref()) {
                Some(image) => view(Body::Image(image), None),
                None => shows_fallback("the image item is not valid".to_owned()),
            },
            MARKDOWN => {
                let source: Arc<str> =
                    text_field("markdown").map_or(Arc::clone(&fallback), Into::into);
                view(Body::Markdown(Arc::new(markdown::render(&source, cols))), Some(source))
            }
            _ => {
                let source: Arc<str> = text_field("text").map_or(Arc::clone(&fallback), Into::into);
                view(Body::Text(Arc::new(text_rows(&source, cols))), Some(source))
            }
        }
    };
    read.bytes = view_bytes(&read);
    read
}

/// An item's Markdown or text laid out again at `cols`.
fn relayout(view: &ItemView, cols: u32) -> ItemView {
    let fallback_rows = Arc::new(text_rows(&view.fallback, cols));
    let body = match (&view.body, &view.source) {
        (Body::Markdown(_), Some(source)) => {
            Body::Markdown(Arc::new(markdown::render(source, cols)))
        }
        (Body::Text(_), Some(source)) => Body::Text(Arc::new(text_rows(source, cols))),
        (Body::Text(_), None) => Body::Text(Arc::clone(&fallback_rows)),
        (body, _) => body.clone(),
    };
    let mut laid = ItemView { body, fallback_rows, cols, ..view.clone() };
    laid.bytes = view_bytes(&laid);
    laid
}

/// An image item's payload: `{"asset": n, "width": w, "height": h, "alt": "..."}`, its asset
/// one of the descriptor's of an image type.
fn image_item(item: &OutputItem, payload: Option<&serde_json::Value>) -> Option<ImageItem> {
    let payload = payload?;
    let index = usize::try_from(payload.get("asset")?.as_u64()?).ok()?;
    let asset = item.assets.get(index)?.clone();
    if !asset.media_type.starts_with("image/") {
        return None;
    }
    let side = |field: &str| payload.get(field).and_then(serde_json::Value::as_u64);
    let declared = match (side("width"), side("height")) {
        (Some(w), Some(h)) => Some((u32::try_from(w).ok()?, u32::try_from(h).ok()?)),
        _ => None,
    };
    let alt = payload.get("alt").and_then(serde_json::Value::as_str).unwrap_or_default();
    Some(ImageItem { asset, declared, alt: markdown::visible(alt).replace('\n', " ") })
}

/// One part of what a cell shows below its output, in order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Block {
    /// The switch that offers a recognized run's rendered view (one row).
    Switch {
        /// The run.
        run: RunId,
        /// What its output was recognized as.
        format: Format,
        /// Whether the view is shown.
        on: bool,
    },
    /// A run's rendered view, in place of its output.
    Recognized {
        /// The run.
        run: RunId,
    },
    /// An item: its title row, then its body.
    Item {
        /// The item.
        item: ItemId,
    },
}

/// Gives each store its own number: two panes that show one item hold their own pixels.
static NEXT_STORE: AtomicU64 = AtomicU64::new(1);

/// The pane's typed output items and recognized output (module documentation).
#[derive(Debug)]
pub struct RichStore {
    /// This store, among the window's.
    id: u64,
    shared: SharedRich,
    cancel: Cancel,
    layout: RichLayout,
    content: HashMap<ItemId, Content>,
    /// The kernel session of each item whose content is held.
    content_sessions: HashMap<ItemId, KernelSessionId>,
    images: HashMap<ItemId, ImageState>,
    /// The kernel session of each image the budget holds.
    image_sessions: HashMap<ItemId, KernelSessionId>,
    /// Decodes waiting for a place.
    decodes: VecDeque<Job>,
    tables: HashMap<TableKey, TableState>,
    recognitions: HashMap<RunId, Recognition>,
    /// Rendered views, most recently made last.
    views: VecDeque<(RunId, Arc<RecognizedView>)>,
    /// Runs whose cell shows the rendered view.
    alternative: HashSet<RunId>,
    /// Runs whose rendered view is shown once it is recognized again.
    show_when_done: HashSet<RunId>,
    /// The items in view in the last frame.
    in_view: HashSet<ItemId>,
    /// Items being laid out again at a new width.
    relayout: HashSet<ItemId>,
    /// The frame each item was last in view.
    last_shown: HashMap<ItemId, u64>,
    /// Recognized Markdown being rendered again at a new width.
    rerender: HashSet<RunId>,
    frame: u64,
    jobs: Vec<Job>,
    /// Images whose pixels the pane drops.
    dropped: Vec<ItemId>,
    /// Images let go while their decode runs: their memory stays counted until it ends, and
    /// the result is dropped.
    discarding: HashSet<ItemId>,
    /// Tables being copied: another copy waits until this one is done.
    copying: HashSet<TableKey>,
}

impl Default for RichStore {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for RichStore {
    /// Gives back what the store counted in the shared bounds, and cancels what it asked for.
    fn drop(&mut self) {
        self.cancel.cancel();
        let items: Vec<ItemId> = self.content.keys().copied().collect();
        for item in items {
            self.take_content(item);
        }
        let mut shared = self.shared.borrow_mut();
        shared.in_view.remove(&self.id);
        shared.evicted.remove(&self.id);
        for item in self.images.keys() {
            let image = (self.id, *item);
            // A decode running keeps its memory until it ends (`DecodeSlot`).
            if shared.running.contains(&image) {
                shared.orphans.insert(image);
            } else {
                shared.budget.release(image);
            }
        }
    }
}

impl RichStore {
    /// An empty store with bounds of its own (a window's panes share theirs:
    /// [`Self::with_shared`]).
    #[must_use]
    pub fn new() -> Self {
        Self::with_shared(SharedRich::default())
    }

    /// An empty store that counts in `shared`, the bounds of the window's process.
    #[must_use]
    pub fn with_shared(shared: SharedRich) -> Self {
        Self {
            id: NEXT_STORE.fetch_add(1, Ordering::Relaxed),
            shared,
            cancel: Cancel::default(),
            layout: RichLayout::default(),
            content: HashMap::new(),
            content_sessions: HashMap::new(),
            images: HashMap::new(),
            image_sessions: HashMap::new(),
            decodes: VecDeque::new(),
            tables: HashMap::new(),
            recognitions: HashMap::new(),
            views: VecDeque::new(),
            alternative: HashSet::new(),
            show_when_done: HashSet::new(),
            in_view: HashSet::new(),
            relayout: HashSet::new(),
            last_shown: HashMap::new(),
            rerender: HashSet::new(),
            frame: 0,
            jobs: Vec::new(),
            dropped: Vec::new(),
            discarding: HashSet::new(),
            copying: HashSet::new(),
        }
    }

    /// An empty store that counts in the same shared bounds (the pane shows another surface).
    /// Dropping this one gives back what it counted and cancels what it asked for.
    #[must_use]
    pub fn fresh(&self) -> Self {
        let mut fresh = Self::with_shared(Rc::clone(&self.shared));
        fresh.layout = self.layout;
        fresh
    }

    /// The shared bounds this store counts in.
    #[must_use]
    pub fn shared(&self) -> &SharedRich {
        &self.shared
    }

    /// The token the link's fetches for this store carry ([`Cancel`]).
    #[must_use]
    pub fn cancel(&self) -> &Cancel {
        &self.cancel
    }

    /// The pane's layout.
    #[must_use]
    pub fn layout(&self) -> RichLayout {
        self.layout
    }

    /// Lays items out at a new width or row height; Markdown and text are laid out again,
    /// off the window's thread, as they come into view.
    pub fn set_layout(&mut self, layout: RichLayout) {
        self.layout = layout;
    }

    /// A new connection: what was asked on the one before is asked again.
    pub fn connected(&mut self) {
        let asked: Vec<ItemId> = self
            .content
            .iter()
            .filter(|(_, content)| matches!(content, Content::Asked | Content::Failed(None)))
            .map(|(item, _)| *item)
            .collect();
        for item in asked {
            self.take_content(item);
        }
        let fetching: Vec<ItemId> = self
            .images
            .iter()
            .filter(|(_, state)| **state == ImageState::Fetching)
            .map(|(item, _)| *item)
            .collect();
        for item in fetching {
            self.forget_image(item);
        }
        for recognition in self.recognitions.values_mut() {
            if *recognition == Recognition::Busy {
                *recognition = Recognition::Wanted;
            }
        }
    }

    // ---- items ---------------------------------------------------------------------------

    /// The item as read, once it is.
    #[must_use]
    pub fn view(&self, item: ItemId) -> Option<&Arc<ItemView>> {
        match self.content.get(&item)? {
            Content::Ready(view) => Some(view),
            _ => None,
        }
    }

    /// Why the item could not be read, when the work that reads it failed.
    #[must_use]
    pub fn failure(&self, item: ItemId) -> Option<&str> {
        match self.content.get(&item)? {
            Content::Failed(Some(why)) => Some(why),
            _ => None,
        }
    }

    /// The state of an image item's pixels.
    #[must_use]
    pub fn image(&self, item: ItemId) -> Option<ImageState> {
        self.images.get(&item).copied()
    }

    /// Whether the store holds anything of `item`.
    #[must_use]
    pub fn knows(&self, item: ItemId) -> bool {
        self.content.contains_key(&item) || self.images.contains_key(&item)
    }

    /// Puts `content` for `item`, keeping the shared count of what read contents take.
    fn put_content(&mut self, item: ItemId, content: Content) {
        let new = match &content {
            Content::Ready(view) => view.bytes,
            _ => 0,
        };
        let old = match self.content.insert(item, content) {
            Some(Content::Ready(view)) => view.bytes,
            _ => 0,
        };
        self.count_content(item, new, old);
    }

    /// Lets go of `item`'s content, keeping the shared count.
    fn take_content(&mut self, item: ItemId) {
        let old = match self.content.remove(&item) {
            Some(Content::Ready(view)) => view.bytes,
            _ => 0,
        };
        self.count_content(item, 0, old);
        self.content_sessions.remove(&item);
    }

    fn count_content(&mut self, item: ItemId, new: usize, old: usize) {
        let Some(session) = self.content_sessions.get(&item).copied() else { return };
        let mut shared = self.shared.borrow_mut();
        let held = shared.contents.entry(session).or_default();
        *held = held.saturating_sub(old).saturating_add(new);
        if *held == 0 {
            shared.contents.remove(&session);
        }
    }

    /// The rows `item` takes: its title row and its body (module documentation, "Rows").
    #[must_use]
    pub fn item_rows(&self, item: &OutputItem) -> u64 {
        let body = match self.view(item.id) {
            None => item.fallback_preview.lines().count().max(1) as u64,
            Some(view) => match &view.body {
                Body::Table(table) => 1 + table.row_count() as u64,
                Body::Markdown(rows) | Body::Text(rows) => rows.rows.len().max(1) as u64,
                Body::Image(image) => match self.image(item.id) {
                    Some(ImageState::Refused(_)) => view.fallback_rows.rows.len().max(1) as u64,
                    Some(ImageState::Ready { width, height }) => self.image_rows(width, height),
                    _ => match image.declared {
                        Some((width, height)) => self.image_rows(width, height),
                        None => DEFAULT_IMAGE_ROWS,
                    },
                },
            },
        };
        1 + body
    }

    /// The size an image is drawn at, in logical pixels.
    #[must_use]
    pub fn image_size(&self, width: u32, height: u32) -> (f32, f32) {
        let max_width = self.layout.cols as f32 * self.layout.cell_px;
        fit_size(width, height, max_width, MAX_IMAGE_HEIGHT_PX)
    }

    fn image_rows(&self, width: u32, height: u32) -> u64 {
        let (_, shown) = self.image_size(width, height);
        (shown / self.layout.row_px.max(1.)).ceil().max(1.) as u64
    }

    /// The items `in_view` (in view in this frame, with its margin): their contents and
    /// images are asked for, their Markdown and text laid out again at a new width. Returns
    /// the requests to send.
    pub fn frame(&mut self, in_view: &[&OutputItem]) -> Vec<DaemonRequest> {
        self.forget_evicted();
        self.frame += 1;
        self.in_view = in_view.iter().map(|item| item.id).collect();
        {
            let mut shared = self.shared.borrow_mut();
            shared.clock += 1;
            let now = shared.clock;
            for item in in_view {
                shared.budget.shown((self.id, item.id), now);
            }
            shared.in_view.insert(self.id, self.in_view.clone());
        }
        let mut requests = Vec::new();
        for item in in_view {
            self.last_shown.insert(item.id, self.frame);
            match self.content.get(&item.id) {
                None => {
                    self.content.insert(item.id, Content::Asked);
                    requests.push(DaemonRequest::FetchItem(item.id));
                }
                Some(Content::Ready(view)) => {
                    let view = Arc::clone(view);
                    // The view shown so far stays until the new one is made.
                    if view.cols != self.layout.cols && self.relayout.insert(item.id) {
                        let cols = self.layout.cols;
                        self.jobs.push(Job::Relayout {
                            item: item.id,
                            view: Arc::clone(&view),
                            cols,
                        });
                    }
                    if let Body::Image(image) = &view.body
                        && !self.images.contains_key(&item.id)
                    {
                        self.images.insert(item.id, ImageState::Fetching);
                        requests.push(DaemonRequest::FetchImage {
                            item: item.id,
                            asset: image.asset.id,
                            size: image.asset.size,
                            cancel: self.cancel.clone(),
                        });
                    }
                }
                Some(_) => {}
            }
        }
        self.let_go_of_contents(MAX_HELD_CONTENT_BYTES);
        requests
    }

    /// What this store's read contents take, in bytes.
    #[must_use]
    pub fn held_bytes(&self) -> usize {
        self.content
            .values()
            .map(|content| match content {
                Content::Ready(view) => view.bytes,
                _ => 0,
            })
            .fold(0, usize::saturating_add)
    }

    /// For each kernel session whose read contents take more than `limit` bytes across the
    /// panes, lets go of this store's contents of it that are out of view, those shown longest
    /// ago first. Their images go too; their sorts stay.
    fn let_go_of_contents(&mut self, limit: usize) {
        let over: Vec<KernelSessionId> = self
            .shared
            .borrow()
            .contents
            .iter()
            .filter(|(_, held)| **held > limit)
            .map(|(session, _)| *session)
            .collect();
        for session in over {
            let mut idle: Vec<(u64, ItemId)> = self
                .content
                .iter()
                .filter(|(item, content)| {
                    matches!(content, Content::Ready(_))
                        && !self.in_view.contains(item)
                        && self.content_sessions.get(item) == Some(&session)
                })
                .map(|(item, _)| (self.last_shown.get(item).copied().unwrap_or(0), *item))
                .collect();
            idle.sort_unstable();
            for (_, item) in idle {
                if self.shared.borrow().content_bytes(session) <= limit {
                    break;
                }
                self.take_content(item);
                self.relayout.remove(&item);
                self.forget_image(item);
            }
        }
    }

    /// A request [`Self::frame`] made could not be sent: a later frame asks again.
    pub fn not_sent(&mut self, request: &DaemonRequest) {
        match request {
            DaemonRequest::FetchItem(item)
                if matches!(self.content.get(item), Some(Content::Asked)) =>
            {
                self.content.remove(item);
            }
            DaemonRequest::FetchImage { item, .. }
                if self.images.get(item) == Some(&ImageState::Fetching) =>
            {
                self.images.remove(item);
            }
            _ => {}
        }
    }

    /// The content of `item` arrived (`fetch_item`): it is read off the window's thread, once
    /// (another pane's fetch of the same item may arrive too).
    pub fn content_arrived(&mut self, item: &OutputItem, content: ItemContent) {
        if content.item != item.id
            || matches!(self.content.get(&item.id), Some(Content::Reading | Content::Ready(_)))
        {
            return;
        }
        self.content_sessions.insert(item.id, item.provenance.kernel_session);
        self.put_content(item.id, Content::Reading);
        self.jobs.push(Job::Read {
            item: Box::new(item.clone()),
            content: Box::new(content),
            cols: self.layout.cols,
        });
    }

    /// The content of `item` could not be fetched: its fallback preview stays.
    pub fn content_failed(&mut self, item: ItemId) {
        self.put_content(item, Content::Failed(None));
    }

    /// An image's asset arrived, or why not. It is counted at its decoding's peak against its
    /// kernel session's budget and decoded off the window's thread, or refused.
    pub fn image_arrived(&mut self, item: &OutputItem, bytes: Result<Arc<Vec<u8>>, ImageRefusal>) {
        if self.images.get(&item.id) != Some(&ImageState::Fetching) {
            return;
        }
        let checked = bytes.and_then(|bytes| Ok((peak_bytes(&bytes)?, bytes)));
        let (peak, bytes) = match checked {
            Ok(found) => found,
            Err(refusal) => {
                self.images.insert(item.id, ImageState::Refused(refusal));
                return;
            }
        };
        let session = item.provenance.kernel_session;
        let reserved = self.shared.borrow_mut().reserve(session, (self.id, item.id), peak);
        self.forget_evicted();
        match reserved {
            Ok(()) => {
                self.image_sessions.insert(item.id, session);
                self.images.insert(item.id, ImageState::Decoding);
                self.decodes.push_back(Job::Decode { item: item.id, bytes });
            }
            Err(refusal) => {
                self.images.insert(item.id, ImageState::Refused(refusal));
            }
        }
    }

    /// Forgets this store's images evicted for another's room (this pane's or another's): their
    /// pixels are dropped ([`Self::take_dropped_images`]), and they are fetched again when they
    /// are in view. The pane calls it when another pane evicted ([`Self::evicted_elsewhere`]).
    pub fn forget_evicted(&mut self) {
        let evicted = self.shared.borrow_mut().evicted.remove(&self.id).unwrap_or_default();
        for item in evicted {
            self.forget_image(item);
        }
    }

    /// Whether images of another store (pane) were evicted that it has not forgotten yet: the
    /// pane tells the others ([`Self::forget_evicted`]).
    #[must_use]
    pub fn evicted_elsewhere(&self) -> bool {
        self.shared.borrow().evicted.keys().any(|store| *store != self.id)
    }

    /// Drops an image's pixels and what it counts; it is fetched again when it is in view. One
    /// being decoded counts until its decode ends ([`Self::decoded`]).
    fn forget_image(&mut self, item: ItemId) {
        if self.images.get(&item) == Some(&ImageState::Decoding)
            && self.shared.borrow().running.contains(&(self.id, item))
        {
            self.discarding.insert(item);
            return;
        }
        if matches!(self.images.remove(&item), Some(ImageState::Ready { .. })) {
            self.dropped.push(item);
        }
        self.decodes.retain(|job| job.key() != JobKey::Image(item));
        self.shared.borrow_mut().budget.release((self.id, item));
        self.image_sessions.remove(&item);
    }

    /// Forgets the items the document no longer holds (removed, their cells deleted).
    pub fn retain_items(&mut self, keep: impl Fn(ItemId) -> bool) {
        let gone: Vec<ItemId> = self.content.keys().copied().filter(|item| !keep(*item)).collect();
        for item in gone {
            self.take_content(item);
        }
        self.last_shown.retain(|item, _| keep(*item));
        let gone: Vec<ItemId> = self.images.keys().copied().filter(|item| !keep(*item)).collect();
        for item in gone {
            self.forget_image(item);
        }
        self.tables.retain(|key, _| match key {
            TableKey::Item(item) => keep(*item),
            TableKey::Run(_) => true,
        });
    }

    /// Images whose pixels the pane drops: evicted for the budget, or their items removed.
    pub fn take_dropped_images(&mut self) -> Vec<ItemId> {
        std::mem::take(&mut self.dropped)
    }

    /// The work to do off the window's thread: everything asked, and the decodes waiting while
    /// fewer than [`MAX_CONCURRENT_DECODES`] run in the process.
    pub fn take_jobs(&mut self) -> Vec<Work> {
        // A waiting decode another pane evicted does not start.
        self.forget_evicted();
        let mut work: Vec<Work> = std::mem::take(&mut self.jobs)
            .into_iter()
            .map(|job| Work { job, slot: None })
            .collect();
        while self.shared.borrow().decoding < MAX_CONCURRENT_DECODES {
            let Some(job) = self.decodes.pop_front() else { break };
            let JobKey::Image(item) = job.key() else { continue };
            let image = (self.id, item);
            {
                let mut shared = self.shared.borrow_mut();
                shared.decoding += 1;
                shared.running.insert(image);
            }
            let slot = DecodeSlot { shared: Rc::clone(&self.shared), image };
            work.push(Work { job, slot: Some(slot) });
        }
        work
    }

    /// What a job found: kept here, and what the pane takes ([`Outcome`]).
    pub fn job_done(&mut self, done: Done) -> Option<Outcome> {
        match done {
            Done::Read { item, view } => {
                self.relayout.remove(&item);
                if self.content.contains_key(&item) {
                    self.put_content(item, Content::Ready(Arc::new(view)));
                }
                None
            }
            Done::Decoded { item, image } => self.decoded(item, image),
            Done::Sorted { key, sort, order } => {
                let wanted = self.tables.get_mut(&key).map(|state| {
                    state.sorting = false;
                    if state.sort == sort {
                        state.shown = sort;
                        state.order = sort.map(|_| Arc::new(order));
                    }
                    state.sort
                });
                // A sort asked for while this one ran is made now.
                if let Some(wanted) = wanted
                    && wanted != sort
                {
                    self.start_sort(key, wanted);
                }
                None
            }
            Done::Copied { key, copied } => {
                self.copying.remove(&key);
                Some(Outcome::Copied(copied))
            }
            Done::Recognized { run, view } => {
                let format = view.as_ref().map(|(format, _)| *format);
                self.recognitions.insert(run, Recognition::Done(format));
                if let Some((_, view)) = view {
                    self.keep_view(run, Arc::new(view));
                    if self.show_when_done.remove(&run) {
                        self.alternative.insert(run);
                    }
                } else {
                    self.show_when_done.remove(&run);
                    self.alternative.remove(&run);
                }
                None
            }
            Done::Rendered { run, view } => {
                self.rerender.remove(&run);
                if let Some(at) = self.views.iter().position(|(r, _)| *r == run) {
                    self.views[at].1 = Arc::new(view);
                }
                None
            }
            Done::Failed(key) => self.failed(key),
        }
    }

    /// An image decoded or refused: kept at what its pixels take, or refused.
    fn decoded(
        &mut self,
        item: ItemId,
        image: Result<DecodedImage, ImageRefusal>,
    ) -> Option<Outcome> {
        if self.discarding.remove(&item) {
            // Let go while it decoded: the result is dropped, and its memory given back now.
            self.images.remove(&item);
            self.image_sessions.remove(&item);
            self.shared.borrow_mut().budget.release((self.id, item));
            return None;
        }
        if self.images.get(&item) != Some(&ImageState::Decoding) {
            return None;
        }
        let image = match image {
            Ok(image) => image,
            Err(refusal) => {
                self.shared.borrow_mut().budget.release((self.id, item));
                self.image_sessions.remove(&item);
                self.images.insert(item, ImageState::Refused(refusal));
                return None;
            }
        };
        // From its peak to the pixels kept.
        if let Some(session) = self.image_sessions.get(&item).copied() {
            let kept = u64::from(image.display_width) * u64::from(image.display_height) * 4;
            let reserved = self.shared.borrow_mut().reserve(session, (self.id, item), kept);
            self.forget_evicted();
            match reserved {
                Ok(()) => {}
                Err(refusal) => {
                    self.image_sessions.remove(&item);
                    self.images.insert(item, ImageState::Refused(refusal));
                    return None;
                }
            }
        }
        let (width, height) = (image.width, image.height);
        self.images.insert(item, ImageState::Ready { width, height });
        Some(Outcome::Image(item, image))
    }

    /// A job panicked: what it was about shows its failure (module documentation).
    fn failed(&mut self, key: JobKey) -> Option<Outcome> {
        match key {
            JobKey::Item(item) => {
                self.relayout.remove(&item);
                if self.content.contains_key(&item) {
                    self.put_content(item, Content::Failed(Some(READ_FAILED.to_owned())));
                }
                None
            }
            JobKey::Image(item) => self.decoded(item, Err(ImageRefusal::Undecodable)),
            JobKey::Sort(key) => {
                if let Some(state) = self.tables.get_mut(&key) {
                    state.sorting = false;
                    state.sort = state.shown;
                }
                None
            }
            JobKey::Copy(key) => {
                self.copying.remove(&key);
                Some(Outcome::CopyFailed)
            }
            JobKey::Run(run) => {
                self.rerender.remove(&run);
                if self.recognitions.get(&run) == Some(&Recognition::Busy) {
                    self.recognition_failed(run);
                }
                None
            }
        }
    }

    // ---- tables ----------------------------------------------------------------------------

    /// The table of `key`: an item's, or a run's recognized view.
    #[must_use]
    pub fn table(&self, key: TableKey) -> Option<Arc<TableView>> {
        match key {
            TableKey::Item(item) => match &self.view(item)?.body {
                Body::Table(table) => Some(Arc::clone(table)),
                _ => None,
            },
            TableKey::Run(run) => match &**self.recognized_view(run)? {
                RecognizedView::Table(table) => Some(Arc::clone(table)),
                RecognizedView::Markdown { .. } => None,
            },
        }
    }

    /// How `key` is sorted, as asked (the order may still be on its way).
    #[must_use]
    pub fn sort_of(&self, key: TableKey) -> Option<Sort> {
        self.tables.get(&key).and_then(|state| state.sort)
    }

    /// The order `key`'s rows are shown in: `None` for the producer's.
    #[must_use]
    pub fn order_of(&self, key: TableKey) -> Option<Arc<Vec<u32>>> {
        self.tables.get(&key).and_then(|state| state.order.clone())
    }

    /// The column the keyboard is on in `key`.
    #[must_use]
    pub fn column_of(&self, key: TableKey) -> usize {
        self.tables.get(&key).map_or(0, |state| state.column)
    }

    /// Moves the keyboard to the column before (`-1`) or after (`1`) in `key`.
    pub fn move_column(&mut self, key: TableKey, step: isize) {
        let Some(columns) = self.table(key).map(|table| table.column_count()) else { return };
        let state = self.tables.entry(key).or_default();
        state.column = state.column.saturating_add_signed(step).min(columns.saturating_sub(1));
    }

    /// Sorts `key` by `column` (a click on its header, or Enter on it): ascending, descending,
    /// then the producer's order again ([`next_sort`]); sorted off the window's thread, one
    /// sort of a table at a time (the latest asked is made next).
    pub fn sort_table(&mut self, key: TableKey, column: usize) {
        let Some(table) = self.table(key) else { return };
        if column >= table.column_count() {
            return;
        }
        let state = self.tables.entry(key).or_default();
        state.column = column;
        state.sort = next_sort(state.sort, column);
        if !state.sorting {
            let sort = state.sort;
            self.start_sort(key, sort);
        }
    }

    fn start_sort(&mut self, key: TableKey, sort: Option<Sort>) {
        let Some(table) = self.table(key) else { return };
        if let Some(state) = self.tables.get_mut(&key) {
            state.sorting = true;
        }
        self.jobs.push(Job::Sort { key, table, sort });
    }

    /// Copies `key` as tab-separated text in the order it is shown (spec §9.1), off the
    /// window's thread and at most [`MAX_COPY_BYTES`]: the pane gets [`Outcome::Copied`]. One
    /// copy of a table at a time: asked again while it runs, nothing more is done. Returns
    /// false when there is no such table.
    pub fn copy_table(&mut self, key: TableKey) -> bool {
        let Some(table) = self.table(key) else { return false };
        if self.copying.insert(key) {
            let order = self.order_of(key);
            self.jobs.push(Job::Copy { key, table, order });
        }
        true
    }

    // ---- recognized output (spec §9.3) -------------------------------------------------------

    /// Notes that finished `run` with whole output of at most 10 MB is in view: it is fetched
    /// and recognized unless it was.
    pub fn want_recognition(&mut self, run: RunId) {
        self.recognitions.entry(run).or_insert(Recognition::Wanted);
    }

    /// The runs whose output is to be recognized, oldest first.
    #[must_use]
    pub fn wanted_runs(&self) -> Vec<RunId> {
        let mut runs: Vec<RunId> = self
            .recognitions
            .iter()
            .filter(|(_, state)| **state == Recognition::Wanted)
            .map(|(run, _)| *run)
            .collect();
        runs.sort_unstable();
        runs
    }

    /// The output of `run` is being fetched or read now: no other is, until it is recognized.
    pub fn begin_recognition(&mut self, run: RunId) {
        self.recognitions.insert(run, Recognition::Busy);
    }

    /// The output of `run` is to be recognized later after all (its fetch could not be sent).
    pub fn recognize_later(&mut self, run: RunId) {
        self.recognitions.insert(run, Recognition::Wanted);
    }

    /// The oldest run wanted for which `may` holds, now busy ([`Self::begin_recognition`]).
    pub fn next_recognition(&mut self, may: impl Fn(RunId) -> bool) -> Option<RunId> {
        let run = self.wanted_runs().into_iter().find(|run| may(*run))?;
        self.begin_recognition(run);
        Some(run)
    }

    /// Whether a recognition is being fetched or read.
    #[must_use]
    pub fn recognizing(&self) -> bool {
        self.recognitions.values().any(|state| *state == Recognition::Busy)
    }

    /// The output of `run` was fetched whole: it is recognized off the window's thread.
    pub fn recognize_output(&mut self, run: RunId, text: String) {
        self.jobs.push(Job::Recognize { run, text, cols: self.layout.cols });
    }

    /// The output of `run` could not be fetched whole: it is not offered a view.
    pub fn recognition_failed(&mut self, run: RunId) {
        self.recognitions.insert(run, Recognition::Done(None));
        self.show_when_done.remove(&run);
    }

    /// The runs whose output was recognized as something: their cells offer a rendered view.
    pub fn recognized_runs(&self) -> impl Iterator<Item = RunId> + '_ {
        self.recognitions
            .iter()
            .filter(|(_, state)| matches!(state, Recognition::Done(Some(_))))
            .map(|(run, _)| *run)
    }

    /// What `run`'s output was recognized as.
    #[must_use]
    pub fn recognized(&self, run: RunId) -> Option<Format> {
        match self.recognitions.get(&run)? {
            Recognition::Done(format) => *format,
            _ => None,
        }
    }

    /// `run`'s rendered view, while it is kept.
    #[must_use]
    pub fn recognized_view(&self, run: RunId) -> Option<&Arc<RecognizedView>> {
        self.views.iter().find(|(at, _)| *at == run).map(|(_, view)| view)
    }

    /// Keeps `run`'s view, letting go of the oldest beyond [`RECOGNIZED_VIEWS_KEPT`] or
    /// [`MAX_HELD_CONTENT_BYTES`] together (the newest stays).
    fn keep_view(&mut self, run: RunId, view: Arc<RecognizedView>) {
        self.views.retain(|(at, _)| *at != run);
        self.views.push_back((run, view));
        let total = |views: &VecDeque<(RunId, Arc<RecognizedView>)>| {
            views.iter().map(|(_, view)| view.bytes()).fold(0, usize::saturating_add)
        };
        while self.views.len() > 1
            && (self.views.len() > RECOGNIZED_VIEWS_KEPT
                || total(&self.views) > MAX_HELD_CONTENT_BYTES)
        {
            if let Some((old, _)) = self.views.pop_front() {
                self.alternative.remove(&old);
            }
        }
    }

    /// Whether `run`'s cell shows its rendered view in place of its output.
    #[must_use]
    pub fn shows_alternative(&self, run: RunId) -> bool {
        self.alternative.contains(&run) && self.recognized_view(run).is_some()
    }

    /// Switches `run`'s cell between its plain output and its rendered view (the switch row).
    /// A view no longer kept is recognized again first, and shown when it is.
    pub fn toggle_alternative(&mut self, run: RunId) {
        if self.alternative.remove(&run) || self.show_when_done.remove(&run) {
            return;
        }
        if self.recognized_view(run).is_some() {
            self.alternative.insert(run);
        } else if self.recognized(run).is_some() {
            self.show_when_done.insert(run);
            self.recognitions.insert(run, Recognition::Wanted);
        }
    }

    /// Shows `run`'s plain output again (find went to a line of it).
    pub fn show_output(&mut self, run: RunId) {
        self.alternative.remove(&run);
        self.show_when_done.remove(&run);
    }

    /// The rows `run`'s rendered view takes, at the pane's width.
    #[must_use]
    pub fn recognized_rows(&self, run: RunId) -> u64 {
        match self.recognized_view(run).map(Arc::as_ref) {
            Some(RecognizedView::Table(table)) => 1 + table.row_count() as u64,
            Some(RecognizedView::Markdown { rendered, .. }) => rendered.rows.len().max(1) as u64,
            None => 0,
        }
    }

    /// Renders `run`'s recognized Markdown again, off the window's thread, when it is shown at
    /// another width than it was rendered at; the old rendering shows meanwhile.
    pub fn refresh_recognized(&mut self, run: RunId) {
        let cols = self.layout.cols;
        let Some(view) = self.recognized_view(run) else { return };
        if let RecognizedView::Markdown { source, cols: was, .. } = view.as_ref()
            && *was != cols
            && !self.rerender.contains(&run)
        {
            let source = Arc::clone(source);
            self.rerender.insert(run);
            self.jobs.push(Job::Render { run, source, cols });
        }
    }

    /// The blocks a cell shows below its output for `run` (its shown run, if any) and `items`
    /// (the items of what it shows), in order.
    #[must_use]
    pub fn blocks(&self, run: Option<RunId>, items: &[&OutputItem]) -> Vec<Block> {
        let mut blocks = Vec::new();
        if let Some(run) = run
            && let Some(format) = self.recognized(run)
        {
            let on = self.shows_alternative(run);
            blocks.push(Block::Switch { run, format, on });
            if on {
                blocks.push(Block::Recognized { run });
            }
        }
        blocks.extend(items.iter().map(|item| Block::Item { item: item.id }));
        blocks
    }

    /// The rows of a block.
    #[must_use]
    pub fn block_rows(&self, block: &Block, item: Option<&OutputItem>) -> u64 {
        match block {
            Block::Switch { .. } => 1,
            Block::Recognized { run } => self.recognized_rows(*run),
            Block::Item { .. } => item.map_or(1, |item| self.item_rows(item)),
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::AssetId;
    use console_domain::item::{Provenance, fallback_preview};
    use console_domain::output::OutputSource;
    use console_domain::time::Timestamp;

    use super::super::table::SortDirection;
    use super::*;

    const TABLE_PAYLOAD: &str = r#"{"columns":[{"name":"name","type":"string"},{"name":"duration_ms","type":"number"}],"rows":[["parse",12.4],["render",8.1]]}"#;
    const TABLE_TEXT: &str = "name\tduration_ms\nparse\t12.4\nrender\t8.1";

    fn item(kind: &str, fallback: &str, session: KernelSessionId) -> OutputItem {
        let run = RunId::new();
        OutputItem {
            id: ItemId::new(),
            target: OutputSource::Run(run),
            kind: kind.into(),
            schema_version: 1,
            fallback_preview: fallback_preview(fallback).to_owned(),
            fallback_bytes: fallback.len() as u64,
            state: ItemState::Ok,
            payload_bytes: 0,
            assets: Vec::new(),
            provenance: Provenance { kernel_session: session, run: Some(run), producer_pid: None },
            created_at: Timestamp(0),
        }
    }

    fn content(item: &OutputItem, payload: &str, fallback: &str) -> ItemContent {
        ItemContent { item: item.id, payload: payload.into(), fallback_text: fallback.into() }
    }

    /// Runs every job the store asked for, as the pane does off its thread (a decode's place
    /// given back before its result is handed over); returns what the pane takes.
    fn work(store: &mut RichStore) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        loop {
            let jobs = store.take_jobs();
            if jobs.is_empty() {
                return outcomes;
            }
            for Work { job, slot } in jobs {
                let done = job.run();
                drop(slot);
                outcomes.extend(store.job_done(done));
            }
        }
    }

    /// The images decoded among `outcomes`.
    fn decoded(outcomes: &[Outcome]) -> Vec<ItemId> {
        outcomes
            .iter()
            .filter_map(|outcome| match outcome {
                Outcome::Image(item, _) => Some(*item),
                _ => None,
            })
            .collect()
    }

    /// `key` copied, as the pane gets it.
    fn copy(store: &mut RichStore, key: TableKey) -> String {
        assert!(store.copy_table(key));
        let copied = work(store).into_iter().find_map(|outcome| match outcome {
            Outcome::Copied(copied) => Some(copied.text),
            _ => None,
        });
        copied.expect("a copy")
    }

    /// A PNG of `width` × `height`.
    fn png(width: u32, height: u32) -> Arc<Vec<u8>> {
        let pixels = image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(pixels)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        Arc::new(bytes.into_inner())
    }

    /// Spec §9.1: an item in view is fetched once, read off the window's thread, and takes its
    /// title row and its body's rows; a table sorts off the window's thread and copies in the
    /// order shown.
    #[test]
    fn a_table_item_is_fetched_read_sorted_and_copied() {
        let mut store = RichStore::new();
        let table = item(TABLE, TABLE_TEXT, KernelSessionId::new());
        assert_eq!(store.item_rows(&table), 1 + 3, "before it is read: its preview's lines");
        assert_eq!(store.frame(&[&table]), vec![DaemonRequest::FetchItem(table.id)]);
        assert!(store.frame(&[&table]).is_empty(), "asked once");
        store.content_arrived(&table, content(&table, TABLE_PAYLOAD, TABLE_TEXT));
        assert!(store.view(table.id).is_none(), "read off the window's thread");
        work(&mut store);
        let Some(Body::Table(read)) = store.view(table.id).map(|view| view.body.clone()) else {
            panic!("a table")
        };
        assert_eq!(read.row_count(), 2);
        assert_eq!(store.item_rows(&table), 1 + 1 + 2, "title, column names, two rows");

        let key = TableKey::Item(table.id);
        store.sort_table(key, 1);
        assert_eq!(
            store.sort_of(key),
            Some(Sort { column: 1, direction: SortDirection::Ascending })
        );
        assert_eq!(store.order_of(key), None, "sorted off the window's thread");
        work(&mut store);
        assert_eq!(store.order_of(key).as_deref(), Some(&vec![1, 0]));
        assert_eq!(copy(&mut store, key), "name\tduration_ms\nrender\t8.1\nparse\t12.4");
        store.sort_table(key, 1);
        work(&mut store);
        assert_eq!(store.order_of(key).as_deref(), Some(&vec![0, 1]), "descending");
        store.sort_table(key, 1);
        work(&mut store);
        assert_eq!(store.order_of(key), None, "the producer's order again");
        assert_eq!(copy(&mut store, key), TABLE_TEXT);
        // A copy asked again while one is made is that copy; the next is made after it.
        assert!(store.copy_table(key));
        assert!(store.copy_table(key));
        let copies = work(&mut store);
        assert_eq!(copies.iter().filter(|done| matches!(done, Outcome::Copied(_))).count(), 1);
        assert_eq!(copy(&mut store, key), TABLE_TEXT);
        // Sorts asked while one is made wait for it; the last asked is made next.
        store.sort_table(key, 1);
        store.sort_table(key, 1);
        assert_eq!(store.take_jobs().len(), 1, "one sort at a time");
        assert_eq!(
            store.sort_of(key),
            Some(Sort { column: 1, direction: SortDirection::Descending })
        );
        store.move_column(key, -1);
        assert_eq!(store.column_of(key), 0);
        store.move_column(key, 5);
        assert_eq!(store.column_of(key), 1, "not past the last column");
    }

    /// Spec §9.1: an error item, an unknown kind or version, and a payload that cannot be read
    /// show their fallback text and why; nothing panics.
    #[test]
    fn what_cannot_be_shown_shows_its_fallback_text() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let mut error = item(TABLE, "a\tb", session);
        error.state = ItemState::Error("the payload is over 1 MB".into());
        let unknown = item("console.chart", "chart as text", session);
        let mut future = item(TABLE, "t", session);
        future.schema_version = 2;
        let broken = item(TABLE, "x", session);
        let image = item(IMAGE, "a picture", session);
        for (found, payload) in [
            (&error, ""),
            (&unknown, "{}"),
            (&future, TABLE_PAYLOAD),
            (&broken, "{\"columns\":7}"),
            (&image, "{\"asset\":0}"),
        ] {
            store.content_arrived(found, content(found, payload, &found.fallback_preview));
        }
        work(&mut store);
        for found in [&error, &unknown, &future, &broken, &image] {
            let view = store.view(found.id).unwrap();
            assert!(view.error.is_some(), "{}", found.kind);
            assert!(matches!(view.body, Body::Text(_)));
            assert_eq!(&*view.fallback, found.fallback_preview.as_str());
        }
        assert_eq!(
            store.view(error.id).unwrap().error.as_deref(),
            Some("the payload is over 1 MB")
        );
    }

    /// Spec §10.3, review: the read contents of a kernel session are bounded across the panes,
    /// counted as what they take parsed; those out of view, shown longest ago, go first, and
    /// are fetched again when they come back into view.
    #[test]
    fn contents_out_of_view_are_let_go_beyond_the_bound() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let other_pane = store.fresh();
        let items: Vec<OutputItem> = (0..3).map(|_| item(TEXT, "0123456789", session)).collect();
        for found in &items {
            store.frame(&[found]);
            store.content_arrived(found, content(found, "{}", "0123456789"));
            work(&mut store);
        }
        let each = store.view(items[0].id).unwrap().bytes;
        assert!(each > 20, "the parsed rows count, not the payload: {each}");
        assert_eq!(store.held_bytes(), 3 * each);
        assert_eq!(other_pane.shared().borrow().content_bytes(session), 3 * each, "shared");
        // In view: the last one. Held to two items, the oldest out of view goes.
        store.let_go_of_contents(2 * each);
        assert!(store.view(items[0].id).is_none(), "shown longest ago");
        assert!(store.view(items[1].id).is_some() && store.view(items[2].id).is_some());
        store.let_go_of_contents(0);
        assert!(store.view(items[2].id).is_some(), "an item in view stays");
        assert_eq!(store.frame(&[&items[0]]), vec![DaemonRequest::FetchItem(items[0].id)]);
        drop(store);
        assert_eq!(other_pane.shared().borrow().content_bytes(session), 0, "given back");
    }

    /// Review: a job that panics on hostile content becomes an error, never a crash.
    #[test]
    fn a_job_that_panics_becomes_an_error() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let found = item(TEXT, "text", session);
        store.content_arrived(&found, content(&found, "{}", "text"));
        let jobs = store.take_jobs();
        assert_eq!(jobs.len(), 1);
        let done = guarded(jobs[0].job.key(), || panic!("a bug that hostile content found"));
        assert!(matches!(done, Done::Failed(JobKey::Item(_))));
        assert!(store.job_done(done).is_none());
        assert_eq!(store.failure(found.id), Some(READ_FAILED));
        assert!(matches!(
            store.job_done(Done::Failed(JobKey::Copy(TableKey::Item(found.id)))),
            Some(Outcome::CopyFailed)
        ));
    }

    #[test]
    fn markdown_and_text_items_are_rows_laid_out_again_at_a_new_width() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let notes = item(MARKDOWN, "# Results\n\nAll **good**.", session);
        let text = item(TEXT, &"word ".repeat(40), session);
        store.content_arrived(&notes, content(&notes, "{}", "# Results\n\nAll **good**."));
        store.content_arrived(&text, content(&text, "{}", &"word ".repeat(40)));
        work(&mut store);
        assert!(matches!(store.view(notes.id).unwrap().body, Body::Markdown(_)));
        assert_eq!(store.item_rows(&notes), 1 + 3, "title, heading, blank, paragraph");
        let wide = store.item_rows(&text);
        store.set_layout(RichLayout { cols: 20, ..RichLayout::default() });
        assert!(store.frame(&[&notes, &text]).is_empty());
        assert_eq!(store.item_rows(&text), wide, "the old layout shows meanwhile");
        work(&mut store);
        assert!(store.item_rows(&text) > wide, "wrapped at 20 columns");
    }

    /// Spec §9.5: an image is fetched once it is read and in view, refused from its header when
    /// it has more than 50 megapixels or is no image, counted against its session's budget, and
    /// decoded off the window's thread.
    #[test]
    fn images_are_checked_budgeted_and_decoded() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let mut picture = item(IMAGE, "a red square", session);
        let asset = AssetId::new();
        picture.assets = vec![AssetRef { id: asset, media_type: "image/png".into(), size: 100 }];
        store.content_arrived(
            &picture,
            content(&picture, r#"{"asset":0,"width":64,"height":32}"#, "a red square"),
        );
        work(&mut store);
        assert_eq!(store.item_rows(&picture), 1 + 2, "the declared size until decoded: 32 px");
        let asked = store.frame(&[&picture]);
        let cancel = store.cancel().clone();
        assert_eq!(
            asked,
            vec![DaemonRequest::FetchImage { item: picture.id, asset, size: 100, cancel }]
        );
        assert_eq!(store.image(picture.id), Some(ImageState::Fetching));
        store.image_arrived(&picture, Ok(png(64, 48)));
        assert_eq!(store.image(picture.id), Some(ImageState::Decoding));
        assert_eq!(decoded(&work(&mut store)), vec![picture.id]);
        assert_eq!(store.image(picture.id), Some(ImageState::Ready { width: 64, height: 48 }));
        assert_eq!(store.item_rows(&picture), 1 + 3, "its own size once decoded: 48 px");
        assert_eq!(store.shared().borrow().image_bytes(session), 64 * 48 * 4, "the pixels kept");

        // A header over the quota, and bytes that are no image, whatever was declared.
        for bytes in [
            {
                let mut header = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
                header.extend_from_slice(&20_000u32.to_be_bytes());
                header.extend_from_slice(&20_000u32.to_be_bytes());
                Arc::new(header)
            },
            Arc::new(b"<svg/>".to_vec()),
        ] {
            let mut other = picture.clone();
            other.id = ItemId::new();
            store.content_arrived(&other, content(&other, r#"{"asset":0}"#, "x"));
            work(&mut store);
            store.frame(&[&other]);
            store.image_arrived(&other, Ok(bytes));
            assert!(matches!(store.image(other.id), Some(ImageState::Refused(_))));
            assert!(store.take_jobs().is_empty(), "nothing is decoded");
        }

        // An image gone from the daemon shows its fallback text.
        let mut gone = picture.clone();
        gone.id = ItemId::new();
        store.content_arrived(&gone, content(&gone, r#"{"asset":0}"#, "gone"));
        work(&mut store);
        store.frame(&[&gone]);
        store.image_arrived(&gone, Err(ImageRefusal::Unavailable));
        assert_eq!(store.image(gone.id), Some(ImageState::Refused(ImageRefusal::Unavailable)));

        // Removed items let their pixels go.
        store.retain_items(|item| item != picture.id);
        assert_eq!(store.take_dropped_images(), vec![picture.id]);
        assert_eq!(store.shared().borrow().image_bytes(session), 0);
    }

    /// Review: at most [`MAX_CONCURRENT_DECODES`] images decode at once in the process, a
    /// decode's place is given back when it is done, and a decode of an image let go meanwhile
    /// is dropped.
    #[test]
    fn decodes_wait_for_a_place_and_evicted_results_are_dropped() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let mut items = Vec::new();
        for _ in 0..=MAX_CONCURRENT_DECODES {
            let mut picture = item(IMAGE, "p", session);
            picture.assets =
                vec![AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: 1 }];
            store.content_arrived(&picture, content(&picture, r#"{"asset":0}"#, "p"));
            items.push(picture);
        }
        work(&mut store);
        let shown: Vec<&OutputItem> = items.iter().collect();
        store.frame(&shown);
        for picture in &items {
            store.image_arrived(picture, Ok(png(8, 8)));
        }
        let first = store.take_jobs();
        assert_eq!(first.len(), MAX_CONCURRENT_DECODES, "the others wait");
        assert!(store.take_jobs().is_empty());
        // The first image is removed while it decodes: its result is dropped, its place given
        // back, and the next waiting decode starts.
        store.retain_items(|item| item != items[0].id);
        // Its memory stays counted until its decode ends.
        let peak = peak_bytes(&png(8, 8)).unwrap();
        assert_eq!(store.shared().borrow().image_bytes(session), 3 * peak);
        let mut outcomes = Vec::new();
        for Work { job, slot } in first {
            let done = job.run();
            drop(slot);
            outcomes.extend(store.job_done(done));
        }
        assert_eq!(decoded(&outcomes), vec![items[1].id]);
        assert_eq!(decoded(&work(&mut store)), vec![items[2].id]);
        assert_eq!(store.shared().borrow().decoding, 0);
        assert_eq!(store.shared().borrow().image_bytes(session), 2 * 8 * 8 * 4, "the two kept");
    }

    /// An image item in view in the pane of `store`, its content read and its asset asked for.
    fn picture_in_view(store: &mut RichStore, session: KernelSessionId) -> OutputItem {
        let mut picture = item(IMAGE, "p", session);
        picture.assets =
            vec![AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: 1 }];
        store.content_arrived(&picture, content(&picture, r#"{"asset":0}"#, "p"));
        work(store);
        store.frame(&[&picture]);
        picture
    }

    /// Review: the budget is the process's: an image another pane has in view is never evicted;
    /// one out of view in every pane is, and the pane that holds it drops its pixels.
    #[test]
    fn panes_evict_each_others_images_only_out_of_view() {
        let session = KernelSessionId::new();
        let mut left = RichStore::new();
        let mut right = RichStore::with_shared(Rc::clone(left.shared()));
        let peak = peak_bytes(&png(64, 48)).unwrap();
        left.shared().borrow_mut().budget = ImageBudget::new(peak + 10);
        let kept = 64 * 48 * 4;

        let a = picture_in_view(&mut left, session);
        left.image_arrived(&a, Ok(png(64, 48)));
        assert_eq!(decoded(&work(&mut left)), vec![a.id]);

        // In view on the left: the right pane's image is refused, the left one stays.
        let b = picture_in_view(&mut right, session);
        right.image_arrived(&b, Ok(png(64, 48)));
        assert_eq!(right.image(b.id), Some(ImageState::Refused(ImageRefusal::OverSessionBudget)));
        assert!(matches!(left.image(a.id), Some(ImageState::Ready { .. })));
        assert_eq!(right.shared().borrow().image_bytes(session), kept);

        // Scrolled away on the left: it is evicted for the right pane's next image, and the
        // left pane forgets it and drops its pixels.
        left.frame(&[]);
        let c = picture_in_view(&mut right, session);
        right.image_arrived(&c, Ok(png(64, 48)));
        assert_eq!(right.image(c.id), Some(ImageState::Decoding));
        assert!(right.evicted_elsewhere());
        assert_eq!(right.shared().borrow().image_bytes(session), peak);
        left.forget_evicted();
        assert_eq!(left.take_dropped_images(), vec![a.id]);
        assert!(left.image(a.id).is_none(), "fetched again when it is in view");
        assert!(!right.evicted_elsewhere());
        assert_eq!(decoded(&work(&mut right)), vec![c.id]);
        assert_eq!(right.shared().borrow().image_bytes(session), kept);
    }

    /// Review: an image being decoded is never evicted, and its memory stays counted until the
    /// decode ends, even when its pane closes meanwhile.
    #[test]
    fn a_decode_keeps_its_memory_until_it_ends() {
        let session = KernelSessionId::new();
        let mut left = RichStore::new();
        let mut right = RichStore::with_shared(Rc::clone(left.shared()));
        let shared = Rc::clone(left.shared());
        let peak = peak_bytes(&png(64, 48)).unwrap();
        shared.borrow_mut().budget = ImageBudget::new(peak + 10);

        let a = picture_in_view(&mut left, session);
        left.image_arrived(&a, Ok(png(64, 48)));
        left.frame(&[]);
        let running = left.take_jobs();
        assert_eq!(running.len(), 1);

        // Out of view, but decoding: not evicted.
        let b = picture_in_view(&mut right, session);
        right.image_arrived(&b, Ok(png(64, 48)));
        assert_eq!(right.image(b.id), Some(ImageState::Refused(ImageRefusal::OverSessionBudget)));
        assert!(!right.evicted_elsewhere());

        // The left pane closes: the decode's memory is counted until the decode ends.
        drop(left);
        assert_eq!(shared.borrow().image_bytes(session), peak);
        for Work { job, slot } in running {
            let _ = job.run();
            drop(slot);
        }
        assert_eq!(shared.borrow().image_bytes(session), 0);
        assert_eq!(shared.borrow().decoding, 0);
    }

    /// Spec §9.5: a kernel session's images take at most 256 MB decoded; an image that does not
    /// fit while the others are in view is refused and shows its fallback text.
    #[test]
    fn the_per_session_image_budget_refuses_what_does_not_fit_in_view() {
        let session = KernelSessionId::new();
        let mut store = RichStore::new();
        let peak = peak_bytes(&png(64, 48)).unwrap();
        store.shared().borrow_mut().budget = ImageBudget::new(peak + 10);
        let mut items = Vec::new();
        for _ in 0..2 {
            let mut picture = item(IMAGE, "p", session);
            picture.assets =
                vec![AssetRef { id: AssetId::new(), media_type: "image/png".into(), size: 1 }];
            store.content_arrived(&picture, content(&picture, r#"{"asset":0}"#, "p"));
            items.push(picture);
        }
        work(&mut store);
        let shown: Vec<&OutputItem> = items.iter().collect();
        store.frame(&shown);
        store.image_arrived(&items[0], Ok(png(64, 48)));
        work(&mut store);
        store.image_arrived(&items[1], Ok(png(64, 48)));
        assert_eq!(
            store.image(items[1].id),
            Some(ImageState::Refused(ImageRefusal::OverSessionBudget)),
            "both in view: no room"
        );
        // Out of view, the first image makes room for another.
        let third = {
            let mut picture = items[1].clone();
            picture.id = ItemId::new();
            picture
        };
        store.content_arrived(&third, content(&third, r#"{"asset":0}"#, "p"));
        work(&mut store);
        store.frame(&[&third]);
        store.image_arrived(&third, Ok(png(64, 48)));
        assert_eq!(store.image(third.id), Some(ImageState::Decoding));
        assert_eq!(store.take_dropped_images(), vec![items[0].id]);
        assert!(store.image(items[0].id).is_none(), "fetched again when it is in view");
    }

    /// Spec §9.3: only a finished run is recognized; a recognized one offers its view in a
    /// switch row, the plain output stays the default, and the view replaces the output's rows
    /// only when switched on.
    #[test]
    fn recognized_output_is_offered_and_switched() {
        let mut store = RichStore::new();
        let (run, other) = (RunId::new(), RunId::new());
        store.want_recognition(run);
        store.want_recognition(other);
        assert_eq!(store.next_recognition(|r| r == run), Some(run), "a finished run only");
        assert!(store.recognizing());
        assert_eq!(store.next_recognition(|_| true), Some(other));
        store.recognize_output(run, "name,duration_ms\nparse,12.4\nrender,8.1\n".into());
        store.recognition_failed(other);
        work(&mut store);
        assert!(!store.recognizing());
        assert_eq!(store.recognized(run), Some(Format::Csv));
        assert_eq!(store.recognized(other), None);
        assert_eq!(
            store.blocks(Some(run), &[]),
            vec![Block::Switch { run, format: Format::Csv, on: false }]
        );
        assert!(!store.shows_alternative(run), "the plain output is the default");

        store.toggle_alternative(run);
        assert!(store.shows_alternative(run));
        let blocks = store.blocks(Some(run), &[]);
        assert_eq!(blocks[1], Block::Recognized { run });
        assert_eq!(store.block_rows(&blocks[1], None), 1 + 2);
        let key = TableKey::Run(run);
        assert!(store.table(key).is_some());
        assert_eq!(copy(&mut store, key), TABLE_TEXT);
        store.toggle_alternative(run);
        assert!(!store.shows_alternative(run));

        // Plain text is offered nothing.
        let plain = RunId::new();
        store.want_recognition(plain);
        assert_eq!(store.next_recognition(|_| true), Some(plain));
        store.recognize_output(plain, "hello\nworld\n".into());
        work(&mut store);
        assert_eq!(store.recognized(plain), None);
        assert!(store.blocks(Some(plain), &[]).is_empty());
    }

    proptest::proptest! {
        /// Random contents of every kind (random Markdown, text, JSON, tables, images, unknown
        /// kinds) at random widths: reading and laying them out never panics, an item always
        /// takes at least its title and one row, and what cannot be shown keeps its fallback.
        #[test]
        fn random_contents_never_panic(
            kind in proptest::prop_oneof![
                proptest::strategy::Just(TABLE),
                proptest::strategy::Just(IMAGE),
                proptest::strategy::Just(MARKDOWN),
                proptest::strategy::Just(TEXT),
                proptest::strategy::Just("console.chart"),
            ],
            raw in "\\PC{0,120}",
            markdown in "[#*_`\\[\\]()<>!|a-z0-9 \n-]{0,300}",
            cols in 1u32..200,
        ) {
            let session = KernelSessionId::new();
            let mut store = RichStore::new();
            store.set_layout(RichLayout { cols, ..RichLayout::default() });
            let found = item(kind, &raw.replace(|c: char| c.is_control() && c != '\n', ""), session);
            for payload in [
                raw.clone(),
                serde_json::json!({ "markdown": markdown }).to_string(),
                serde_json::json!({ "text": markdown }).to_string(),
                serde_json::json!({ "asset": 0, "width": cols, "height": 0 }).to_string(),
            ] {
                let mut store = RichStore::new();
                store.set_layout(RichLayout { cols, ..RichLayout::default() });
                store.content_arrived(&found, content(&found, &payload, &found.fallback_preview));
                work(&mut store);
                let view = store.view(found.id).expect("read");
                proptest::prop_assert!(store.item_rows(&found) >= 2);
                proptest::prop_assert_eq!(&*view.fallback, found.fallback_preview.as_str());
            }
            store.content_arrived(&found, content(&found, &raw, &found.fallback_preview));
            work(&mut store);
            proptest::prop_assert!(store.view(found.id).is_some());
        }
    }

    /// Only [`RECOGNIZED_VIEWS_KEPT`] views are kept; one switched on after it was let go is
    /// recognized again and shown once it is.
    #[test]
    fn old_rendered_views_are_recognized_again_when_asked_for() {
        let mut store = RichStore::new();
        let runs: Vec<RunId> = (0..=RECOGNIZED_VIEWS_KEPT).map(|_| RunId::new()).collect();
        for run in &runs {
            store.want_recognition(*run);
            assert_eq!(store.next_recognition(|_| true), Some(*run));
            store.recognize_output(*run, "# Title\n".into());
            work(&mut store);
        }
        let first = runs[0];
        assert_eq!(store.recognized(first), Some(Format::Markdown));
        assert!(store.recognized_view(first).is_none(), "let go");
        store.toggle_alternative(first);
        assert!(!store.shows_alternative(first));
        assert_eq!(store.next_recognition(|_| true), Some(first));
        store.recognize_output(first, "# Title\n".into());
        work(&mut store);
        assert!(store.shows_alternative(first), "shown once recognized again");
    }
}
