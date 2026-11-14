//! The error block for content this build cannot render (spec §8.2, §5.2 `Error`).
//!
//! "Unknown kinds or versions render as an `Error` block with the fallback text; they never
//! crash the client." The block shows the kind id and the fallback text and nothing else: no
//! payload, no action, no guess at what the content might have been. Both strings come from
//! a producer and are untrusted (spec §13.2).

use console_domain::BlockId;
use gpui::{Div, Role, Stateful, div, prelude::*};

use super::header::element_id;
use super::status::StatusIcon;
use super::text::{DisplayCommand, Keep, display_command, single_line};
use super::theme::BlockTheme;

/// Columns of a kind id an error block shows.
pub const ERROR_KIND_MAX_COLS: usize = 80;
/// Lines of fallback text an error block shows before it counts the rest. A CROP message may
/// carry up to 1 MB (spec §8.2); the block list is not the place to read it.
pub const ERROR_TEXT_MAX_LINES: usize = 20;
/// Columns of a line of fallback text an error block shows before it cuts the line.
pub const ERROR_TEXT_MAX_COLS: usize = 200;

/// What stands in front of the kind id, so that the block is recognisable without colour.
const ERROR_TITLE: &str = "Unsupported content";

/// The exact content of an error block: every string it draws or announces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorContent {
    /// The title line, for example `Unsupported content · console.chart`.
    pub title: String,
    /// The fallback text to show; empty when the producer sent none.
    pub text: DisplayCommand,
    /// The accessible label of the block, for example
    /// `Unsupported content, kind console.chart`.
    pub label: String,
    /// The fallback text as assistive technology reads it: the shown lines, and a note for
    /// the lines that are not shown. `None` when there is no fallback text.
    pub spoken_text: Option<String>,
}

/// Decides what the error block for an unknown `kind_id` shows (spec §8.2).
///
/// The kind id is one bounded line and the fallback text is bounded in lines and columns;
/// hidden characters in either are made visible, as in [`display_command`]. An empty kind id
/// or fallback text is shown as nothing.
#[must_use]
pub fn error_content(kind_id: &str, fallback_text: &str) -> ErrorContent {
    let kind = single_line(kind_id, ERROR_KIND_MAX_COLS, Keep::Start);
    let (title, label) = if kind.is_empty() {
        (ERROR_TITLE.to_owned(), ERROR_TITLE.to_owned())
    } else {
        (format!("{ERROR_TITLE} · {kind}"), format!("{ERROR_TITLE}, kind {kind}"))
    };

    let text = display_command(fallback_text, ERROR_TEXT_MAX_LINES, ERROR_TEXT_MAX_COLS);
    let spoken_text = (!text.is_empty()).then(|| {
        let mut lines = text.lines.clone();
        lines.extend(text.hidden_lines_note());
        lines.join("\n")
    });
    ErrorContent { title, text, label, spoken_text }
}

/// The id of the error block that stands for `block`: element id, external accessibility id
/// and debug selector. Its fallback text has the id with `.text` appended.
#[must_use]
pub fn error_block_id(block: BlockId) -> String {
    format!("console.block.{block}.error")
}

/// The block shown in place of content whose kind or version this build does not know
/// (spec §8.2): the kind id and the producer's fallback text, as plain text.
///
/// The block is an accessibility group named by the kind; the fallback text is a text node
/// inside it (spec §8.2: the fallback text "is used for … accessibility"). It has no action
/// and takes no keyboard focus.
pub fn error_block(
    block: BlockId,
    kind_id: &str,
    fallback_text: &str,
    theme: &BlockTheme,
) -> impl IntoElement {
    error_element(block, &error_content(kind_id, fallback_text), theme)
}

fn error_element(block: BlockId, content: &ErrorContent, theme: &BlockTheme) -> Stateful<Div> {
    let id = error_block_id(block);
    let title = div()
        .flex()
        .gap_1()
        .text_color(theme.error_text)
        .child(StatusIcon::Failed.glyph())
        .child(content.title.clone());

    let element = div()
        .id(element_id(&id))
        .accessibility_id(id.clone())
        .debug_selector({
            let id = id.clone();
            move || id
        })
        .role(Role::Group)
        .aria_label(content.label.clone())
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .bg(theme.error_background)
        .border_1()
        .border_color(theme.error_text)
        .text_sm()
        .child(title);
    match fallback_text_element(&id, content, theme) {
        Some(text) => element.child(text),
        None => element,
    }
}

/// The fallback text: a text node named by its value (see `root.rs` for why a `Label` node
/// carries its text as the value).
fn fallback_text_element(
    block_id: &str,
    content: &ErrorContent,
    theme: &BlockTheme,
) -> Option<Stateful<Div>> {
    let spoken = content.spoken_text.clone()?;
    let id = format!("{block_id}.text");
    Some(
        div()
            .id(element_id(&id))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(Role::Label)
            .aria_value(spoken)
            .flex()
            .flex_col()
            .text_color(theme.text)
            .children(content.text.lines.iter().map(|line| {
                let text = if line.is_empty() { " " } else { line.as_str() };
                div().child(text.to_owned())
            }))
            .children(
                content
                    .text
                    .hidden_lines_note()
                    .map(|note| div().text_xs().text_color(theme.muted_text).child(note)),
            ),
    )
}

