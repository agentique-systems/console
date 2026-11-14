//! Block chrome: the visual and accessible frame around a block (spec §4.6, §5.2, §7.5).
//!
//! The elements here are driven by plain view-model structs that the caller builds from the
//! document model. They own no state of the document and perform no action: a click or a key
//! press only **emits** a [`BlockAction`], and the caller decides what happens.
//!
//! | Element | Shows |
//! |---|---|
//! | [`command_header`] | command text, status (icon and text), duration, working directory, environment tag, "unverified" badge, actions |
//! | [`generic_output_header`] | a thin line: without shell integration there is no metadata, and none is invented |
//! | [`collapsed_notice`] | how many rows a collapsed block hides, and the way to show them |
//! | [`error_block`] | the kind id and fallback text of content this build cannot render |
//!
//! # Rules the chrome keeps
//!
//! * **Never colour alone** (spec §4.6, §7.5): every status has an icon and a text; see
//!   [`status_presentation`]. [`BlockTheme`] only adds the colour.
//! * **Nothing invented** (spec §4.6, §5.4 rule 6): absent command text, exit or working
//!   directory is shown as nothing or as "exit unknown"; see [`header_content`].
//! * **Trust is visible** (spec §5.2, §5.4 rule 2): unverified metadata carries a badge and
//!   says "unverified" in the accessible label.
//! * **Untrusted text** (spec §13.2): command text, working directory, kind id and fallback
//!   text are plain text, bounded, with hidden characters made visible; see
//!   [`display_command`].
//! * **Keyboard and assistive technology** (spec §7.5): the header is a group named by
//!   [`accessible_label`]; each action is a button and a tab stop, in the order header, then
//!   actions.
//! * **Frames** (spec §2.4 M-07): the chrome of a closed block asks for no frame; the header
//!   of a running command is drawn again once per second while it is painted.
//!
//! # Use in a view's `render`
//!
//! ```text
//! let view = cx.weak_entity();
//! let on_action = move |block, action, window: &mut Window, cx: &mut App| {
//!     view.update(cx, |view, cx| view.on_block_action(block, action, window, cx)).ok();
//! };
//! let model = CommandHeaderModel { block, meta, lifecycle, trust, exec_env, now, collapsed, total_rows };
//! let preview = collapsed.then(|| collapsed_preview(total_rows, PREVIEW_HEAD_ROWS, PREVIEW_TAIL_ROWS)).flatten();
//! div()
//!     .child(command_header(&model, &theme, on_action.clone()))
//!     // … the rows of `preview.head`, or every row when there is no preview …
//!     .children(preview.map(|preview| collapsed_notice(block, preview.hidden_rows(), &theme, on_action)))
//!     // … the rows of `preview.tail`
//! ```
//!
//! `now` is read by the caller when it renders. While a command runs, its header wakes the
//! view once per second, so the view only has to read the clock again.

mod collapse;
mod error;
mod header;
mod model;
mod status;
mod text;
mod theme;

pub use collapse::{
    AUTO_COLLAPSE_ROWS, CollapsedPreview, PREVIEW_HEAD_ROWS, PREVIEW_TAIL_ROWS, collapsed_notice,
    collapsed_notice_id, collapsed_notice_text, collapsed_preview, collapses_automatically,
};
pub use error::{
    ERROR_KIND_MAX_COLS, ERROR_TEXT_MAX_COLS, ERROR_TEXT_MAX_LINES, ErrorContent, error_block,
    error_block_id, error_content,
};
pub use header::{
    GENERIC_OUTPUT_HEADER_ID, UNVERIFIED_BADGE, command_header, generic_output_header,
};
pub use model::{
    BlockAction, CommandHeaderModel, HEADER_COMMAND_MAX_COLS, HEADER_COMMAND_MAX_LINES,
    HEADER_CWD_MAX_COLS, HEADER_ENV_MAX_COLS, HeaderContent, HeaderPart, RunningClock,
    accessible_label, action_id, header_content, header_id, part_id,
};
pub use status::{
    ColorRole, RUNNING_STEPS, StatusIcon, StatusPresentation, format_duration, format_rows,
    format_running_time, running_glyph, spoken_duration, status_presentation,
};
pub use text::{DisplayCommand, TAB_WIDTH, TRUNCATION_MARK, display_command, display_cwd};
pub use theme::{BlockTheme, contrast_ratio, relative_luminance};
