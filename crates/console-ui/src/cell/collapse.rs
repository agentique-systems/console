//! Which lines of collapsed output are shown, and the notice that stands for the hidden ones
//! (spec §3.4 "Large output").

use std::ops::Range;
use std::rc::Rc;

use console_domain::ids::CellId;
use gpui::{App, Div, Empty, Role, Stateful, Window, div, prelude::*};

use super::header::{ActionHandler, element_id};
use super::model::CellAction;
use super::status::format_lines;
use super::text::TRUNCATION_MARK;
use super::theme::CellTheme;

/// Lines beyond which output collapses by itself (spec §3.4: "beyond 2,000 lines
/// *(tunable)*"). The setting that tunes it is a later milestone.
pub const AUTO_COLLAPSE_LINES: u64 = 2_000;

/// Lines shown at the start of collapsed output.
pub const PREVIEW_HEAD_LINES: u64 = 10;

/// Lines shown at the end of collapsed output.
pub const PREVIEW_TAIL_LINES: u64 = 10;

/// True when output of `lines` lines starts collapsed (spec §3.4). The user's own choice, made
/// with [`CellAction::ToggleCollapse`], replaces it.
#[must_use]
pub fn collapses_automatically(lines: u64) -> bool {
    lines > AUTO_COLLAPSE_LINES
}

/// The head and tail lines of collapsed output (spec §3.4: "showing the head and tail").
///
/// The cell paints `head`, then [`collapsed_notice`] with [`hidden_lines`](Self::hidden_lines),
/// then `tail`. The ranges are line indexes of the output stream.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollapsedPreview {
    /// The lines shown before the notice.
    pub head: Range<u64>,
    /// The lines shown after the notice.
    pub tail: Range<u64>,
}

impl CollapsedPreview {
    /// How many lines are between the two previews and not shown. Never zero.
    #[must_use]
    pub fn hidden_lines(&self) -> u64 {
        self.tail.start - self.head.end
    }
}

/// The preview of collapsed output with lines `lines` that shows `head` lines at the start and
/// `tail` lines at the end.
///
/// `None` when the previews would show every line: such output has nothing to hide, and is
/// painted in full without a notice. Otherwise the ranges are in order, never overlap, and at
/// least one line is hidden between them.
#[must_use]
pub fn collapsed_preview(lines: Range<u64>, head: u64, tail: u64) -> Option<CollapsedPreview> {
    let total = lines.end.saturating_sub(lines.start);
    if total <= head.saturating_add(tail) {
        return None;
    }
    let head_end = lines.start + head;
    let tail_start = lines.end - tail;
    Some(CollapsedPreview { head: lines.start..head_end, tail: tail_start..lines.end })
}

/// The id of the collapsed-lines notice of `cell`: element id, external accessibility id and
/// debug selector.
#[must_use]
pub fn collapsed_notice_id(cell: CellId) -> String {
    format!("console.cell.{cell}.collapsed")
}

/// What the notice for `hidden_lines` hidden lines says, for example
/// `… 4,981 lines hidden · show all`.
#[must_use]
pub fn collapsed_notice_text(hidden_lines: u64) -> String {
    format!("{TRUNCATION_MARK} {} hidden · show all", format_lines(hidden_lines))
}

/// The notice between the head and tail previews of collapsed output (spec §3.4): how many
/// lines are hidden, and the "show all" control.
///
/// The notice is a button and a tab stop. A click, Enter or Space emits
/// [`CellAction::ToggleCollapse`] for `cell` through `on_action`, the same callback the header
/// takes; the notice expands nothing itself. With no hidden line there is nothing to say, and
/// the element is empty.
pub fn collapsed_notice<F>(
    cell: CellId,
    hidden_lines: u64,
    theme: &CellTheme,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(CellId, CellAction, &mut Window, &mut App) + 'static,
{
    if hidden_lines == 0 {
        return Empty.into_any_element();
    }
    notice_element(cell, hidden_lines, theme, Rc::new(on_action)).into_any_element()
}

fn notice_element(
    cell: CellId,
    hidden_lines: u64,
    theme: &CellTheme,
    on_action: ActionHandler,
) -> Stateful<Div> {
    let id = collapsed_notice_id(cell);
    let focus_ring = theme.focus_ring;
    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Button)
        .aria_label(format!("{} hidden, show all lines", format_lines(hidden_lines)))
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
        .on_click(move |_, window, cx| on_action(cell, CellAction::ToggleCollapse, window, cx))
        .child(collapsed_notice_text(hidden_lines))
}

