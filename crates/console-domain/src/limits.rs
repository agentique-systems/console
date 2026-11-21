//! Size limits shared by every component (spec §12.2 "Limits", §7.2, §10.3).
//!
//! Every value that crosses a process boundary is bounded, so that no peer and no program
//! output can make a receiver allocate without limit (spec §10.3 "Binary or pathological output
//! never causes unbounded allocation"). Values marked *tunable* are starting values (spec
//! "Conventions"), not part of the wire format: a receiver enforces its own.

/// Longest terminal title, in characters (spec §12.2 "titles 1,024 characters", §5.6 OSC 0/2).
/// Also the limit for the names of workspaces, views, surfaces, and profiles.
pub const MAX_TITLE_CHARS: usize = 1024;

/// Largest in-band kernel marker payload, in bytes (spec §12.2 "marker payloads 4 KiB").
pub const MAX_MARKER_PAYLOAD_BYTES: usize = 4 * 1024;

/// Largest OSC string the marker scanner accepts, in bytes (spec §12.2 "OSC strings 1 MiB").
pub const MAX_OSC_BYTES: usize = 1024 * 1024;

/// Largest text of one output line segment or one live-screen row, in UTF-8 bytes *(tunable)*.
///
/// A logical line longer than this is carried as several segments, each but the last marked
/// as continued, so no byte is lost and every line fits a frame (spec §7.2, §10.3). A live
/// screen row is never longer in practice; a pathological one is cut at a character boundary
/// for display only.
pub const MAX_TEXT_BYTES: usize = 16 * 1024;

/// Most hyperlink annotations on one line segment or screen row *(tunable)*. Further OSC 8
/// links on the same segment keep their text and lose the annotation (spec §3.8).
pub const MAX_LINKS_PER_LINE: usize = 32;

/// Longest hyperlink target kept as an annotation, in bytes *(tunable)*. A longer OSC 8 target
/// keeps its text and loses the annotation (spec §3.8, §12.2).
pub const MAX_LINK_URI_BYTES: usize = 8 * 1024;

/// Largest command text, cell draft, run text, or Markdown source, in bytes *(tunable)*. Bounds
/// every document metadata record so that it fits one frame (spec §7.2).
pub const MAX_CELL_TEXT_BYTES: usize = 256 * 1024;

/// Most runs a command cell lists *(tunable; spec §3.6 sets no maximum)*. With
/// [`MAX_CELL_TEXT_BYTES`] for its text and draft it keeps a cell within one frame (spec §7.2);
/// running a full cell again is refused with `QUOTA_EXCEEDED`.
pub const MAX_RUNS_PER_CELL: usize = 10_000;

/// Most panes in one view *(tunable)*. Panes are at least 20 × 4 cells (spec §3.9), so this is
/// more than a screen holds; a view of this many panes is about 25 KiB, under the 64 KiB stream
/// target (spec §7.2). Pane drafts are separate records (up to [`MAX_CELL_TEXT_BYTES`] each).
pub const MAX_PANES_PER_VIEW: usize = 256;

/// Deepest nesting of splits in a layout tree *(tunable)*. Each tree level is three protobuf
/// message levels, and decoders refuse nesting beyond 100 levels.
pub const MAX_LAYOUT_DEPTH: usize = 24;

/// Most views in one workspace *(tunable)*.
pub const MAX_VIEWS_PER_WORKSPACE: usize = 256;

/// Most root directories of one workspace *(tunable)*.
pub const MAX_WORKSPACE_ROOTS: usize = 16;

/// Longest path, in UTF-8 bytes *(tunable)*: room for a Windows long path (32,767 UTF-16 units of
/// ASCII) and far beyond POSIX `PATH_MAX` (spec §13.4).
pub const MAX_PATH_BYTES: usize = 32 * 1024;

/// Longest WSL distribution name, in bytes *(tunable)*.
pub const MAX_DISTRO_NAME_BYTES: usize = 64;

/// Largest launch spec: program, arguments, environment overrides, and working directory
/// together, in bytes *(tunable)*. Windows bounds a command line to 32,767 characters.
pub const MAX_LAUNCH_BYTES: usize = 128 * 1024;

/// How long the daemon waits for a kernel's completions, in milliseconds *(tunable)* (spec
/// §4.8: "Completions are requested with a deadline of 150 ms; a late answer is discarded").
pub const COMPLETION_DEADLINE_MS: u32 = 150;

/// The longest completion deadline a client may ask for, in milliseconds *(tunable)*. A larger
/// request gets this deadline: no completion keeps the input editor waiting longer (spec §4.8).
pub const MAX_COMPLETION_DEADLINE_MS: u32 = 1_000;

// The default deadline is one a client may ask for.
const _: () = assert!(COMPLETION_DEADLINE_MS <= MAX_COMPLETION_DEADLINE_MS);

/// Most items in one completion reply *(tunable)*. A longer list is cut and marked truncated;
/// a reply is also cut to fit one frame (spec §7.2).
pub const MAX_COMPLETION_ITEMS: usize = 4_096;

