//! The error block for content this build cannot render (spec §8.2, §5.2 `Error`).
//!
//! "Unknown kinds or versions render as an `Error` block with the fallback text; they never
//! crash the client." The block shows the kind id and the fallback text and nothing else: no
//! payload, no action, no guess at what the content might have been. Both strings come from
//! a producer and are untrusted (spec §13.2).

use console_domain::BlockId;
use gpui::{Div, Role, Stateful, div, prelude::*};

use super::header::{element_id, untrusted_text};
use super::status::StatusIcon;
use super::text::{DisplayCommand, MAX_LABEL_BYTES, bound_bytes, display_body, single_line};
use super::theme::BlockTheme;

/// Columns of a kind id an error block shows.
pub const ERROR_KIND_MAX_COLS: usize = 80;
/// Lines of fallback text an error block shows before it counts the rest. A CROP message may
/// carry up to 1 MB (spec §8.2); the block list is not the place to read it.
pub const ERROR_TEXT_MAX_LINES: usize = 20;
/// Columns of a line of fallback text an error block shows before it cuts the line.
pub const ERROR_TEXT_MAX_COLS: usize = 200;
/// Bytes of the fallback text that assistive technology is given. The shown lines are bounded
/// one by one ([`MAX_LINE_BYTES`](super::MAX_LINE_BYTES)); this bounds their sum, which goes
/// into the accessibility tree as one value.
pub const ERROR_SPOKEN_MAX_BYTES: usize = 16 * 1024;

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
    /// the lines that are not shown; at most [`ERROR_SPOKEN_MAX_BYTES`]. `None` when there is
    /// no fallback text.
    pub spoken_text: Option<String>,
}