#[cfg(test)]
mod tests {
    use gpui::ElementId;
    use gpui::accesskit::{Action, Node};

    use super::*;

    fn node_of(element: &Stateful<Div>) -> (ElementId, Node) {
        let id = Element::id(element).expect("an accessible element has an id");
        let role = element.a11y_role().expect("an accessible element has a role");
        let mut node = Node::new(role);
        element.write_a11y_info(&mut node);
        (id, node)
    }

    /// Required test 6: the kind id and the fallback text, and nothing else.
    #[test]
    fn an_error_block_shows_the_kind_id_and_the_fallback_text_and_nothing_else() {
        let content = error_content("console.chart", "parse 12.4\nrender 8.1");
        assert_eq!(
            content,
            ErrorContent {
                title: "Unsupported content · console.chart".to_owned(),
                text: DisplayCommand {
                    lines: vec!["parse 12.4".to_owned(), "render 8.1".to_owned()],
                    hidden_lines: 0,
                    clipped: false,
                },
                label: "Unsupported content, kind console.chart".to_owned(),
                spoken_text: Some("parse 12.4\nrender 8.1".to_owned()),
            }
        );
    }

    #[test]
    fn empty_strings_are_shown_as_nothing() {
        let content = error_content("", "");
        assert_eq!(content.title, "Unsupported content");
        assert_eq!(content.label, "Unsupported content");
        assert!(content.text.is_empty());
        assert_eq!(content.spoken_text, None);

        let content = error_content("vendor.widget", "");
        assert_eq!(content.title, "Unsupported content · vendor.widget");
        assert_eq!(content.spoken_text, None);
    }

    #[test]
    fn kind_id_and_fallback_text_are_untrusted_and_bounded() {
        let kind = format!("evil\u{202E}\n{}", "k".repeat(500));
        let text = format!("{}\n", "t".repeat(1000)).repeat(100);
        let content = error_content(&kind, &text);

        // The kind id is one line: its line feed is marked, not obeyed.
        assert!(
            content.title.starts_with("Unsupported content · evil⟨U+202E⟩⟨U+000A⟩kkk"),
            "{}",
            content.title
        );
        assert!(content.title.ends_with('…'));
        let kind_shown = content.title.trim_start_matches("Unsupported content · ");
        assert_eq!(kind_shown.chars().count(), ERROR_KIND_MAX_COLS);

        assert_eq!(content.text.lines.len(), ERROR_TEXT_MAX_LINES);
        assert_eq!(content.text.hidden_lines, 80);
        for line in &content.text.lines {
            assert_eq!(line.chars().count(), ERROR_TEXT_MAX_COLS);
        }
        let spoken = content.spoken_text.expect("fallback text");
        assert!(spoken.ends_with("\n… 80 more lines"), "the cut is announced");
        assert!(spoken.len() < ERROR_TEXT_MAX_LINES * (ERROR_TEXT_MAX_COLS + 4) + 32);

        // Hidden characters in the fallback text are made visible as well.
        let content = error_content("console.table", "a\u{200B}b\tc");
        assert_eq!(content.text.lines, ["a⟨U+200B⟩b  c"]);
    }

    #[test]
    fn the_block_is_a_group_and_its_fallback_text_a_text_node() {
        let block = BlockId::new();
        let theme = BlockTheme::dark();
        let content = error_content("console.chart", "parse 12.4\nrender 8.1");

        let element = error_element(block, &content, &theme);
        let (id, node) = node_of(&element);
        let expected_id = error_block_id(block);
        assert_eq!(id, element_id(&expected_id));
        assert_eq!(node.role(), Role::Group);
        assert_eq!(node.label(), Some("Unsupported content, kind console.chart"));
        assert_eq!(node.author_id(), Some(expected_id.as_str()));
        assert!(!node.supports_action(Action::Click), "an error block has no action");
        assert!(!node.supports_action(Action::Focus), "an error block is not a tab stop");

        let text = fallback_text_element(&expected_id, &content, &theme).expect("fallback text");
        let (id, node) = node_of(&text);
        let text_id = format!("{expected_id}.text");
        assert_eq!(id, element_id(&text_id));
        assert_eq!(node.role(), Role::Label);
        // AccessKit names a `Label` node by its value (M0-07).
        assert_eq!(node.value(), Some("parse 12.4\nrender 8.1"));
        assert_eq!(node.author_id(), Some(text_id.as_str()));
    }

    #[test]
    fn a_block_without_fallback_text_has_no_text_node() {
        let content = error_content("console.chart", "");
        let id = error_block_id(BlockId::new());
        assert!(fallback_text_element(&id, &content, &BlockTheme::dark()).is_none());
    }
}