/// Longest text or display text of one completion item, in bytes *(tunable)*. A producer drops
/// a longer item.
pub const MAX_COMPLETION_TEXT_BYTES: usize = 4 * 1024;

/// Longest description of one completion item, in bytes *(tunable)*. A producer cuts a longer
/// one ([`crate::completion::sanitize_description`]).
pub const MAX_COMPLETION_DESCRIPTION_BYTES: usize = 1024;

/// Longest text a search looks for, in bytes *(tunable)* (spec §3.8).
pub const MAX_SEARCH_TEXT_BYTES: usize = 4 * 1024;

/// Most matches in one page of search results *(tunable)*. A match is under 100 bytes on the
/// wire, so a full page stays far within one frame (spec §7.2).
pub const MAX_SEARCH_MATCHES: usize = 4_096;

/// Longest text of an OSC 52 clipboard write, in bytes *(tunable)*: the base64 of an OSC string
/// of 1 MiB (spec §12.2 "OSC strings 1 MiB") decodes to 768 KiB, which fits one frame with room
/// for the rest of a message (spec §7.2).
pub const MAX_CLIPBOARD_BYTES: usize = 768 * 1024;

/// Most cells one run batch queues *(tunable)*: run all, run from here, run selection (spec
/// §3.6). Its reply lists one run ID per cell, far within a frame (spec §7.2).
pub const MAX_BATCH_CELLS: usize = 1_024;

/// Most cells one runbook import creates *(tunable)* (spec §3.7). The import is one request, so
/// its cells fit one frame together as well.
pub const MAX_RUNBOOK_CELLS: usize = 4_096;

/// Largest CROP message, in bytes (spec §9.1 "Messages are JSON, at most 1 MB", §12.2): an
/// item's payload and fallback text together, so that its content fits one frame (spec §7.2).
pub const MAX_CROP_MESSAGE_BYTES: usize = 1_000_000;

/// Largest CROP asset, in bytes *(tunable)* (spec §9.1 "at most 100 MB").
pub const MAX_ASSET_BYTES: u64 = 100_000_000;

/// Largest part of an asset on the wire, in bytes *(tunable)*: a part with its message fits a
/// frame (spec §7.2).
pub const MAX_ASSET_PART_BYTES: usize = 768 * 1024;

/// Most assets one item refers to *(tunable)*.
pub const MAX_ITEM_ASSETS: usize = 16;

/// Most items attached to one run or `Output` cell *(tunable)*. A new item for a target that
/// holds this many removes the target's oldest item first, in a delta of its own
/// ([`crate::document::Document::add_item`]): items are never refused for want of room.
pub const MAX_ITEMS_PER_TARGET: usize = 256;

/// Most items one document holds *(tunable)*: with [`MAX_ITEM_BYTES_PER_DOCUMENT`] it bounds the
/// descriptors every subscribed client holds and every snapshot carries (spec §7.4 kind 1: a
/// snapshot of a few megabytes; §10.3). A new item beyond it removes the document's oldest items
/// first, those of runs that are neither pinned nor bookmarked (and of `Output` cells) before
/// those of marked runs, as retention prunes output (spec §10.3).
pub const MAX_ITEMS_PER_DOCUMENT: usize = 1_024;

/// Most bytes of item descriptors one document holds *(tunable)*, each counted as
/// [`crate::item::OutputItem::budget_bytes`] (at least its encoded size). Beyond it the same
/// rule as [`MAX_ITEMS_PER_DOCUMENT`] applies.
pub const MAX_ITEM_BYTES_PER_DOCUMENT: u64 = 1024 * 1024;

/// Longest start of an item's fallback text kept in its descriptor, in bytes *(tunable)*: the
/// whole text is fetched with the item (spec §9.1), so search and export never need more here.
pub const MAX_ITEM_PREVIEW_BYTES: usize = 1024;

/// Most bytes of stored CROP assets of one kernel session *(tunable)*: the per-session quota of
/// spec §9.5 (256 MB), applied to the assets the daemon stores.
pub const MAX_ASSET_BYTES_PER_SESSION: u64 = 256_000_000;

/// Most bytes of stored CROP assets of one document's items *(tunable)* (spec §9.5, §10.1
/// "Quota + LRU").
pub const MAX_ASSET_BYTES_PER_DOCUMENT: u64 = 512_000_000;

/// Most bytes of stored CROP assets in all *(tunable)* (spec §10.1). Assets are not output: they
/// count against these quotas, not against the output budgets of spec §10.3.
pub const MAX_ASSET_BYTES_TOTAL: u64 = 1_000_000_000;

/// Longest item kind (`console.table`), in bytes *(tunable)*.
pub const MAX_ITEM_KIND_BYTES: usize = 64;

/// Longest media type of an asset (`image/png`), in bytes: RFC 6838 allows 127 per name.
pub const MAX_MEDIA_TYPE_BYTES: usize = 127;

/// Longest reason an error item gives, in bytes *(tunable)*.
pub const MAX_ITEM_ERROR_BYTES: usize = 1024;