/// Decides what the error block for an unknown `kind_id` shows (spec §8.2).
///
/// The kind id is one bounded line and the fallback text is bounded in lines, columns and
/// bytes; hidden characters in either are made visible, and no more of either is read than
/// is shown. The fallback text is the block's body ([`display_body`]): a joiner inside a
/// character (`👩‍💻`) is drawn as itself there. An empty kind id or fallback text is shown
/// as nothing.
///
/// The work is bounded but not free. A caller that renders often computes the content once
/// per block revision and draws it with [`error_block_from`].
#[must_use]
pub fn error_content(kind_id: &str, fallback_text: &str) -> ErrorContent {
    let kind = single_line(kind_id, ERROR_KIND_MAX_COLS);
    let (title, label) = if kind.is_empty() {
        (ERROR_TITLE.to_owned(), ERROR_TITLE.to_owned())
    } else {
        (format!("{ERROR_TITLE} · {kind}"), format!("{ERROR_TITLE}, kind {kind}"))
    };
    let label = bound_bytes(label, MAX_LABEL_BYTES);

    let text = display_body(fallback_text, ERROR_TEXT_MAX_LINES, ERROR_TEXT_MAX_COLS);
    let spoken_text = (!text.is_empty()).then(|| {
        let mut lines = text.lines.clone();
        lines.extend(text.hidden_lines_note());
        bound_bytes(lines.join("\n"), ERROR_SPOKEN_MAX_BYTES)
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
) -> impl IntoElement + use<> {
    error_element(block, &error_content(kind_id, fallback_text), theme)
}

/// [`error_block`] for content the caller already has: nothing of the kind id or the fallback
/// text is read again (spec §7.2: "caches by block revision"). The element owns what it draws
/// and borrows neither argument.
pub fn error_block_from(
    block: BlockId,
    content: &ErrorContent,
    theme: &BlockTheme,
) -> impl IntoElement + use<> {
    error_element(block, content, theme)
}

fn error_element(block: BlockId, content: &ErrorContent, theme: &BlockTheme) -> Stateful<Div> {
    let id = error_block_id(block);
    let title = div()
        .flex()
        .gap_1()
        .text_color(theme.error_text)
        .child(div().flex_none().child(StatusIcon::Failed.glyph()))
        .child(untrusted_text(content.title.clone()).min_w_0());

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
        // Nothing an error block draws leaves the block.
        .overflow_hidden()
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
            .overflow_hidden()
            .flex()
            .flex_col()
            .text_color(theme.text)
            .children(content.text.lines.iter().map(|line| {
                let text = if line.is_empty() { " " } else { line.as_str() };
                untrusted_text(text.to_owned())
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
                    unread_rest: false,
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
        let text = format!("{}\n", "t".repeat(1000)).repeat(50);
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
        assert_eq!(content.text.hidden_lines, 30);
        for line in &content.text.lines {
            assert_eq!(line.chars().count(), ERROR_TEXT_MAX_COLS);
        }
        let spoken = content.spoken_text.expect("fallback text");
        assert!(spoken.ends_with("\n… 30 more lines"), "the cut is announced");
        assert!(spoken.len() < ERROR_TEXT_MAX_LINES * (ERROR_TEXT_MAX_COLS + 4) + 32);

        // Hidden characters in the fallback text are made visible as well.
        let content = error_content("console.table", "a\u{200B}b\tc");
        assert_eq!(content.text.lines, ["a⟨U+200B⟩b  c"]);
    }

    /// Blocker 1 of the review: a megabyte of fallback text (the limit of spec §8.2), in the
    /// shapes that defeat a bound in columns alone. Every string the block draws or announces
    /// is bounded in bytes.
    #[test]
    fn a_megabyte_of_fallback_text_is_bounded_in_bytes() {
        use super::super::text::{MAX_CLUSTER_CODE_POINTS, MAX_LINE_BYTES};

        const MEGABYTE: usize = 1 << 20;
        let zalgo = format!("z{}", "\u{301}".repeat(MEGABYTE / 2));
        let one_line = "x".repeat(MEGABYTE);
        let heavy_line = format!("e{}", "\u{301}".repeat(7)).repeat(MEGABYTE / 15);
        let zalgo_lines = format!("z{}\n", "\u{301}".repeat(5_000)).repeat(105);
        let short_lines = "row\n".repeat(MEGABYTE / 4);
        let joiners = "\u{200D}".repeat(MEGABYTE / 3);

        for text in [&zalgo, &one_line, &heavy_line, &zalgo_lines, &short_lines, &joiners] {
            assert!(text.len() >= MEGABYTE - 16, "{} bytes", text.len());
            // The kind id is as hostile as the text.
            let content = error_content(text, text);

            assert!(content.title.len() <= MAX_LINE_BYTES + 32, "title: {}", content.title.len());
            assert!(content.label.len() <= MAX_LABEL_BYTES, "label: {}", content.label.len());
            assert!(content.text.lines.len() <= ERROR_TEXT_MAX_LINES);
            for line in &content.text.lines {
                assert!(line.len() <= MAX_LINE_BYTES, "line: {} bytes", line.len());
                let marks = line.chars().filter(|c| *c == '\u{301}').count();
                let bases = line.chars().filter(|c| matches!(*c, 'z' | 'e')).count();
                assert!(
                    marks <= bases * (MAX_CLUSTER_CODE_POINTS - 1),
                    "{marks} marks on {bases} characters"
                );
            }
            let spoken = content.spoken_text.expect("fallback text");
            assert!(spoken.len() <= ERROR_SPOKEN_MAX_BYTES, "spoken: {} bytes", spoken.len());
            assert!(content.text.is_truncated(), "the cut is shown");
        }

        // The sum of the lines is bounded even when every line is as large as a line may be.
        let fat = format!("{}\n", format!("e{}", "\u{301}".repeat(7)).repeat(200)).repeat(20);
        let content = error_content("console.chart", &fat);
        let shown: usize = content.text.lines.iter().map(String::len).sum();
        assert!(shown > ERROR_SPOKEN_MAX_BYTES, "the shown lines are {shown} bytes");
        let spoken = content.spoken_text.expect("fallback text");
        assert!(spoken.len() <= ERROR_SPOKEN_MAX_BYTES);
        assert!(spoken.ends_with('…'));
    }

    #[test]
    fn an_error_block_clips_what_it_draws() {
        use gpui::Overflow;

        let content = error_content("console.chart", "z\u{301}\u{301}\u{301}");
        let id = error_block_id(BlockId::new());
        let mut block = error_element(BlockId::new(), &content, &BlockTheme::dark());
        assert_eq!(block.style().overflow.x, Some(Overflow::Hidden));
        assert_eq!(block.style().overflow.y, Some(Overflow::Hidden));
        let mut text =
            fallback_text_element(&id, &content, &BlockTheme::dark()).expect("fallback text");
        assert_eq!(text.style().overflow.y, Some(Overflow::Hidden));
    }

    #[test]
    fn prebuilt_content_gives_the_same_block() {
        // `error_block` is `error_block_from` with fresh content; both name the same node.
        let block = BlockId::new();
        let content = error_content("console.chart", "parse 12.4");
        let (id, node) = node_of(&error_element(block, &content, &BlockTheme::dark()));
        assert_eq!(id, element_id(&error_block_id(block)));
        assert_eq!(node.label(), Some(content.label.as_str()));
        let _element = error_block_from(block, &content, &BlockTheme::dark());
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
