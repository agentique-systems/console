//! Completion for the input editor (spec §3.3, §4.8).
//!
//! The input editor asks for completions of its text at the cursor, given as the text before
//! and after it ([`CompletionRequest`]): each side counts positions in its own units, so no
//! cursor index crosses a process boundary. A Full-level kernel answers with its shell's own
//! completion system, but only while it is idle (spec §4.8); Console adds completions from its
//! own history and from paths. Items of every source share one list, so each item says what it
//! replaces: bytes at the end of the text before the cursor and at the start of the text after
//! it ([`CompletionItem::apply`]).
//!
//! Item texts are shown in a list and inserted into the editor, so they carry no control
//! characters (spec §12.2); producers drop items that do and cut descriptions to one line
//! ([`sanitize_description`]).

use crate::limits::{
    MAX_CELL_TEXT_BYTES, MAX_COMPLETION_DESCRIPTION_BYTES, MAX_COMPLETION_ITEMS,
    MAX_COMPLETION_TEXT_BYTES, has_control_chars,
};

/// Why a completion request, item, or reply was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CompletionError {
    /// The text before and after the cursor together exceed [`MAX_CELL_TEXT_BYTES`], or contain
    /// NUL (which no shell can hold).
    #[error("the text to complete is too long or contains NUL")]
    BadRequest,
    /// An item's text or display text is longer than [`MAX_COMPLETION_TEXT_BYTES`], or its
    /// description longer than [`MAX_COMPLETION_DESCRIPTION_BYTES`].
    #[error("a completion item is too long")]
    TooLong,
    /// An item's text, display text, or description contains a control character, or its
    /// display text is empty.
    #[error("a completion item has control characters or an empty display text")]
    BadText,
    /// More than [`MAX_COMPLETION_ITEMS`] items.
    #[error("more than {MAX_COMPLETION_ITEMS} completion items")]
    TooMany,
    /// Items with a kernel that did not answer, or kernel items in a reply of Console's own.
    #[error("the items do not match the kernel's answer")]
    Inconsistent,
}

/// The input editor's text, split at the cursor (spec §3.3, §4.8; K-0 `complete`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompletionRequest {
    /// The text before the cursor.
    pub before: String,
    /// The text after the cursor.
    pub after: String,
}

impl CompletionRequest {
    /// Checks the bounds: together at most [`MAX_CELL_TEXT_BYTES`] (a command's bound), no NUL.
    pub fn validate(&self) -> Result<(), CompletionError> {
        let too_long = self.before.len() + self.after.len() > MAX_CELL_TEXT_BYTES;
        if too_long || self.before.contains('\0') || self.after.contains('\0') {
            return Err(CompletionError::BadRequest);
        }
        Ok(())
    }
}

/// What a completion is, for its icon in the list. Sources that cannot tell leave it unset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionKind {
    /// A command, function, alias, cmdlet, or executable.
    Command,
    /// The name of a parameter or option.
    Parameter,
    /// A value of an argument.
    Value,
    /// A file.
    File,
    /// A directory.
    Directory,
    /// A variable.
    Variable,
    /// A property or method of an object.
    Member,
    /// A type name.
    Type,
    /// A keyword of the shell's language.
    Keyword,
    /// A whole earlier command line (history).
    CommandLine,
}

/// Where a completion came from (spec §3.3, §4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompletionSource {
    /// The kernel's own completion system (PowerShell `TabExpansion2`, bash programmable
    /// completion, …).
    Kernel,
    /// Console's history of submitted commands.
    History,
    /// Console's own completion of paths.
    Path,
}

/// One completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// The text inserted in place of the replaced bytes; the cursor goes after it.
    pub text: String,
    /// How many bytes at the end of [`CompletionRequest::before`] it replaces.
    pub replace_before: u32,
    /// How many bytes at the start of [`CompletionRequest::after`] it replaces.
    pub replace_after: u32,
    /// What the list shows; `None` shows [`CompletionItem::text`].
    pub display: Option<String>,
    /// More about the item (a command's synopsis, a parameter's type), one line.
    pub description: Option<String>,
    /// What it is, when the source says.
    pub kind: Option<CompletionKind>,
    /// Who suggested it.
    pub source: CompletionSource,
}