/// Most pixels one image is decoded to (spec §9.5 "at most 50 megapixels").
pub const MAX_IMAGE_PIXELS: u64 = 50_000_000;

/// Most bytes one decoded image takes (spec §9.5 "100 MB decoded per image").
pub const MAX_IMAGE_DECODED_BYTES: u64 = 100_000_000;

/// Most bytes of decoded images per kernel session (spec §9.5 "256 MB per kernel session").
pub const MAX_SESSION_IMAGE_BYTES: u64 = 256_000_000;

/// Longest WSL user name a session host reports, in bytes *(tunable)*.
pub const MAX_WSL_USER_BYTES: usize = 256;

/// Smallest terminal width a kernel session is given, in columns (spec §3.9 "minimum of
/// 20 columns × 4 rows", §7.6 "clamped to the minimum pane size").
pub const MIN_TERMINAL_COLS: u16 = 20;

/// Smallest terminal height a kernel session is given, in rows (spec §3.9, §7.6).
pub const MIN_TERMINAL_ROWS: u16 = 4;

/// Largest terminal width, in columns *(tunable)*. Bounds the emulator's grid (spec §10.3).
pub const MAX_TERMINAL_COLS: u16 = 1000;

/// Largest terminal height, in rows *(tunable)*. Bounds the emulator's grid (spec §10.3).
pub const MAX_TERMINAL_ROWS: u16 = 500;

/// True when `text` contains a C0 or C1 control character or DEL.
///
/// Text that reaches a client for display (output, titles, names, link targets) never carries
/// control characters: the emulator has already interpreted them, and a stray one could act on
/// whatever later displays or copies the text (spec §12.1 "Terminal output: untrusted").
#[must_use]
pub fn has_control_chars(text: &str) -> bool {
    text.chars().any(char::is_control)
}

/// A title a program set (OSC 0/2), made safe to display and send (spec §5.6 "sanitized, at
/// most 1,024 characters", §12.2): control characters removed, cut to [`MAX_TITLE_CHARS`].
#[must_use]
pub fn sanitize_title(title: &str) -> String {
    title.chars().filter(|c| !c.is_control()).take(MAX_TITLE_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_limits_have_their_spec_values() {
        assert_eq!(MAX_TITLE_CHARS, 1024);
        assert_eq!(MAX_MARKER_PAYLOAD_BYTES, 4096);
        assert_eq!(MAX_OSC_BYTES, 1 << 20);
        assert_eq!((MIN_TERMINAL_COLS, MIN_TERMINAL_ROWS), (20, 4));
        assert_eq!(COMPLETION_DEADLINE_MS, 150, "spec §4.8");
        assert_eq!(MAX_CROP_MESSAGE_BYTES, 1_000_000, "spec §9.1, §12.2: 1 MB");
        assert_eq!(MAX_ASSET_BYTES, 100_000_000, "spec §9.1: 100 MB");
        assert_eq!(
            (MAX_IMAGE_PIXELS, MAX_IMAGE_DECODED_BYTES, MAX_SESSION_IMAGE_BYTES),
            (50_000_000, 100_000_000, 256_000_000),
            "spec §9.5"
        );
        assert_eq!(MAX_ASSET_BYTES_PER_SESSION, MAX_SESSION_IMAGE_BYTES, "spec §9.5: per session");
    }

    #[test]
    fn asset_quotas_hold_the_largest_asset_and_nest() {
        // An asset of the largest size fits every quota, and each quota fits the next.
        assert!(MAX_ASSET_BYTES <= MAX_ASSET_BYTES_PER_SESSION);
        assert!(MAX_ASSET_BYTES_PER_SESSION <= MAX_ASSET_BYTES_PER_DOCUMENT);
        assert!(MAX_ASSET_BYTES_PER_DOCUMENT <= MAX_ASSET_BYTES_TOTAL);
        assert!(MAX_ITEMS_PER_TARGET <= MAX_ITEMS_PER_DOCUMENT);
    }

    #[test]
    fn crop_content_and_asset_parts_fit_a_frame() {
        // Spec §7.2: the frame is 1 MiB; an item's content and an asset part leave room for the
        // rest of their messages.
        let frame = 1024 * 1024;
        assert!(MAX_CROP_MESSAGE_BYTES + 16 * 1024 < frame);
        assert!(MAX_ASSET_PART_BYTES + 16 * 1024 < frame);
        assert!(MAX_BATCH_CELLS * 20 < frame / 4, "a batch's run IDs");
    }

    #[test]
    fn titles_are_sanitized() {
        assert_eq!(sanitize_title("vim\u{7} notes\u{1b}[2J"), "vim notes[2J");
        let long = "é".repeat(MAX_TITLE_CHARS + 10);
        assert_eq!(sanitize_title(&long).chars().count(), MAX_TITLE_CHARS);
    }

    #[test]
    fn control_characters_are_detected() {
        assert!(!has_control_chars("plain text, émoji 😀, 中文"));
        for bad in ["a\u{1b}[31m", "tab\t", "nl\n", "del\u{7f}", "c1\u{9b}"] {
            assert!(has_control_chars(bad), "{bad:?}");
        }
    }
}
