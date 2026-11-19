//! Cell chrome: the visual and accessible frame around a cell (spec §2.3, §3.2, §3.4, §4.9,
//! §8.5).
//!
//! The elements here are driven by plain view-model structs that the notebook builds from the
//! document. They own no state of the document and perform no action: a click or a key press
//! only **emits** a [`CellAction`], and the caller decides what happens.
//!
//! | Element | Shows |
//! |---|---|
//! | [`command_header`] | execution number, command text, status (icon and text), exit, duration, working directory, environment tag, "unverified" badge, runbook marker, earlier runs, actions |
//! | [`cell_notice`] | the heading of an `Output` cell ("background output") or a `System` cell ("Kernel startup output", "Kernel restarted", "Session ended — …") |
//! | [`collapsed_notice`] | how many lines collapsed output hides, and "show all" |
//!
//! # Rules the chrome keeps
//!
//! * **Never colour alone** (spec §3.4, §8.5): every status has an icon and a text; see
//!   [`status_presentation`]. [`CellTheme`] only adds the colour.
//! * **Nothing invented**: an absent execution number, time or working directory is shown as
//!   nothing; see [`header_content`].
//! * **Trust is visible** (spec §4.9): unverified metadata (Prompt level) carries a badge and
//!   says "unverified" in the accessible label.
//! * **Untrusted text** (spec §12.2): command text and working directory are plain text with
//!   hidden characters made visible. They are bounded in lines, columns, code points per
//!   character and bytes, no more of them is read than is shown, and each is clipped to its own
//!   box; see [`display_command`].
//! * **Keyboard and assistive technology** (spec §8.5): a header is a group named by
//!   [`accessible_label`], which says what Console asserts before it quotes what a user or a
//!   program supplied; each action is a button and a tab stop, in the order header, then
//!   actions.
//! * **Frames** (spec §1.5 M-09): the chrome of a finished run asks for no frame; the header of
//!   a running run is drawn again once per second of running time while it is in the element
//!   tree.

mod collapse;
mod header;
mod model;
mod notice;
mod status;
mod text;
mod theme;

pub use collapse::{
    AUTO_COLLAPSE_LINES, CollapsedPreview, PREVIEW_HEAD_LINES, PREVIEW_TAIL_LINES,
    collapsed_notice, collapsed_notice_id, collapsed_notice_text, collapsed_preview,
    collapses_automatically,
};
pub use header::{UNVERIFIED_BADGE, command_header, command_header_from};
pub use model::{
    CellAction, CommandHeaderModel, HEADER_COMMAND_MAX_COLS, HEADER_COMMAND_MAX_LINES,
    HEADER_CWD_MAX_COLS, HEADER_ENV_MAX_COLS, HeaderContent, HeaderPart, NOT_RUN, RUNBOOK_MARKER,
    RunningClock, accessible_label, action_id, header_content, header_id, part_id,
};
pub use notice::{
    Notice, NoticeContent, NoticeModel, cell_notice, lost_reason, notice_content, notice_id,
};
pub use status::{
    ColorRole, RUNNING_STEPS, StatusIcon, StatusPresentation, format_count, format_duration,
    format_lines, format_running_time, running_glyph, spoken_duration, status_presentation,
};
pub use text::{
    CLUSTER_CUT_MARK, DisplayCommand, MAX_CLUSTER_CODE_POINTS, MAX_LABEL_BYTES, MAX_LINE_BYTES,
    MAX_LINE_SCAN_BYTES, MAX_TEXT_SCAN_BYTES, TAB_WIDTH, TRUNCATION_MARK, display_body,
    display_command, display_cwd,
};
pub use theme::{CellTheme, contrast_ratio, relative_luminance};
