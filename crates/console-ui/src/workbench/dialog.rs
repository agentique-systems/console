//! The window's dialogs (spec §3.10 "Confirmation", §8.3 "Modal dialogs and overlays"): what
//! each asks, and the element that asks it.
//!
//! A [`Dialog`] is GPUI-free: its title, its text, the kernels it lists (each with *Keep
//! running*, the default, or *End*), the kernels it lists as unaffected, an optional name field,
//! and its buttons. The keyboard moves a cursor over the choices and buttons ([`Dialog::next`],
//! [`Dialog::choose`]); the window carries out the answer.
//!
//! Every dialog is in-window and modal: it covers the window, takes the keyboard focus, and
//! gives it back when it closes. Its element ids are stable for assistive technology and tests
//! ([`dialog_id`]).

use console_domain::ids::{KernelSessionId, PaneId, ProfileId, SurfaceId, ViewId, WorkspaceId};
use console_domain::kernel::Profile;
use console_domain::workspace::Edge;
use gpui::{
    AnyElement, App, Entity, FocusHandle, FontWeight, IntoElement, Role, SharedString, Window, div,
    prelude::*, px, rgb,
};

use super::model::{Impact, KernelRow};
use crate::daemon::display_line;
use crate::editor::InputEditor;
use crate::notebook::PaneAction;

/// Stable ids of a dialog's elements: GPUI element id, accessibility id, and debug selector.
pub mod dialog_id {
    /// The dialog.
    pub const DIALOG: &str = "console.dialog";
    /// Its title.
    pub const TITLE: &str = "console.dialog.title";
    /// The list of kernels that are not affected.
    pub const UNAFFECTED: &str = "console.dialog.unaffected";
    /// The name field.
    pub const NAME: &str = "console.dialog.name";
    /// The button that carries the dialog out.
    pub const CONFIRM: &str = "console.dialog.confirm";
    /// The button that closes it without doing anything.
    pub const CANCEL: &str = "console.dialog.cancel";
    /// The clipboard question's *Allow once for this kernel session*.
    pub const CLIPBOARD_ALLOW: &str = "console.dialog.clipboard.allow";
    /// The clipboard question's *Deny* (the default button; Escape answers it too).
    pub const CLIPBOARD_DENY: &str = "console.dialog.clipboard.deny";
}

/// Characters of a clipboard write's text its question shows *(tunable)*.
pub const CLIPBOARD_PREVIEW_CHARS: usize = 200;

/// The id of a dialog's paragraph `index` (from 0).
#[must_use]
pub fn body_id(index: usize) -> String {
    format!("console.dialog.body.{index}")
}

/// The id of a kernel's row in a dialog.
#[must_use]
pub fn kernel_row_id(kernel: KernelSessionId) -> String {
    format!("console.dialog.kernel.{kernel}")
}

/// The id of a kernel row's choice: *Keep running* (`end == false`) or *End*.
#[must_use]
pub fn kernel_choice_id(kernel: KernelSessionId, end: bool) -> String {
    format!("{}.{}", kernel_row_id(kernel), if end { "end" } else { "keep" })
}

/// The id of a profile's button in the "New notebook" dialog.
#[must_use]
pub fn profile_button_id(profile: ProfileId) -> String {
    format!("console.dialog.profile.{profile}")
}

/// The id of an action's button in a notebook's menu.
#[must_use]
pub fn action_button_id(action: PaneAction) -> String {
    format!("console.dialog.action.{}", action.slug())
}

/// The id of a view's button in the "Show in another view" dialog.
#[must_use]
pub fn view_button_id(view: ViewId) -> String {
    format!("console.dialog.view.{view}")
}

/// What a dialog is for: what the window does with its answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Close a view (spec §3.10).
    CloseView(ViewId),
    /// Delete a workspace (spec §3.10).
    DeleteWorkspace(WorkspaceId),
    /// Delete a surface (spec §3.10, always confirmed).
    DeleteSurface(SurfaceId),
    /// End a kernel while a run is in progress (spec §3.10).
    EndKernel(KernelSessionId),
    /// Restart a surface's kernel while a run is in progress (spec §3.10).
    RestartKernel(SurfaceId),
    /// Choose the profile of a new notebook in a view, placed at `edge` of the focused pane.
    NewNotebook {
        /// The view.
        view: ViewId,
        /// Where the new pane goes.
        edge: Edge,
    },
    /// Name a new workspace.
    CreateWorkspace,
    /// Name a new view of a workspace.
    CreateView(WorkspaceId),
    /// Rename a workspace.
    RenameWorkspace(WorkspaceId),
    /// Rename a view.
    RenameView(ViewId),
    /// The menu of a notebook's pane.
    PaneMenu(PaneId),
    /// Show the notebook of `pane` of `view` in another view.
    ShowInView {
        /// The view the pane is in.
        view: ViewId,
        /// The pane.
        pane: PaneId,
    },
    /// May a program of this kernel session write the clipboard (spec §12.2)? *Confirm*
    /// allows it for the kernel session; *Cancel*, the default, denies it.
    Clipboard(KernelSessionId),
}

