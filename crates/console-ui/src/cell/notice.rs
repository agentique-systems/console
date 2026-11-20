//! The heading of an `Output` or `System` cell (spec §2.3, §3.2, §4.4 item 7, §4.5 rule 2,
//! §3.10 "Restart kernel", §10.4).
//!
//! These cells are Console's own: their text is fixed here, and nothing in it comes from a
//! program. A cell that holds output (background output, kernel startup output) can be
//! collapsed and expanded like a command cell's output; kernel startup output starts collapsed.

use std::rc::Rc;

use console_domain::ids::CellId;
use console_domain::kernel::LostReason;
use gpui::{App, Div, Role, Stateful, Window, div, prelude::*};

use super::header::{ActionHandler, element_id};
use super::model::{CellAction, action_id};
use super::status::format_lines;
use super::theme::CellTheme;

/// What an `Output` or `System` cell says (spec §2.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// Output that arrived while no run was in progress (spec §4.5 rule 2), one cell per
    /// burst, with the local time its first line arrived, as `21:04:12`.
    BackgroundOutput {
        /// The local time of the first line.
        at: String,
    },
    /// What the kernel's startup files printed before the integration started (spec §4.4
    /// item 7); collapsed by default.
    StartupOutput,
    /// A new kernel session serves the surface; execution numbers start again (spec §3.10).
    KernelRestarted,
    /// The kernel session was lost (spec §6.6, §10.4).
    SessionEnded(LostReason),
}

impl Notice {
    /// Whether this cell holds output lines of its own (fetched by cell, spec §7.4).
    #[must_use]
    pub fn holds_output(&self) -> bool {
        matches!(self, Self::BackgroundOutput { .. } | Self::StartupOutput)
    }

    /// Whether the cell starts collapsed (spec §4.4 item 7: startup output "collapsed").
    #[must_use]
    pub fn starts_collapsed(&self) -> bool {
        matches!(self, Self::StartupOutput)
    }
}

/// Everything the heading of an `Output` or `System` cell shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeModel {
    /// The cell. The collapse toggle is emitted with it.
    pub cell: CellId,
    /// What the cell says.
    pub notice: Notice,
    /// Lines of output the cell holds; 0 for a notice without output.
    pub lines: u64,
    /// Whether its output is collapsed.
    pub collapsed: bool,
}

/// The exact content of a notice heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeContent {
    /// The glyph before the title; the title says the same in words.
    pub glyph: &'static str,
    /// The title, for example `background output · 21:04:12`.
    pub title: String,
    /// The line count, for a cell that holds output.
    pub lines: Option<String>,
    /// Whether the heading offers the collapse toggle.
    pub collapsible: bool,
    /// Whether the output is collapsed.
    pub collapsed: bool,
    /// The accessible label of the heading.
    pub label: String,
}

/// The id of the heading of `cell`: element id, external accessibility id and debug selector.
#[must_use]
pub fn notice_id(cell: CellId) -> String {
    format!("console.cell.{cell}.notice")
}

/// Decides what the heading of `model` shows.
#[must_use]
pub fn notice_content(model: &NoticeModel) -> NoticeContent {
    let (glyph, title) = match &model.notice {
        Notice::BackgroundOutput { at } => ("»", format!("background output · {at}")),
        Notice::StartupOutput => ("»", "Kernel startup output".to_owned()),
        Notice::KernelRestarted => ("↻", "Kernel restarted".to_owned()),
        Notice::SessionEnded(reason) => ("⊘", format!("Session ended — {}", lost_reason(*reason))),
    };
    let holds_output = model.notice.holds_output();
    let lines = holds_output.then(|| format_lines(model.lines));
    let collapsible = holds_output && (model.lines > 0 || model.collapsed);
    let mut label = title.clone();
    if let Some(lines) = &lines {
        label.push_str(", ");
        label.push_str(lines);
        if model.collapsed {
            label.push_str(", collapsed");
        }
    }
    NoticeContent { glyph, title, lines, collapsible, collapsed: model.collapsed, label }
}

/// The words for why a kernel session was lost (spec §10.4: "Session ended — system restart",
/// "engine stopped", "WSL stopped").
#[must_use]
pub fn lost_reason(reason: LostReason) -> &'static str {
    match reason {
        LostReason::HostLost => "session host lost",
        LostReason::WslStopped => "WSL stopped",
        LostReason::SystemRestart => "system restart",
        LostReason::EngineStopped => "engine stopped",
    }
}

/// The heading of an `Output` or `System` cell: a group named by its label and a tab stop,
/// with the collapse toggle when the cell holds output. The toggle emits
/// [`CellAction::ToggleCollapse`] through `on_action`, as a command header does.
pub fn cell_notice<F>(
    model: &NoticeModel,
    theme: &CellTheme,
    on_action: F,
) -> impl IntoElement + use<F>
where
    F: Fn(CellId, CellAction, &mut Window, &mut App) + 'static,
{
    notice_element(model.cell, &notice_content(model), theme, Rc::new(on_action))
}