impl CompletionItem {
    /// Checks the bounds of [`crate::limits`] and that no text has a control character.
    pub fn validate(&self) -> Result<(), CompletionError> {
        let display = self.display.as_deref().unwrap_or_default();
        let description = self.description.as_deref().unwrap_or_default();
        if self.text.len() > MAX_COMPLETION_TEXT_BYTES
            || display.len() > MAX_COMPLETION_TEXT_BYTES
            || description.len() > MAX_COMPLETION_DESCRIPTION_BYTES
        {
            return Err(CompletionError::TooLong);
        }
        if [&self.text[..], display, description].into_iter().any(has_control_chars)
            || self.display.as_deref() == Some("")
        {
            return Err(CompletionError::BadText);
        }
        Ok(())
    }

    /// The editor's text and cursor (a byte offset) after accepting this item for `request`;
    /// `None` when the item does not fit the request: it replaces more bytes than there are, or
    /// would split a character. A client applies an item only to the text it asked about.
    #[must_use]
    pub fn apply(&self, request: &CompletionRequest) -> Option<(String, usize)> {
        let keep_before = request.before.len().checked_sub(self.replace_before as usize)?;
        let keep_after = self.replace_after as usize;
        let head = request.before.get(..keep_before)?;
        let tail = request.after.get(keep_after..)?;
        let cursor = head.len() + self.text.len();
        Some((format!("{head}{}{tail}", self.text), cursor))
    }
}

/// Whether the kernel's completion system contributed to a reply (spec §4.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KernelCompletion {
    /// The kernel answered within the deadline.
    Answered,
    /// The kernel was busy: a run in progress (it never runs completion code then, spec §4.8),
    /// or an earlier completion it has not answered yet. Nothing was asked of it.
    Busy,
    /// The kernel did not answer within the deadline; its late answer is discarded.
    TimedOut,
    /// The kernel cannot complete: Prompt or Raw level, a kernel without completion, a session
    /// host that does not speak host protocol 1.1, or no live kernel.
    Unavailable,
}

/// The answer to a completion request: items in the order to show them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completions {
    /// The items: the kernel's in the shell's order, then Console's own.
    pub items: Vec<CompletionItem>,
    /// Items were left out: the list was longer than [`MAX_COMPLETION_ITEMS`] or than one frame
    /// holds. Typing more narrows it.
    pub truncated: bool,
    /// Whether the kernel contributed.
    pub kernel: KernelCompletion,
}

impl Completions {
    /// Checks every item, the item bound, and that kernel items appear only when the kernel
    /// answered.
    pub fn validate(&self) -> Result<(), CompletionError> {
        if self.items.len() > MAX_COMPLETION_ITEMS {
            return Err(CompletionError::TooMany);
        }
        for item in &self.items {
            item.validate()?;
            if item.source == CompletionSource::Kernel && self.kernel != KernelCompletion::Answered
            {
                return Err(CompletionError::Inconsistent);
            }
        }
        Ok(())
    }
}