/// What a button answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Carry the dialog out.
    Confirm,
    /// Close it; nothing happens.
    Cancel,
    /// A new notebook from this profile.
    Profile(ProfileId),
    /// This action of a notebook's menu.
    Pane(PaneAction),
    /// This view.
    View(ViewId),
}

/// A button of a dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Button {
    /// Its element id.
    pub id: String,
    /// Its text and accessible name.
    pub label: String,
    /// What it answers.
    pub answer: Answer,
}

/// A kernel the user chooses for: keep it running (the default) or end it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    /// The kernel.
    pub row: KernelRow,
    /// The user chose *End*.
    pub end: bool,
}

/// What the keyboard cursor of a dialog is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// A kernel's choice: *Keep running* (`false`) or *End* (`true`).
    Choice(usize, bool),
    /// A button.
    Button(usize),
}

/// One dialog; see the module documentation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dialog {
    /// What it is for.
    pub purpose: Purpose,
    /// Its title.
    pub title: String,
    /// Its text, a paragraph per entry.
    pub body: Vec<String>,
    /// The kernels the user chooses for.
    pub choices: Vec<Choice>,
    /// The kernels listed as unaffected (shown in another view, never ended by the action).
    pub unaffected: Vec<String>,
    /// The name field's initial text, when the dialog asks for a name.
    pub name: Option<String>,
    /// The buttons; the first is the default.
    pub buttons: Vec<Button>,
    /// The control the keyboard is on.
    pub cursor: usize,
}

fn button(id: &str, label: &str, answer: Answer) -> Button {
    Button { id: id.to_owned(), label: label.to_owned(), answer }
}

fn cancel() -> Button {
    button(dialog_id::CANCEL, "Cancel", Answer::Cancel)
}

impl Dialog {
    fn new(purpose: Purpose, title: String, body: Vec<String>, buttons: Vec<Button>) -> Self {
        let mut dialog = Self {
            purpose,
            title,
            body,
            choices: Vec::new(),
            unaffected: Vec::new(),
            name: None,
            buttons,
            cursor: 0,
        };
        dialog.cursor = dialog.default_control();
        dialog
    }

    /// The dialog for closing view `name` (spec §3.10 "Close view", Scenario L), or `None` when
    /// no kernel would be detached: then the view closes without asking.
    #[must_use]
    pub fn close_view(view: ViewId, name: &str, impact: Impact) -> Option<Self> {
        if impact.exclusive.is_empty() {
            return None;
        }
        let name = display_line(name, 60);
        let body = vec![format!(
            "These kernels are shown only in \u{201c}{name}\u{201d}. Closing the view leaves them \
             running, detached, unless you choose to end them."
        )];
        let buttons = vec![button(dialog_id::CONFIRM, "Close view", Answer::Confirm), cancel()];
        let mut dialog = Self::new(
            Purpose::CloseView(view),
            format!("Close view \u{201c}{name}\u{201d}?"),
            body,
            buttons,
        );
        dialog.with_impact(impact);
        Some(dialog)
    }

    /// The dialog for deleting workspace `name` with its views (spec §3.10 "Delete workspace"):
    /// always asked, with the kernels it would detach, aggregated over its views.
    #[must_use]
    pub fn delete_workspace(workspace: WorkspaceId, name: &str, impact: Impact) -> Self {
        let name = display_line(name, 60);
        let mut body = vec![format!(
            "The workspace \u{201c}{name}\u{201d} and its views are removed. No notebook is deleted."
        )];
        if !impact.exclusive.is_empty() {
            body.push(
                "These kernels are shown only in its views. They keep running, detached, unless \
                 you choose to end them."
                    .to_owned(),
            );
        }
        let buttons =
            vec![button(dialog_id::CONFIRM, "Delete workspace", Answer::Confirm), cancel()];
        let mut dialog = Self::new(
            Purpose::DeleteWorkspace(workspace),
            format!("Delete workspace \u{201c}{name}\u{201d}?"),
            body,
            buttons,
        );
        dialog.with_impact(impact);
        dialog
    }

