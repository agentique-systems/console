//! Which rows of a collapsed block are shown, and the notice that stands for the hidden ones
//! (spec §4.6).

use std::ops::Range;
use std::rc::Rc;

use console_domain::BlockId;
use console_render::collapsed_rows;
use gpui::{App, Div, Empty, Role, Stateful, Window, div, prelude::*};

use super::header::{ActionHandler, element_id};
use super::model::BlockAction;
use super::status::format_rows;
use super::text::TRUNCATION_MARK;
use super::theme::BlockTheme;

/// Rows beyond which the output of a block collapses by itself (spec §4.6: "beyond 5,000 rows
/// *(tunable)*"). The setting that tunes it is a later milestone.
pub const AUTO_COLLAPSE_ROWS: u64 = 5_000;

/// Rows shown at the start of a collapsed block.
pub const PREVIEW_HEAD_ROWS: u64 = 10;

/// Rows shown at the end of a collapsed block.
pub const PREVIEW_TAIL_ROWS: u64 = 10;

/// True when a block of `total_rows` rows starts collapsed (spec §4.6). The user's own choice,
/// made with [`BlockAction::ToggleCollapse`](super::BlockAction::ToggleCollapse), replaces it.
#[must_use]
pub fn collapses_automatically(total_rows: u64) -> bool {
    total_rows > AUTO_COLLAPSE_ROWS
}

/// The head and tail rows of a collapsed block (spec §4.6: "a head and tail preview").
///
/// The block list paints `head`, then [`collapsed_notice`](super::collapsed_notice) with
/// [`hidden_rows`](Self::hidden_rows), then `tail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollapsedPreview {
    /// The rows shown before the notice.
    pub head: Range<u64>,
    /// The rows shown after the notice.
    pub tail: Range<u64>,
}

impl CollapsedPreview {
    /// How many rows are between the two previews and not shown. Never zero.
    #[must_use]
    pub fn hidden_rows(&self) -> u64 {
        self.tail.start - self.head.end
    }
}

/// The preview of a collapsed block of `total_rows` rows that shows `head` rows at the start
/// and `tail` rows at the end.
///
/// `None` when the previews would show every row: such a block has nothing to hide, and is
/// painted in full without a notice. Otherwise the ranges are those of
/// [`console_render::collapsed_rows`]: in order, never overlapping, and at least one row is
/// hidden between them.
#[must_use]
pub fn collapsed_preview(total_rows: u64, head: u64, tail: u64) -> Option<CollapsedPreview> {
    // With the limit at `head + tail`, a block is cut only when a row would be hidden.
    let (head, tail) = collapsed_rows(total_rows, head.saturating_add(tail), head, tail)?;
    Some(CollapsedPreview { head, tail })
}

/// The id of the collapsed-rows notice of `block`: element id, external accessibility id and
/// debug selector.
#[must_use]
pub fn collapsed_notice_id(block: BlockId) -> String {
    format!("console.block.{block}.collapsed")
}

/// What the notice for `hidden_rows` hidden rows says, for example
/// `… 4,981 rows hidden · show all`.
#[must_use]
pub fn collapsed_notice_text(hidden_rows: u64) -> String {
    format!("{TRUNCATION_MARK} {} hidden · show all", format_rows(hidden_rows))
}

/// The notice between the head and tail previews of a collapsed block (spec §4.6): how many
/// rows are hidden, and the way to show them.
///
/// The notice is a button and a tab stop. A click, Enter or Space emits
/// [`BlockAction::ToggleCollapse`] for `block` through `on_action`, the same callback the
/// header takes; the notice expands nothing itself. With no hidden row there is nothing to
/// say, and the element is empty.
pub fn collapsed_notice<F>(
    block: BlockId,
    hidden_rows: u64,
    theme: &BlockTheme,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(BlockId, BlockAction, &mut Window, &mut App) + 'static,
{
    if hidden_rows == 0 {
        return Empty.into_any_element();
    }
    notice_element(block, hidden_rows, theme, Rc::new(on_action)).into_any_element()
}

fn notice_element(
    block: BlockId,
    hidden_rows: u64,
    theme: &BlockTheme,
    on_action: ActionHandler,
) -> Stateful<Div> {
    let id = collapsed_notice_id(block);
    let focus_ring = theme.focus_ring;
    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Button)
        .aria_label(format!("{} hidden, show all rows", format_rows(hidden_rows)))
        .aria_expanded(false)
        .tab_index(0)
        .w_full()
        .flex_none()
        .flex()
        .justify_center()
        .py_1()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_xs()
        .text_color(theme.muted_text)
        .on_click(move |_, window, cx| on_action(block, BlockAction::ToggleCollapse, window, cx))
        .child(collapsed_notice_text(hidden_rows))
}

