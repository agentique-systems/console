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
//!   text are plain text with hidden characters made visible. They are bounded in lines,
//!   columns, code points per character and bytes, no more of them is read than is shown, and
//!   each is clipped to its own box; see [`display_command`].
//! * **Keyboard and assistive technology** (spec §7.5): the header is a group named by
//!   [`accessible_label`], which says what Console asserts before it quotes what a program
//!   supplied; each action is a button and a tab stop, in the order header, then actions.
//! * **Frames** (spec §2.4 M-07): the chrome of a closed block asks for no frame; the header
//!   of a running command is drawn again once per second of running time while it is in the
//!   element tree.
//!
//! # What the block list must do
//!
//! * **Virtualise.** A running header wakes its view as long as it is in the element tree,
//!   also when it is scrolled out of sight: GPUI paints clipped children. Build chrome only
//!   for the blocks in the visible range (spec §5.6).
//! * **Keep the content.** [`header_content`] and [`error_content`] read the metadata of a
//!   block. Compute them when the block's revision changes and draw with
//!   [`command_header_from`] and [`error_block_from`]; a running block needs new content once
//!   per second, when its header wakes the view.
//! * **Perform the actions.** The chrome only emits [`BlockAction`]s. `CopyCommand` and
//!   `Rerun` use the original command text, which may contain line feeds and bidirectional
//!   controls: `Rerun` must put it into the prompt **without submitting it** (see
//!   [`BlockAction`]).
//! * **Bind the keys.** Tab and Shift+Tab move through the tab stops with
//!   `Window::focus_next` and `Window::focus_prev`; Enter and Space on an action are handled
//!   here.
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
    ERROR_KIND_MAX_COLS, ERROR_SPOKEN_MAX_BYTES, ERROR_TEXT_MAX_COLS, ERROR_TEXT_MAX_LINES,
    ErrorContent, error_block, error_block_from, error_block_id, error_content,
};
pub use header::{
    GENERIC_OUTPUT_HEADER_ID, UNVERIFIED_BADGE, command_header, command_header_from,
    generic_output_header,
};
pub use model::{
    BlockAction, COMMAND_CUT_LABEL, CommandHeaderModel, HEADER_COMMAND_MAX_COLS,
    HEADER_COMMAND_MAX_LINES, HEADER_CWD_MAX_COLS, HEADER_ENV_MAX_COLS, HeaderContent, HeaderPart,
    RunningClock, accessible_label, action_id, header_content, header_content_for, header_id,
    part_id,
};
pub use status::{
    ColorRole, RUNNING_STEPS, StatusIcon, StatusPresentation, format_duration, format_rows,
    format_running_time, running_glyph, spoken_duration, status_presentation,
};
pub use text::{
    CLUSTER_CUT_MARK, DisplayCommand, MAX_CLUSTER_CODE_POINTS, MAX_LABEL_BYTES, MAX_LINE_BYTES,
    MAX_LINE_SCAN_BYTES, MAX_TEXT_SCAN_BYTES, TAB_WIDTH, TRUNCATION_MARK, display_command,
    display_cwd,
};
pub use theme::{BlockTheme, contrast_ratio, relative_luminance};