    fn with_impact(&mut self, impact: Impact) {
        self.choices = impact.exclusive.into_iter().map(|row| Choice { row, end: false }).collect();
        self.unaffected = impact.shared.into_iter().map(|row| row.label).collect();
        self.cursor = self.default_control();
    }

    /// The dialog for deleting notebook `title` (spec §3.10 "Delete surface": always asked; its
    /// live kernel is ended in the same action).
    #[must_use]
    pub fn delete_surface(surface: SurfaceId, title: &str, live: Option<&KernelRow>) -> Self {
        let title = display_line(title, 60);
        let mut body = vec![format!(
            "The notebook \u{201c}{title}\u{201d} is deleted with its cells, their output, and \
             its history. This cannot be undone."
        )];
        if let Some(live) = live {
            body.push(format!("Its kernel ({}) is running and is ended.", live.label));
        }
        let buttons =
            vec![button(dialog_id::CONFIRM, "Delete notebook", Answer::Confirm), cancel()];
        Self::new(
            Purpose::DeleteSurface(surface),
            format!("Delete notebook \u{201c}{title}\u{201d}?"),
            body,
            buttons,
        )
    }

    /// The dialog for ending a kernel while a run is in progress (spec §3.10 "End kernel").
    #[must_use]
    pub fn end_kernel(row: &KernelRow) -> Self {
        let body = vec![format!(
            "A command is running in {}. Ending the kernel interrupts it; the notebook and its \
             history are kept.",
            row.label
        )];
        let buttons = vec![button(dialog_id::CONFIRM, "End kernel", Answer::Confirm), cancel()];
        Self::new(Purpose::EndKernel(row.kernel), "End the kernel?".to_owned(), body, buttons)
    }

    /// The dialog for restarting a kernel while a run is in progress (spec §3.10 "Restart
    /// kernel").
    #[must_use]
    pub fn restart_kernel(row: &KernelRow) -> Self {
        let body = vec![format!(
            "A command is running in {}. Restarting ends it and starts a new kernel; earlier \
             cells and runs are kept.",
            row.label
        )];
        let buttons = vec![button(dialog_id::CONFIRM, "Restart kernel", Answer::Confirm), cancel()];
        Self::new(
            Purpose::RestartKernel(row.surface),
            "Restart the kernel?".to_owned(),
            body,
            buttons,
        )
    }

    /// The "New notebook" dialog: a button per profile (spec §3.1, §10.6).
    #[must_use]
    pub fn new_notebook(view: ViewId, edge: Edge, profiles: &[Profile]) -> Self {
        let mut buttons: Vec<Button> = profiles
            .iter()
            .map(|profile| Button {
                id: profile_button_id(profile.id),
                label: display_line(&profile.name, 60),
                answer: Answer::Profile(profile.id),
            })
            .collect();
        let body = if buttons.is_empty() {
            vec!["The daemon lists no profile to start a notebook from.".to_owned()]
        } else {
            vec!["Choose the shell of the new notebook.".to_owned()]
        };
        buttons.push(cancel());
        Self::new(Purpose::NewNotebook { view, edge }, "New notebook".to_owned(), body, buttons)
    }

    /// The menu of the notebook `title` in `pane`: a button per action.
    #[must_use]
    pub fn pane_menu(pane: PaneId, title: &str, actions: &[PaneAction]) -> Self {
        let mut buttons: Vec<Button> = actions
            .iter()
            .map(|action| Button {
                id: action_button_id(*action),
                label: action.label(false).to_owned(),
                answer: Answer::Pane(*action),
            })
            .collect();
        buttons.push(cancel());
        let title = display_line(title, 60);
        Self::new(
            Purpose::PaneMenu(pane),
            format!("Notebook \u{201c}{title}\u{201d}"),
            Vec::new(),
            buttons,
        )
    }

