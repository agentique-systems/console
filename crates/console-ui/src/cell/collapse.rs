//! The notice that stands for the lines of collapsed output that are not shown (spec §3.4
//! "Large output collapses automatically beyond 2,000 lines, showing the head and tail with a
//! 'show all' control").
//!
//! Which lines are head and tail is `console-document-view`'s decision
//! (`console_document_view::collapsed_lines`); this is the control between them.

use std::rc::Rc;

use console_domain::ids::CellId;
use gpui::{App, Div, Empty, Role, Stateful, Window, div, prelude::*};

use super::header::{ActionHandler, element_id};
use super::model::CellAction;
use super::status::format_lines;
use super::text::TRUNCATION_MARK;
use super::theme::CellTheme;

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

/// The notice between the head and tail of collapsed output (spec §3.4): how many lines are
/// hidden, and the "show all" control.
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
}