fn notice_element(
    cell: CellId,
    content: &NoticeContent,
    theme: &CellTheme,
    on_action: ActionHandler,
) -> Stateful<Div> {
    let id = notice_id(cell);
    let focus_ring = theme.focus_ring;
    let toggle =
        content.collapsible.then(|| toggle_button(cell, content.collapsed, theme, on_action));
    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Group)
        .aria_label(content.label.clone())
        .tab_index(0)
        .w_full()
        .flex_none()
        .overflow_hidden()
        .flex()
        .items_center()
        .gap_2()
        .px_2()
        .py_1()
        .bg(theme.background)
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_xs()
        .text_color(theme.muted_text)
        .children(toggle)
        .child(div().flex_none().child(content.glyph))
        .child(div().flex_none().child(content.title.clone()))
        .children(content.lines.clone().map(|lines| div().flex_none().child(lines)))
}

fn toggle_button(
    cell: CellId,
    collapsed: bool,
    theme: &CellTheme,
    on_action: ActionHandler,
) -> Stateful<Div> {
    let action = CellAction::ToggleCollapse;
    let id = action_id(cell, action);
    let focus_ring = theme.focus_ring;
    div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector(move || id)
        .role(Role::Button)
        .aria_label(action.label(collapsed))
        .aria_expanded(!collapsed)
        .tab_index(0)
        .flex_none()
        .px_1()
        .rounded_sm()
        .border_1()
        .border_color(theme.border)
        .focus(move |style| style.border_color(focus_ring))
        .text_color(theme.action_text)
        .on_click(move |_, window, cx| on_action(cell, action, window, cx))
        .child(if collapsed { "▸" } else { "▾" })
}

#[cfg(test)]
mod tests {
    use gpui::accesskit::{Action, Node};

    use super::*;

    fn model(notice: Notice, lines: u64, collapsed: bool) -> NoticeModel {
        NoticeModel { cell: CellId::new(), notice, lines, collapsed }
    }

    fn content(notice: Notice, lines: u64, collapsed: bool) -> NoticeContent {
        notice_content(&model(notice, lines, collapsed))
    }

    #[test]
    fn every_notice_has_its_text() {
        let background = content(Notice::BackgroundOutput { at: "21:04:12".into() }, 1, false);
        assert_eq!(background.title, "background output · 21:04:12");
        assert_eq!(background.lines.as_deref(), Some("1 line"));
        assert_eq!(background.label, "background output · 21:04:12, 1 line");
        assert!(background.collapsible);

        let startup = content(Notice::StartupOutput, 12, true);
        assert_eq!(startup.title, "Kernel startup output");
        assert_eq!(startup.label, "Kernel startup output, 12 lines, collapsed");
        assert!(startup.collapsible && startup.collapsed);

        let restarted = content(Notice::KernelRestarted, 0, false);
        assert_eq!((restarted.glyph, restarted.title.as_str()), ("↻", "Kernel restarted"));
        assert_eq!(restarted.lines, None);
        assert!(!restarted.collapsible);
        assert_eq!(restarted.label, "Kernel restarted");

        for (reason, words) in [
            (LostReason::SystemRestart, "Session ended — system restart"),
            (LostReason::EngineStopped, "Session ended — engine stopped"),
            (LostReason::WslStopped, "Session ended — WSL stopped"),
            (LostReason::HostLost, "Session ended — session host lost"),
        ] {
            assert_eq!(content(Notice::SessionEnded(reason), 0, false).title, words);
        }
    }

    #[test]
    fn only_kernel_startup_output_starts_collapsed() {
        assert!(Notice::StartupOutput.starts_collapsed());
        assert!(!Notice::BackgroundOutput { at: String::new() }.starts_collapsed());
        assert!(!Notice::KernelRestarted.starts_collapsed());
        assert!(Notice::StartupOutput.holds_output());
        assert!(!Notice::SessionEnded(LostReason::HostLost).holds_output());
    }

    #[test]
    fn empty_output_offers_nothing_to_collapse() {
        assert!(!content(Notice::StartupOutput, 0, false).collapsible);
        // A collapsed cell can always be expanded again.
        assert!(content(Notice::StartupOutput, 0, true).collapsible);
    }

    #[test]
    fn the_heading_is_a_named_group_with_a_toggle() {
        let model = model(Notice::StartupOutput, 3, true);
        let element = notice_element(
            model.cell,
            &notice_content(&model),
            &CellTheme::dark(),
            Rc::new(|_, _, _, _| {}),
        );
        let id = Element::id(&element).expect("an id");
        let mut node = Node::new(element.a11y_role().expect("a role"));
        element.write_a11y_info(&mut node);
        assert_eq!(id, element_id(&notice_id(model.cell)));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(node.label(), Some("Kernel startup output, 3 lines, collapsed"));
        assert!(node.supports_action(Action::Focus));

        let toggle = toggle_button(model.cell, true, &CellTheme::dark(), Rc::new(|_, _, _, _| {}));
        let mut node = Node::new(toggle.a11y_role().expect("a role"));
        toggle.write_a11y_info(&mut node);
        assert_eq!(node.role(), Role::Button);
        assert_eq!(node.label(), Some("Expand output"));
        assert_eq!(node.is_expanded(), Some(false));
        assert!(node.supports_action(Action::Click));
    }
}