    /// The views the notebook of `pane` can also be shown in: a button per view, by name.
    #[must_use]
    pub fn show_in_view(view: ViewId, pane: PaneId, targets: &[(ViewId, String)]) -> Self {
        let mut buttons: Vec<Button> = targets
            .iter()
            .map(|(target, name)| Button {
                id: view_button_id(*target),
                label: display_line(name, 60),
                answer: Answer::View(*target),
            })
            .collect();
        buttons.push(cancel());
        let body = vec![
            "The notebook is shown in the chosen view as well; its kernel keeps running. Close \
             its pane here to move it."
                .to_owned(),
        ];
        Self::new(
            Purpose::ShowInView { view, pane },
            "Show in another view".to_owned(),
            body,
            buttons,
        )
    }

    /// The question about a program's clipboard write (spec §12.2: asked once per kernel
    /// session): what asks (`program`, the run's command or the kernel's program) in which
    /// notebook, the first [`CLIPBOARD_PREVIEW_CHARS`] characters of the text as plain text, and
    /// *Deny* (the default: Enter and Escape answer it) or *Allow once for this kernel session*.
    #[must_use]
    pub fn clipboard(kernel: KernelSessionId, program: &str, notebook: &str, text: &str) -> Self {
        let program = display_line(program, 80);
        let notebook = display_line(notebook, 60);
        let body = vec![
            format!(
                "\u{201c}{program}\u{201d} in \u{201c}{notebook}\u{201d} asks to copy this text to \
                 the clipboard:"
            ),
            clipboard_preview(text),
            "The answer holds until the kernel ends; a new kernel asks again.".to_owned(),
        ];
        let buttons = vec![
            button(dialog_id::CLIPBOARD_DENY, "Deny", Answer::Cancel),
            button(
                dialog_id::CLIPBOARD_ALLOW,
                "Allow once for this kernel session",
                Answer::Confirm,
            ),
        ];
        Self::new(Purpose::Clipboard(kernel), "Copy to the clipboard?".to_owned(), body, buttons)
    }

    /// A dialog that asks for a name, starting with `initial`.
    #[must_use]
    pub fn name_prompt(purpose: Purpose, title: &str, initial: &str, confirm: &str) -> Self {
        let buttons = vec![button(dialog_id::CONFIRM, confirm, Answer::Confirm), cancel()];
        let mut dialog = Self::new(purpose, title.to_owned(), Vec::new(), buttons);
        dialog.name = Some(initial.to_owned());
        dialog
    }

    /// Every control in keyboard order: each kernel's two choices, then the buttons.
    #[must_use]
    pub fn controls(&self) -> Vec<Control> {
        let mut controls = Vec::new();
        for index in 0..self.choices.len() {
            controls.push(Control::Choice(index, false));
            controls.push(Control::Choice(index, true));
        }
        controls.extend((0..self.buttons.len()).map(Control::Button));
        controls
    }

    /// The control the cursor starts on: the default button.
    fn default_control(&self) -> usize {
        self.choices.len() * 2
    }

    /// The control the keyboard is on.
    #[must_use]
    pub fn cursor_control(&self) -> Option<Control> {
        self.controls().get(self.cursor).copied()
    }

    /// Moves the cursor to the next (or previous) control, wrapping around.
    pub fn next(&mut self, forward: bool) {
        let count = self.controls().len();
        if count == 0 {
            return;
        }
        self.cursor =
            if forward { (self.cursor + 1) % count } else { (self.cursor + count - 1) % count };
    }

    /// Activates the control under the cursor: a choice is taken, a button answers.
    pub fn choose(&mut self) -> Option<Answer> {
        match self.cursor_control()? {
            Control::Choice(index, end) => {
                self.set_choice(index, end);
                None
            }
            Control::Button(index) => self.buttons.get(index).map(|button| button.answer),
        }
    }

    /// Enter: the button under the cursor, else the default button.
    #[must_use]
    pub fn enter(&self) -> Option<Answer> {
        match self.cursor_control() {
            Some(Control::Button(index)) => self.buttons.get(index).map(|button| button.answer),
            _ => self.buttons.first().map(|button| button.answer),
        }
    }

    /// Chooses *End* (`true`) or *Keep running* for the kernel of row `index`.
    pub fn set_choice(&mut self, index: usize, end: bool) {
        if let Some(choice) = self.choices.get_mut(index) {
            choice.end = end;
        }
        if let Some(at) = self.controls().iter().position(|c| *c == Control::Choice(index, end)) {
            self.cursor = at;
        }
    }

    /// The kernels the user chose to end.
    #[must_use]
    pub fn ended(&self) -> Vec<KernelSessionId> {
        self.choices.iter().filter(|choice| choice.end).map(|choice| choice.row.kernel).collect()
    }
}