#[cfg(test)]
mod tests {
    use gpui::accesskit::{Action, Node};

    use super::*;

    #[test]
    fn the_notice_says_how_many_lines_are_hidden() {
        assert_eq!(collapsed_notice_text(1), "… 1 line hidden · show all");
        assert_eq!(collapsed_notice_text(4_981), "… 4,981 lines hidden · show all");
    }

    #[test]
    fn the_notice_is_a_button_that_expands() {
        let cell = CellId::new();
        let notice = notice_element(cell, 4_981, &CellTheme::dark(), Rc::new(|_, _, _, _| {}));
        let id = Element::id(&notice).expect("the notice has an id");
        let mut node = Node::new(notice.a11y_role().expect("the notice has a role"));
        notice.write_a11y_info(&mut node);

        let expected_id = collapsed_notice_id(cell);
        assert_eq!(id, element_id(&expected_id));
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some("4,981 lines hidden, show all lines"));
        assert_eq!(node.is_expanded(), Some(false));
        assert_eq!(node.author_id(), Some(expected_id.as_str()));
        assert!(node.supports_action(Action::Focus));
        assert!(node.supports_action(Action::Click));
    }

    #[test]
    fn output_collapses_by_itself_beyond_2000_lines() {
        assert!(!collapses_automatically(0));
        assert!(!collapses_automatically(1_999));
        assert!(!collapses_automatically(2_000));
        assert!(collapses_automatically(2_001));
        assert!(collapses_automatically(u64::MAX));
    }

    #[test]
    fn collapsed_output_shows_head_and_tail_and_counts_the_rest() {
        let preview = collapsed_preview(0..2_001, 10, 10).expect("2,001 lines do not fit in 20");
        assert_eq!(preview.head, 0..10);
        assert_eq!(preview.tail, 1_991..2_001);
        assert_eq!(preview.hidden_lines(), 1_981);

        let preview = collapsed_preview(0..21, 10, 10).expect("one line is hidden");
        assert_eq!((preview.head.clone(), preview.tail.clone()), (0..10, 11..21));
        assert_eq!(preview.hidden_lines(), 1);

        // Removed lines (spec §10.3) are not shown: the head starts at the first line kept.
        let preview = collapsed_preview(500..3_000, 10, 10).expect("lines are hidden");
        assert_eq!((preview.head.clone(), preview.tail.clone()), (500..510, 2_990..3_000));

        // No head or no tail is allowed.
        let preview = collapsed_preview(0..100, 0, 5).expect("95 lines are hidden");
        assert_eq!((preview.head.clone(), preview.tail.clone()), (0..0, 95..100));
        let preview = collapsed_preview(0..100, 0, 0).expect("every line is hidden");
        assert_eq!(preview.hidden_lines(), 100);
    }

    #[test]
    fn output_that_fits_in_its_previews_hides_nothing() {
        assert_eq!(collapsed_preview(0..0, 10, 10), None);
        assert_eq!(collapsed_preview(0..1, 10, 10), None);
        assert_eq!(collapsed_preview(0..20, 10, 10), None);
        assert_eq!(collapsed_preview(5..25, 10, 10), None);
        assert_eq!(collapsed_preview(0..u64::MAX, u64::MAX, u64::MAX), None);
        assert_eq!(collapsed_preview(0..u64::MAX, u64::MAX, 0), None);
        // An empty or reversed range hides nothing.
        assert_eq!(collapsed_preview(9..3, 0, 0), None);
    }

    #[test]
    fn every_line_is_shown_or_counted_exactly_once() {
        for total in [0u64, 1, 19, 20, 21, 22, 100, 2_000, 2_001, 1_000_000] {
            for first in [0u64, 7] {
                let lines = first..first + total;
                for (head, tail) in [(10, 10), (0, 10), (10, 0), (1, 1), (0, 0), (7, 3)] {
                    match collapsed_preview(lines.clone(), head, tail) {
                        None => assert!(total <= head + tail, "{total} {head} {tail}"),
                        Some(preview) => {
                            assert!(preview.hidden_lines() > 0, "{total} {head} {tail}");
                            let shown = (preview.head.end - preview.head.start)
                                + (preview.tail.end - preview.tail.start);
                            assert_eq!(shown + preview.hidden_lines(), total);
                            assert_eq!(preview.head.start, lines.start);
                            assert_eq!(preview.tail.end, lines.end);
                        }
                    }
                }
            }
        }
    }
}