/// A description as a producer sends it: every control character (a shell's tooltips have
/// line breaks and tabs) becomes a space, and the text is cut at a character boundary to
/// [`MAX_COMPLETION_DESCRIPTION_BYTES`].
#[must_use]
pub fn sanitize_description(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars().map(|c| if c.is_control() { ' ' } else { c }) {
        if out.len() + c.len_utf8() > MAX_COMPLETION_DESCRIPTION_BYTES {
            break;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str, replace_before: u32, replace_after: u32) -> CompletionItem {
        CompletionItem {
            text: text.into(),
            replace_before,
            replace_after,
            display: None,
            description: None,
            kind: Some(CompletionKind::Command),
            source: CompletionSource::Kernel,
        }
    }

    fn request(before: &str, after: &str) -> CompletionRequest {
        CompletionRequest { before: before.into(), after: after.into() }
    }

    #[test]
    fn an_item_replaces_bytes_around_the_cursor() {
        // K-0 `completions`: the kernel's items replace the end of the text before the cursor.
        let r = request("Get-Chi", " -Path .");
        let kernel = item("Get-ChildItem", 7, 0);
        assert_eq!(kernel.apply(&r), Some(("Get-ChildItem -Path .".into(), 13)));
        assert_eq!(item("Item", 3, 0).apply(&r), Some(("Get-Item -Path .".into(), 8)));
        // A history item replaces the whole line.
        let whole = item("git status --short", 7, 8);
        assert_eq!(whole.apply(&r), Some(("git status --short".into(), 18)));
        // More bytes than there are, or a split character, does not fit.
        assert_eq!(item("x", 8, 0).apply(&r), None);
        assert_eq!(item("x", 0, 9).apply(&r), None);
        let accented = request("caf\u{e9}", "");
        assert_eq!(item("x", 1, 0).apply(&accented), None, "inside é");
        assert_eq!(item("cafe", 5, 0).apply(&accented), Some(("cafe".into(), 4)));
    }

    #[test]
    fn items_are_bounded_and_free_of_controls() {
        assert_eq!(item("ls", 0, 0).validate(), Ok(()));
        let long = item(&"x".repeat(MAX_COMPLETION_TEXT_BYTES + 1), 0, 0);
        assert_eq!(long.validate(), Err(CompletionError::TooLong));
        let described = CompletionItem {
            description: Some("d".repeat(MAX_COMPLETION_DESCRIPTION_BYTES + 1)),
            ..item("ls", 0, 0)
        };
        assert_eq!(described.validate(), Err(CompletionError::TooLong));
        for bad in [
            item("a\nb", 0, 0),
            CompletionItem { display: Some("a\u{1b}[2J".into()), ..item("a", 0, 0) },
            CompletionItem { description: Some("tab\there".into()), ..item("a", 0, 0) },
            CompletionItem { display: Some(String::new()), ..item("a", 0, 0) },
        ] {
            assert_eq!(bad.validate(), Err(CompletionError::BadText), "{bad:?}");
        }
    }

    #[test]
    fn descriptions_are_made_one_bounded_line() {
        assert_eq!(
            sanitize_description("Get-ChildItem\r\n  [-Path]\t<string>"),
            "Get-ChildItem    [-Path] <string>"
        );
        let long = "é".repeat(MAX_COMPLETION_DESCRIPTION_BYTES);
        let cut = sanitize_description(&long);
        assert!(
            cut.len() <= MAX_COMPLETION_DESCRIPTION_BYTES
                && cut.len() > MAX_COMPLETION_DESCRIPTION_BYTES - 2
        );
        let described = CompletionItem { description: Some(cut), ..item("a", 0, 0) };
        assert_eq!(described.validate(), Ok(()));
    }

    #[test]
    fn requests_and_replies_are_bounded() {
        assert_eq!(request("git ch", "").validate(), Ok(()));
        let half = "x".repeat(MAX_CELL_TEXT_BYTES / 2 + 1);
        assert_eq!(request(&half, &half).validate(), Err(CompletionError::BadRequest));
        assert_eq!(request("a\0", "").validate(), Err(CompletionError::BadRequest));

        let reply =
            |items: Vec<CompletionItem>, kernel| Completions { items, truncated: false, kernel };
        assert_eq!(reply(vec![item("a", 0, 0)], KernelCompletion::Answered).validate(), Ok(()));
        let many = vec![item("a", 0, 0); MAX_COMPLETION_ITEMS + 1];
        assert_eq!(
            reply(many, KernelCompletion::Answered).validate(),
            Err(CompletionError::TooMany)
        );
        // A kernel that did not answer contributed nothing; Console's own items remain.
        assert_eq!(
            reply(vec![item("a", 0, 0)], KernelCompletion::Busy).validate(),
            Err(CompletionError::Inconsistent)
        );
        let history = CompletionItem { source: CompletionSource::History, ..item("ls", 2, 0) };
        assert_eq!(reply(vec![history], KernelCompletion::TimedOut).validate(), Ok(()));
    }
}