/// The text of a clipboard write as its question shows it: its first
/// [`CLIPBOARD_PREVIEW_CHARS`] characters on one line, line breaks as `⏎`, tabs as spaces,
/// other control and invisible characters as marks ([`display_line`]), `…` when there is more;
/// plain, never interpreted.
fn clipboard_preview(text: &str) -> String {
    if text.is_empty() {
        return "(nothing: the clipboard is emptied)".to_owned();
    }
    let mut shown: String = text
        .chars()
        .filter(|c| *c != '\r')
        .take(CLIPBOARD_PREVIEW_CHARS)
        .map(|c| if c == '\n' { '⏎' } else { c })
        .collect();
    if text.chars().filter(|c| *c != '\r').nth(CLIPBOARD_PREVIEW_CHARS).is_some() {
        shown.push('…');
    }
    format!("\u{201c}{}\u{201d}", display_line(&shown, 2 * CLIPBOARD_PREVIEW_CHARS))
}

/// What the user did in a dialog's element.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DialogInput {
    /// A button.
    Answer(Answer),
    /// A kernel's choice.
    Choice(usize, bool),
}

/// Colours of the dialog (the shell's palette).
mod color {
    pub const SCRIM: u32 = 0x11111b;
    pub const PANEL: u32 = 0x1e1e2e;
    pub const BORDER: u32 = 0x585b70;
    pub const TEXT: u32 = 0xcdd6f4;
    pub const MUTED: u32 = 0xa6adc8;
    pub const CURSOR: u32 = 0x89b4fa;
    pub const CHOSEN: u32 = 0x313244;
}