#[cfg(test)]
mod tests {
    use gpui::accesskit::{Action, Node};

    use super::*;

    #[test]
    fn the_notice_says_how_many_rows_are_hidden() {
        assert_eq!(collapsed_notice_text(1), "… 1 row hidden · show all");
        assert_eq!(collapsed_notice_text(4_981), "… 4,981 rows hidden · show all");
    }

    #[test]
    fn the_notice_is_a_button_that_expands() {
        let block = BlockId::new();
        let notice = notice_element(block, 4_981, &BlockTheme::dark(), Rc::new(|_, _, _, _| {}));
        let id = Element::id(&notice).expect("the notice has an id");
        let mut node = Node::new(notice.a11y_role().expect("the notice has a role"));
        notice.write_a11y_info(&mut node);

        let expected_id = collapsed_notice_id(block);
        assert_eq!(id, element_id(&expected_id));
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some("4,981 rows hidden, show all rows"));
        assert_eq!(node.is_expanded(), Some(false));
        assert_eq!(node.author_id(), Some(expected_id.as_str()));
        assert!(node.supports_action(Action::Focus));
        assert!(node.supports_action(Action::Click));
    }

    #[test]
    fn blocks_collapse_by_themselves_beyond_5000_rows() {
        assert!(!collapses_automatically(0));
        assert!(!collapses_automatically(4_999));
        assert!(!collapses_automatically(5_000));
        assert!(collapses_automatically(5_001));
        assert!(collapses_automatically(u64::MAX));
    }

    #[test]
    fn a_collapsed_block_shows_head_and_tail_and_counts_the_rest() {
        let preview = collapsed_preview(5_001, 10, 10).expect("5,001 rows do not fit in 20");
        assert_eq!(preview.head, 0..10);
        assert_eq!(preview.tail, 4_991..5_001);
        assert_eq!(preview.hidden_rows(), 4_981);

        let preview = collapsed_preview(21, 10, 10).expect("one row is hidden");
        assert_eq!((preview.head.clone(), preview.tail.clone()), (0..10, 11..21));
        assert_eq!(preview.hidden_rows(), 1);

        // No head or no tail is allowed.
        let preview = collapsed_preview(100, 0, 5).expect("95 rows are hidden");
        assert_eq!((preview.head.clone(), preview.tail.clone()), (0..0, 95..100));
        assert_eq!(preview.hidden_rows(), 95);
        let preview = collapsed_preview(100, 0, 0).expect("every row is hidden");
        assert_eq!(preview.hidden_rows(), 100);
    }

    #[test]
    fn a_block_that_fits_in_its_previews_hides_nothing() {
        assert_eq!(collapsed_preview(0, 10, 10), None);
        assert_eq!(collapsed_preview(1, 10, 10), None);
        assert_eq!(collapsed_preview(20, 10, 10), None);
        assert_eq!(collapsed_preview(u64::MAX, u64::MAX, u64::MAX), None);
        assert_eq!(collapsed_preview(u64::MAX, u64::MAX, 0), None);
    }

    #[test]
    fn every_row_is_shown_or_counted_exactly_once() {
        for total in [0, 1, 19, 20, 21, 22, 100, 5_000, 5_001, 1_000_000] {
            for (head, tail) in [(10, 10), (0, 10), (10, 0), (1, 1), (0, 0), (7, 3)] {
                match collapsed_preview(total, head, tail) {
                    None => assert!(total <= head + tail, "{total} {head} {tail}"),
                    Some(preview) => {
                        assert!(preview.hidden_rows() > 0, "{total} {head} {tail}");
                        let shown = (preview.head.end - preview.head.start)
                            + (preview.tail.end - preview.tail.start);
                        assert_eq!(shown + preview.hidden_rows(), total);
                        assert_eq!(preview.head.start, 0);
                        assert_eq!(preview.tail.end, total);
                    }
                }
            }
        }
    }
}