/// A dialog's element: modal over the whole window, focused on `focus` (whose key context is
/// `Dialog`), with the name field `editor` when the dialog asks for a name. `on_input` is
/// called with what the user clicks.
pub fn dialog_element(
    dialog: &Dialog,
    editor: Option<&Entity<InputEditor>>,
    focus: &FocusHandle,
    on_input: impl Fn(DialogInput, &mut Window, &mut App) + Clone + 'static,
) -> AnyElement {
    let controls = dialog.controls();
    let cursor = controls.get(dialog.cursor).copied();
    let mut panel = div()
        .id(dialog_id::DIALOG)
        .accessibility_id(dialog_id::DIALOG)
        .debug_selector(|| dialog_id::DIALOG.to_owned())
        .role(Role::Dialog)
        .aria_label(dialog.title.clone())
        .track_focus(focus)
        .key_context("Dialog")
        .w(px(520.))
        .max_w_full()
        .flex()
        .flex_col()
        .gap_2()
        .p_4()
        .bg(rgb(color::PANEL))
        .border_1()
        .border_color(rgb(color::BORDER))
        .rounded_md()
        .text_color(rgb(color::TEXT))
        .child(
            div()
                .id(dialog_id::TITLE)
                .accessibility_id(dialog_id::TITLE)
                .role(Role::Heading)
                .aria_level(2)
                .aria_label(dialog.title.clone())
                .font_weight(FontWeight::BOLD)
                .child(dialog.title.clone()),
        )
        .children(dialog.body.iter().enumerate().map(|(index, text)| {
            let id = body_id(index);
            div()
                .id(SharedString::from(id.clone()))
                .accessibility_id(id.clone())
                .debug_selector(move || id)
                .role(Role::Label)
                .aria_value(text.clone())
                .child(text.clone())
        }));
    for (index, choice) in dialog.choices.iter().enumerate() {
        let kernel = choice.row.kernel;
        let row_id = kernel_row_id(kernel);
        let option = |end: bool, label: &'static str| {
            let id = kernel_choice_id(kernel, end);
            let chosen = choice.end == end;
            let on_input = on_input.clone();
            let mut option = div()
                .id(SharedString::from(id.clone()))
                .accessibility_id(id.clone())
                .debug_selector(move || id)
                .role(Role::RadioButton)
                .aria_label(label)
                .aria_selected(chosen)
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(rgb(if cursor == Some(Control::Choice(index, end)) {
                    color::CURSOR
                } else {
                    color::BORDER
                }))
                .on_click(move |_, window, cx| {
                    on_input(DialogInput::Choice(index, end), window, cx)
                })
                .child(format!("{} {label}", if chosen { "◉" } else { "○" }));
            if chosen {
                option = option.bg(rgb(color::CHOSEN));
            }
            if cursor == Some(Control::Choice(index, end)) {
                option = option.aria_active_descendant();
            }
            option
        };
        panel = panel.child(
            div()
                .id(SharedString::from(row_id.clone()))
                .accessibility_id(row_id.clone())
                .debug_selector(move || row_id)
                .role(Role::RadioGroup)
                .aria_label(choice.row.label.clone())
                .flex()
                .items_center()
                .gap_2()
                .child(div().flex_1().min_w_0().overflow_hidden().child(choice.row.label.clone()))
                .child(option(false, "Keep running"))
                .child(option(true, "End")),
        );
    }
    if !dialog.unaffected.is_empty() {
        let text =
            format!("Also shown in another view, not affected: {}", dialog.unaffected.join("; "));
        panel = panel.child(
            div()
                .id(dialog_id::UNAFFECTED)
                .accessibility_id(dialog_id::UNAFFECTED)
                .debug_selector(|| dialog_id::UNAFFECTED.to_owned())
                .role(Role::Label)
                .aria_value(text.clone())
                .text_color(rgb(color::MUTED))
                .child(text),
        );
    }
    if let Some(editor) = editor {
        panel = panel.child(
            div()
                .id(dialog_id::NAME)
                .accessibility_id(dialog_id::NAME)
                .debug_selector(|| dialog_id::NAME.to_owned())
                .border_1()
                .border_color(rgb(color::BORDER))
                .child(editor.clone()),
        );
    }
    let buttons = dialog.buttons.iter().enumerate().map(|(index, button)| {
        let answer = button.answer;
        let on_input = on_input.clone();
        let id = button.id.clone();
        let focused = cursor == Some(Control::Button(index));
        let mut element = div()
            .id(SharedString::from(id.clone()))
            .accessibility_id(id.clone())
            .debug_selector(move || id)
            .role(Role::Button)
            .aria_label(button.label.clone())
            .px_3()
            .py_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(if focused { color::CURSOR } else { color::BORDER }))
            .on_click(move |_, window, cx| on_input(DialogInput::Answer(answer), window, cx))
            .child(button.label.clone());
        if focused {
            element = element.aria_active_descendant();
        }
        element
    });
    panel = panel.child(div().flex().flex_wrap().justify_end().gap_2().children(buttons));

    // The scrim covers the window: nothing behind the dialog takes the mouse (spec §8.3).
    div()
        .id("console.dialog.scrim")
        .absolute()
        .top_0()
        .left_0()
        .size_full()
        .occlude()
        .flex()
        .items_center()
        .justify_center()
        .bg(gpui::rgba((color::SCRIM << 8) | 0xc0))
        .child(panel)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use console_domain::env::ExecEnv;
    use console_domain::kernel::{KernelLevel, LaunchSpec};

    use super::*;

    fn row(label: &str) -> KernelRow {
        KernelRow {
            surface: SurfaceId::new(),
            kernel: KernelSessionId::new(),
            label: label.to_owned(),
            busy: false,
        }
    }

    #[test]
    fn closing_a_view_without_kernels_to_detach_asks_nothing() {
        let impact = Impact { exclusive: Vec::new(), shared: vec![row("Shared · pwsh")] };
        assert_eq!(Dialog::close_view(ViewId::new(), "Main", impact), None);
    }

    /// Scenario L: the exclusive kernel with *Keep running* (the default) and *End*; the shared
    /// one listed as unaffected.
    #[test]
    fn the_close_view_dialog_keeps_kernels_running_unless_the_user_chooses_otherwise() {
        let (exclusive, shared) = (row("Exclusive · pwsh"), row("Shared · bash"));
        let impact = Impact { exclusive: vec![exclusive.clone()], shared: vec![shared] };
        let mut dialog = Dialog::close_view(ViewId::new(), "Main", impact).unwrap();
        assert_eq!(dialog.title, "Close view \u{201c}Main\u{201d}?");
        assert_eq!(dialog.unaffected, ["Shared · bash"]);
        assert_eq!(dialog.ended(), Vec::new(), "Keep running is the default");
        // Enter closes the view; nothing is ended.
        assert_eq!(dialog.enter(), Some(Answer::Confirm));

        // The keyboard: back from the default button to the row's End, and choose it.
        assert_eq!(dialog.cursor_control(), Some(Control::Button(0)));
        dialog.next(false);
        assert_eq!(dialog.cursor_control(), Some(Control::Choice(0, true)));
        assert_eq!(dialog.choose(), None);
        assert_eq!(dialog.ended(), [exclusive.kernel]);
        assert_eq!(dialog.enter(), Some(Answer::Confirm), "Enter on a choice: the default button");
        dialog.set_choice(0, false);
        assert_eq!(dialog.ended(), Vec::new());
        assert_eq!(dialog.cursor_control(), Some(Control::Choice(0, false)));
        dialog.next(true);
        dialog.next(true);
        dialog.next(true);
        assert_eq!(dialog.cursor_control(), Some(Control::Button(1)));
        assert_eq!(dialog.choose(), Some(Answer::Cancel));
        dialog.next(true);
        assert_eq!(dialog.cursor_control(), Some(Control::Choice(0, false)), "it wraps around");
    }

    #[test]
    fn deleting_a_notebook_says_what_goes_and_that_its_kernel_ends() {
        let live = row("Tests · bash");
        let dialog = Dialog::delete_surface(SurfaceId::new(), "Tests", Some(&live));
        assert_eq!(dialog.buttons[0].label, "Delete notebook");
        assert!(dialog.body[1].contains("Tests · bash"), "{:?}", dialog.body);
        let quiet = Dialog::delete_surface(SurfaceId::new(), "Tests", None);
        assert_eq!(quiet.body.len(), 1);
    }

    #[test]
    fn the_new_notebook_dialog_offers_every_profile() {
        let profile = |name: &str| Profile {
            id: ProfileId::new(),
            name: name.to_owned(),
            launch: LaunchSpec {
                env: ExecEnv::Host,
                program: "x".to_owned(),
                args: Vec::new(),
                cwd: None,
                env_overrides: Vec::new(),
                level: KernelLevel::Full,
            },
        };
        let profiles = [profile("PowerShell 7"), profile("Git Bash\u{1b}[2J")];
        let dialog = Dialog::new_notebook(ViewId::new(), Edge::Right, &profiles);
        let labels: Vec<&str> = dialog.buttons.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["PowerShell 7", "Git Bash⟨U+001B⟩[2J", "Cancel"]);
        assert_eq!(dialog.enter(), Some(Answer::Profile(profiles[0].id)));
        assert_eq!(dialog.buttons[1].id, profile_button_id(profiles[1].id));
    }

    /// Spec §12.2: the clipboard question names what asks, shows the start of the text as
    /// plain text, and denies unless the user picks *Allow* (Enter and Escape deny).
    #[test]
    fn the_clipboard_question_shows_plain_text_and_denies_by_default() {
        let kernel = KernelSessionId::new();
        let text = format!("line one\r\nline two \u{1b}]52;c;?\u{7}{}", "x".repeat(400));
        let dialog = Dialog::clipboard(kernel, "printf\u{1b}[2J", "Shell", &text);
        assert_eq!(dialog.purpose, Purpose::Clipboard(kernel));
        assert_eq!(dialog.enter(), Some(Answer::Cancel), "Deny is the default");
        let ids: Vec<&str> = dialog.buttons.iter().map(|b| b.id.as_str()).collect();
        assert_eq!(ids, [dialog_id::CLIPBOARD_DENY, dialog_id::CLIPBOARD_ALLOW]);
        assert_eq!(dialog.buttons[1].label, "Allow once for this kernel session");
        assert!(dialog.body[0].contains("printf⟨U+001B⟩[2J"), "{:?}", dialog.body[0]);
        let preview = &dialog.body[1];
        let start = "\u{201c}line one⏎line two ⟨U+001B⟩]52;c;?⟨U+0007⟩x";
        assert!(preview.starts_with(start), "{preview}");
        assert!(!preview.chars().any(char::is_control), "{preview:?}");
        assert!(preview.contains('…'), "longer than the preview: {preview}");
        assert!(preview.matches('x').count() < CLIPBOARD_PREVIEW_CHARS);
        let empty = Dialog::clipboard(kernel, "p", "n", "");
        assert!(empty.body[1].contains("emptied"));
    }

    #[test]
    fn untrusted_names_are_shown_bounded() {
        let long = format!("x\n{}", "y".repeat(500));
        let dialog = Dialog::delete_workspace(WorkspaceId::new(), &long, Impact::default());
        assert!(!dialog.title.contains('\n'));
        assert!(dialog.title.chars().count() < 90, "{}", dialog.title);
    }
}
