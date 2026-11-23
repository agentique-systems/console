//! The command registry (spec §3.1 "Every action is reachable from the command palette, which
//! shows its shortcut", §8.3, F-018): every command of the window as a named GPUI action, with
//! its title, a short description, where its keys apply, and its default keys per platform.
//!
//! The registry is the one source of the commands' keys: [`bind`] binds every command's
//! default keys, or the keys the user's keymap file gives it instead ([`crate::keymap`]). The
//! command palette ([`crate::palette`]) lists the commands that can run where the keyboard
//! focus is, with the keys that run them there. A command's name is its GPUI action name
//! (`workbench::SplitRight`): the keymap file uses the same names.
//!
//! Keys that are not commands stay with their element and are not in the registry: text
//! editing in the input editor, moving in the sidebar's tree and in a dialog, and the find
//! field's Enter, Escape and Alt+C.
//!
//! # Where keys apply (spec §8.3)
//!
//! Each command's keys apply in one [`Scope`]. Only [`Scope::Window`] and [`Scope::Palette`]
//! take keys from a live cell: they are the small reserved set of spec §8.3 (rebindable), and
//! none of them applies while passthrough is on or for the key after *Send the next key to the
//! program*. Every other key in a live cell is the program's. Nothing applies while a dialog is
//! open (modal, spec §8.3 priority 1), and only the palette's own keys while the palette is.
//!
//! # Platform conventions (spec §3.1)
//!
//! Windows and Linux: Windows Terminal's chords where it has one for the same thing (Alt with
//! the arrows to move between panes, Alt+Shift with them to resize, Alt+Shift+D to split,
//! Ctrl+Shift+P, Ctrl+Shift+W, Ctrl+Shift+F), and Ctrl+Shift wherever a Ctrl chord would be the
//! program's in a live cell. macOS: Cmd chords, which a program in a terminal never receives.

use std::rc::Rc;

use gpui::{Action, App, KeyBinding, KeyBindingContextPredicate, KeyContext, Keystroke};

use crate::keys;
use crate::notebook;
use crate::palette;
use crate::workbench;

/// Where a command's keys apply (spec §8.3). See the module documentation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Everywhere in the window, live cells and the palette included, but not in a dialog, under
    /// passthrough, or for the key after *Send the next key to the program*: the palette's own
    /// key, which also closes it.
    Palette,
    /// Everywhere in the window, live cells included, but not in a dialog or the palette, under
    /// passthrough, or for the key after *Send the next key to the program*: the reserved keys.
    Window,
    /// Everywhere in the window but a dialog, the palette, and a live cell.
    Regions,
    /// On a control (a button, the sidebar): not in a text field, a live cell, a clipboard
    /// question, a dialog, or the palette.
    Controls,
    /// In a notebook pane (its input editor, find field, and buttons), but not in its live cell.
    Pane,
    /// In a live cell.
    Live,
}

impl Scope {
    /// Every scope.
    pub const ALL: [Scope; 6] =
        [Scope::Palette, Scope::Window, Scope::Regions, Scope::Controls, Scope::Pane, Scope::Live];

    /// The GPUI context predicate of the scope.
    #[must_use]
    pub fn predicate(self) -> &'static str {
        match self {
            Scope::Palette => "Workbench && !Dialog && !passthrough",
            Scope::Window => "Workbench && !Dialog && !Palette && !passthrough",
            Scope::Regions => "Workbench && !Dialog && !Palette && !LiveInput",
            Scope::Controls => {
                "Workbench && !Dialog && !Palette && !InputEditor && !LiveInput && !ClipboardQuestion"
            }
            Scope::Pane => notebook::PANE_KEYS,
            Scope::Live => keys::KEY_CONTEXT,
        }
    }
}

/// Places of the keyboard focus, as the key contexts from the window's root down: two
/// commands whose keys are the same conflict when both apply in one of them ([`conflicts`]).
pub const SITUATIONS: &[(&str, &[&str])] = &[
    ("the input editor", &["Workbench", "NotebookPane", "InputEditor"]),
    ("a live cell", &["Workbench", "NotebookPane", "LiveInput"]),
    ("a notebook's buttons", &["Workbench", "NotebookPane"]),
    ("the find field", &["Workbench", "NotebookPane", "FindBar", "InputEditor"]),
    ("a clipboard question", &["Workbench", "NotebookPane", "ClipboardQuestion"]),
    ("the sidebar", &["Workbench", "Sidebar"]),
    ("the command palette", &["Workbench", "Palette", "InputEditor"]),
    ("an empty view", &["Workbench"]),
];

/// One command of the registry.
pub struct Command {
    /// The action it dispatches.
    pub action: Box<dyn Action>,
    /// What the palette shows (and a screen reader reads).
    pub title: &'static str,
    /// A short description, shown below the title.
    pub description: &'static str,
    /// Where its keys apply.
    pub scope: Scope,
    /// Its default keys on Windows and Linux, in GPUI's notation (`ctrl-shift-p`).
    pub keys: &'static [&'static str],
    /// Its default keys on macOS.
    pub mac_keys: &'static [&'static str],
    /// Whether the palette lists it (all but the palette's own key).
    pub listed: bool,
}

impl Command {
    /// Its name: the GPUI action name, as the keymap file writes it.
    #[must_use]
    pub fn name(&self) -> &'static str {
        self.action.name()
    }

    /// Its default keys on this platform.
    #[must_use]
    pub fn default_keys(&self) -> &'static [&'static str] {
        if cfg!(target_os = "macos") { self.mac_keys } else { self.keys }
    }
}

fn command<A: Action>(
    action: A,
    title: &'static str,
    description: &'static str,
    scope: Scope,
    keys: &'static [&'static str],
    mac_keys: &'static [&'static str],
) -> Command {
    Command { action: Box::new(action), title, description, scope, keys, mac_keys, listed: true }
}

/// Every command, in the order the palette lists them before anything is typed.
#[must_use]
pub fn commands() -> Vec<Command> {
    use Scope::{Controls, Live, Pane, Regions, Window};
    use notebook::{BookmarkRun, PinRun, RunAll, RunFromHere, RunSelection, SelectCell};
    use notebook::{
        CancelCellRun, ClearCellOutput, CloseComparison, CloseFind, CompareRuns, CopyLastCommand,
        CopyLastOutput, DeleteCell, EditCell, FindInCell, FindNext, FindPrevious, FocusEditor,
        FocusNextCell, FocusPreviousCell, FocusRunningProgram, GoToCellEnd, GoToCellStart,
        GoToNotebookEnd, GoToNotebookStart, InsertCommandAbove, InsertCommandBelow,
        InsertMarkdownAbove, InsertMarkdownBelow, InterruptRun, MoveCellDown, MoveCellUp, OpenFind,
        RunCell, RunLastAgain, SendEscape, SendNextKey, ShowRunHistory, ToggleFindCase,
        ToggleLastOutput,
    };
    use workbench::{
        AnswerClipboardQuestion, ClosePane, CloseView, DeleteNotebook, DeleteWorkspace, EndKernel,
        FocusNextControl, FocusPaneDown, FocusPaneLeft, FocusPaneRight, FocusPaneUp,
        FocusPreviousControl, FocusSidebar, NewNotebook, NewView, NewWorkspace, NextRegion,
        PreviousRegion, RedoLayout, ReloadKeyBindings, RenameView, RenameWorkspace, ResizePaneDown,
        ResizePaneLeft, ResizePaneRight, ResizePaneUp, RestartKernel, ShowInView, SplitDown,
        SplitRight, SwapPaneDown, SwapPaneLeft, SwapPaneRight, SwapPaneUp, ToggleMaximize,
        UndoLayout,
    };
    use workbench::{ClipboardSetting, ExportRunbook, OpenRunbook, ShowBookmarks};
    use workbench::{MovePaneToNewWindow, NewWindow, Quit, ShowInWindow};
    let mut toggle = command(
        palette::Toggle,
        "Command palette",
        "Lists every command with its keys",
        Scope::Palette,
        &["ctrl-shift-p"],
        &["cmd-shift-p"],
    );
    toggle.listed = false;
    vec![
        toggle,
        // Notebooks and panes (spec §3.9, §3.10).
        command(
            NewNotebook,
            "New notebook…",
            "Asks for a shell and opens a notebook beside the focused pane",
            Window,
            &["ctrl-shift-n"],
            &["cmd-n"],
        ),
        command(
            SplitRight,
            "Split right",
            "A new notebook to the right, with the focused notebook's shell",
            Window,
            &["alt-shift-d"],
            &["cmd-d"],
        ),
        command(
            SplitDown,
            "Split down",
            "A new notebook below, with the focused notebook's shell",
            Window,
            &["alt-shift-s"],
            &["cmd-shift-d"],
        ),
        command(
            ClosePane,
            "Close pane",
            "Closes the focused pane; its kernel keeps running",
            Window,
            &["ctrl-shift-w"],
            &["cmd-w"],
        ),
        command(
            ToggleMaximize,
            "Maximize or restore pane",
            "Shows the focused pane alone, or every pane again",
            Window,
            &["alt-shift-m"],
            &["cmd-shift-enter"],
        ),
        command(
            UndoLayout,
            "Undo layout change",
            "Undoes the last change to the view's layout",
            Window,
            &["alt-shift-u"],
            &["cmd-alt-z"],
        ),
        command(
            RedoLayout,
            "Redo layout change",
            "Redoes the last undone layout change",
            Window,
            &["alt-shift-y"],
            &["cmd-alt-shift-z"],
        ),
        command(
            FocusPaneLeft,
            "Go to the pane on the left",
            "Moves the focus to the pane on the left",
            Window,
            &["alt-left"],
            &["cmd-alt-left"],
        ),
        command(
            FocusPaneRight,
            "Go to the pane on the right",
            "Moves the focus to the pane on the right",
            Window,
            &["alt-right"],
            &["cmd-alt-right"],
        ),
        command(
            FocusPaneUp,
            "Go to the pane above",
            "Moves the focus to the pane above",
            Window,
            &["alt-up"],
            &["cmd-alt-up"],
        ),
        command(
            FocusPaneDown,
            "Go to the pane below",
            "Moves the focus to the pane below",
            Window,
            &["alt-down"],
            &["cmd-alt-down"],
        ),
        command(
            ResizePaneLeft,
            "Move divider left",
            "Moves the focused pane's divider to the left",
            Window,
            &["alt-shift-left"],
            &["ctrl-cmd-left"],
        ),
        command(
            ResizePaneRight,
            "Move divider right",
            "Moves the focused pane's divider to the right",
            Window,
            &["alt-shift-right"],
            &["ctrl-cmd-right"],
        ),
        command(
            ResizePaneUp,
            "Move divider up",
            "Moves the focused pane's divider up",
            Window,
            &["alt-shift-up"],
            &["ctrl-cmd-up"],
        ),
        command(
            ResizePaneDown,
            "Move divider down",
            "Moves the focused pane's divider down",
            Window,
            &["alt-shift-down"],
            &["ctrl-cmd-down"],
        ),
        command(
            SwapPaneLeft,
            "Swap with the pane on the left",
            "Swaps the focused pane with its neighbour",
            Window,
            &["ctrl-alt-shift-left"],
            &["ctrl-cmd-shift-left"],
        ),
        command(
            SwapPaneRight,
            "Swap with the pane on the right",
            "Swaps the focused pane with its neighbour",
            Window,
            &["ctrl-alt-shift-right"],
            &["ctrl-cmd-shift-right"],
        ),
        command(
            SwapPaneUp,
            "Swap with the pane above",
            "Swaps the focused pane with its neighbour",
            Window,
            &["ctrl-alt-shift-up"],
            &["ctrl-cmd-shift-up"],
        ),
        command(
            SwapPaneDown,
            "Swap with the pane below",
            "Swaps the focused pane with its neighbour",
            Window,
            &["ctrl-alt-shift-down"],
            &["ctrl-cmd-shift-down"],
        ),
        command(
            ShowInView,
            "Show notebook in another view…",
            "Shows the focused notebook in another view of the workspace as well",
            Window,
            &[],
            &[],
        ),
        // Windows (spec §2.2 "one process, many windows", F-032).
        command(
            NewWindow,
            "New window",
            "Another window with the whole workbench, showing this window's view",
            Window,
            &[],
            &["cmd-shift-n"],
        ),
        command(
            MovePaneToNewWindow,
            "Move pane to new window",
            "Moves the focused notebook to a view of its own in a new window; it keeps running",
            Window,
            &[],
            &[],
        ),
        command(
            ShowInWindow,
            "Show notebook in another window…",
            "Shows the focused notebook in another window as well, or in a new one",
            Window,
            &[],
            &[],
        ),
        command(
            Quit,
            "Quit",
            "Closes every window; they come back the next time Console starts",
            Window,
            &["ctrl-shift-q"],
            &["cmd-q"],
        ),
        command(
            RestartKernel,
            "Restart kernel",
            "A new kernel for the focused notebook; asks first if a command runs",
            Window,
            &[],
            &[],
        ),
        command(
            EndKernel,
            "End kernel",
            "Ends the focused notebook's kernel; asks first if a command runs",
            Window,
            &[],
            &[],
        ),
        command(
            DeleteNotebook,
            "Delete notebook…",
            "Deletes the focused notebook with its history; always asks",
            Window,
            &[],
            &[],
        ),
        // Views and workspaces (spec §3.1, §3.10).
        command(
            NewWorkspace,
            "New workspace…",
            "Asks for a name and creates a workspace with a first view",
            Window,
            &[],
            &[],
        ),
        command(
            NewView,
            "New view…",
            "Asks for a name and adds an empty view to the workspace",
            Window,
            &[],
            &[],
        ),
        command(RenameView, "Rename view…", "Renames the shown view", Window, &[], &[]),
        command(
            CloseView,
            "Close view",
            "Closes the shown view; asks what happens to kernels shown only there",
            Window,
            &[],
            &[],
        ),
        command(
            RenameWorkspace,
            "Rename workspace…",
            "Renames the workspace of the shown view",
            Window,
            &[],
            &[],
        ),
        command(
            DeleteWorkspace,
            "Delete workspace…",
            "Removes the workspace and its views; always asks",
            Window,
            &[],
            &[],
        ),
        // The focus (spec §3.5, §8.5).
        command(
            FocusSidebar,
            "Go to the sidebar",
            "Moves the focus to the workspaces and views",
            Window,
            &["ctrl-shift-e"],
            &["cmd-shift-e"],
        ),
        command(
            NextRegion,
            "Go to the next region",
            "The sidebar, then each pane, then the sidebar again",
            Regions,
            &["f6"],
            &["f6"],
        ),
        command(
            PreviousRegion,
            "Go to the previous region",
            "The same regions backwards",
            Regions,
            &["shift-f6"],
            &["shift-f6"],
        ),
        command(
            FocusNextControl,
            "Go to the next control",
            "Moves the focus to the next button",
            Controls,
            &["tab"],
            &["tab"],
        ),
        command(
            FocusPreviousControl,
            "Go to the previous control",
            "Moves the focus to the previous button",
            Controls,
            &["shift-tab"],
            &["shift-tab"],
        ),
        command(
            FocusRunningProgram,
            "Go to the running program",
            "Gives the keyboard to the running command's live cell",
            Pane,
            &["ctrl-shift-up"],
            &["cmd-shift-up"],
        ),
        command(
            FocusEditor,
            "Go to the input editor",
            "Gives the keyboard to the notebook's input editor (Escape in a live cell)",
            Pane,
            &[],
            &[],
        ),
        // Running programs (spec §3.5, §8.3, §12.2).
        command(
            InterruptRun,
            "Interrupt the running command",
            "As Ctrl+C in a live cell or in an empty input editor",
            Pane,
            &[],
            &[],
        ),
        command(
            SendEscape,
            "Send Escape to the program",
            "The running program gets one Escape key",
            Pane,
            &[],
            &[],
        ),
        command(
            SendNextKey,
            "Send the next key to the program",
            "The next key goes to the running program, even one the window reserves",
            Pane,
            &[],
            &[],
        ),
        command(
            keys::Paste,
            "Paste into the program",
            "Sends the clipboard's text to the running program",
            Live,
            keys::PASTE_KEYS,
            &["cmd-v"],
        ),
        command(
            AnswerClipboardQuestion,
            "Answer the clipboard question",
            "Moves the focus to a program's question about the clipboard",
            Window,
            &["ctrl-shift-f6"],
            &["cmd-shift-f6"],
        ),
        // The last command of the focused notebook (spec §3.4).
        command(
            RunLastAgain,
            "Run the last command again",
            "A new run of the notebook's last command, in the kernel's current state",
            Pane,
            &[],
            &[],
        ),
        command(
            CopyLastCommand,
            "Copy the last command",
            "Copies the text of the notebook's last command",
            Pane,
            &[],
            &[],
        ),
        command(
            CopyLastOutput,
            "Copy the last output",
            "Copies the whole output of the notebook's last command",
            Pane,
            &[],
            &[],
        ),
        command(
            ToggleLastOutput,
            "Collapse or expand the last output",
            "Hides or shows the output of the notebook's last command",
            Pane,
            &[],
            &[],
        ),
        // The current cell: the one whose header has, or last had, the keyboard (spec §3.6,
        // §3.7, §8.5, F-024, F-025, F-027).
        command(
            FocusPreviousCell,
            "Go to the previous cell",
            "Moves the keyboard to the cell above; from the input editor, to the last cell",
            Pane,
            &["ctrl-up"],
            &["alt-up"],
        ),
        command(
            FocusNextCell,
            "Go to the next cell",
            "Moves the keyboard to the cell below; below the last, to the input editor",
            Pane,
            &["ctrl-down"],
            &["alt-down"],
        ),
        command(
            RunCell,
            "Run the cell again",
            "A new run of the current cell in the kernel's current state; its draft if edited",
            Pane,
            &["ctrl-enter"],
            &["cmd-enter"],
        ),
        command(
            EditCell,
            "Edit the cell",
            "Edits the current cell in place: Enter runs a command, Escape keeps the text",
            Pane,
            &["f2"],
            &["f2"],
        ),
        command(
            CancelCellRun,
            "Cancel the queued run",
            "Withdraws the current cell's run before it starts",
            Pane,
            &[],
            &[],
        ),
        command(
            ClearCellOutput,
            "Clear the cell's output",
            "Deletes the output of the run the current cell shows",
            Pane,
            &[],
            &[],
        ),
        command(
            ShowRunHistory,
            "Show the cell's runs",
            "Lists the current cell's runs; choose one to see its output",
            Pane,
            &["ctrl-shift-h"],
            &["cmd-shift-h"],
        ),
        command(
            CompareRuns,
            "Compare with the previous run",
            "Shows the current cell's run and the one before it side by side, and the diff",
            Pane,
            &["alt-shift-c"],
            &["cmd-alt-c"],
        ),
        command(
            CloseComparison,
            "Close the comparison",
            "Goes back to the notebook (Escape in the comparison)",
            Pane,
            &[],
            &[],
        ),
        command(
            InsertCommandAbove,
            "Insert a command above",
            "A new command cell above the current cell, to edit and run in place",
            Pane,
            &["ctrl-shift-a"],
            &["cmd-shift-a"],
        ),
        command(
            InsertCommandBelow,
            "Insert a command below",
            "A new command cell below the current cell, or at the end",
            Pane,
            &["ctrl-shift-b"],
            &["cmd-shift-b"],
        ),
        command(
            InsertMarkdownAbove,
            "Insert a note above",
            "A new Markdown cell above the current cell",
            Pane,
            &["alt-shift-a"],
            &["cmd-alt-a"],
        ),
        command(
            InsertMarkdownBelow,
            "Insert a note below",
            "A new Markdown cell below the current cell, or at the end",
            Pane,
            &["alt-shift-b"],
            &["cmd-alt-b"],
        ),
        command(
            MoveCellUp,
            "Move the cell up",
            "Moves the current cell above the one before it; no run changes",
            Pane,
            &["ctrl-shift-pageup"],
            &["alt-shift-up"],
        ),
        command(
            MoveCellDown,
            "Move the cell down",
            "Moves the current cell below the one after it; no run changes",
            Pane,
            &["ctrl-shift-pagedown"],
            &["alt-shift-down"],
        ),
        command(
            DeleteCell,
            "Delete the cell",
            "Deletes the current cell; asks first when it has runs",
            Pane,
            &["ctrl-shift-delete"],
            &["cmd-shift-backspace"],
        ),
        // Moving through the notebook (spec §8.2). In the input editor Ctrl+Home and Ctrl+End
        // move to the start and end of its text first, and go on to these once there.
        command(
            GoToCellStart,
            "Go to the start of the cell",
            "Scrolls to the start of the cell at the top of the pane, again to the one before",
            Pane,
            &["ctrl-home"],
            &["cmd-up"],
        ),
        command(
            GoToCellEnd,
            "Go to the end of the cell",
            "Scrolls to the end of the cell at the top of the pane, again to the next one",
            Pane,
            &["ctrl-end"],
            &["cmd-down"],
        ),
        command(
            GoToNotebookStart,
            "Go to the start of the notebook",
            "Scrolls to the notebook's first cell",
            Pane,
            &[],
            &[],
        ),
        command(
            GoToNotebookEnd,
            "Go to the end of the notebook",
            "Scrolls to the end and follows new output",
            Pane,
            &[],
            &[],
        ),
        // Find (spec §3.8).
        command(
            OpenFind,
            "Find in notebook",
            "Searches the notebook's output, output not loaded included",
            Pane,
            &["ctrl-f"],
            &["cmd-f"],
        ),
        command(
            FindInCell,
            "Find in cell",
            "Searches the output of the cell at the top of the pane",
            Pane,
            &["ctrl-shift-f"],
            &["cmd-shift-f"],
        ),
        command(FindNext, "Find next", "Goes to the next match", Pane, &["f3"], &["cmd-g"]),
        command(
            FindPrevious,
            "Find previous",
            "Goes to the previous match",
            Pane,
            &["shift-f3"],
            &["cmd-shift-g"],
        ),
        command(
            ToggleFindCase,
            "Match case in find",
            "Turns case matching on or off (Alt+C in the find field)",
            Pane,
            &[],
            &[],
        ),
        command(
            CloseFind,
            "Close find",
            "Closes the find bar (Escape in the find field)",
            Pane,
            &[],
            &[],
        ),
        // Runbooks (spec §3.6, §3.7, F-026) and run marks (spec §3.4).
        command(
            OpenRunbook,
            "Open runbook…",
            "Opens a Markdown file as a notebook of its own; nothing runs until you choose",
            Window,
            &[],
            &[],
        ),
        command(
            ExportRunbook,
            "Export as runbook…",
            "Writes the focused notebook's notes and commands to a Markdown file",
            Window,
            &[],
            &[],
        ),
        command(
            RunAll,
            "Run all",
            "Lists every command of the notebook, then runs them in order; stops at a failure",
            Pane,
            &["alt-shift-r"],
            &["cmd-alt-r"],
        ),
        command(
            RunFromHere,
            "Run from here",
            "Lists the current cell's command and those after it, then runs them in order",
            Pane,
            &[],
            &[],
        ),
        command(
            RunSelection,
            "Run the selection",
            "Lists the selected commands, then runs them in order; stops at a failure",
            Pane,
            &[],
            &[],
        ),
        command(
            SelectCell,
            "Select or deselect the cell",
            "Adds the current cell to the selection that Run the selection runs, or takes it out",
            Pane,
            &["ctrl-shift-space"],
            &["cmd-shift-space"],
        ),
        command(
            PinRun,
            "Pin or unpin the run",
            "Pinned runs keep their output longest when space runs out",
            Pane,
            &["alt-shift-p"],
            &["cmd-alt-p"],
        ),
        command(
            BookmarkRun,
            "Bookmark the run or remove the bookmark",
            "Marks the run the current cell shows, to find it again with Show bookmarks",
            Pane,
            &["alt-shift-k"],
            &["cmd-alt-k"],
        ),
        command(
            ShowBookmarks,
            "Show bookmarks",
            "Lists the bookmarked runs of the focused notebook; choose one to go to it",
            Window,
            &[],
            &[],
        ),
        // Settings (spec §10.6).
        command(
            ClipboardSetting,
            "Clipboard setting…",
            "May programs in this workspace's notebooks write the clipboard: ask, allow, never",
            Window,
            &[],
            &[],
        ),
        command(
            ReloadKeyBindings,
            "Reload key bindings",
            "Reads keymap.toml in the configuration directory again",
            Window,
            &[],
            &[],
        ),
    ]
}

/// The keys each command gets: the user's keys for the commands the keymap names, the
/// defaults for the others.
pub fn effective_keys<'a>(
    commands: &'a [Command],
    user: &'a crate::keymap::UserKeymap,
) -> impl Iterator<Item = (&'a Command, Vec<String>)> + 'a {
    commands.iter().map(move |command| {
        let keys = match user.keys(command.name()) {
            Some(keys) => keys.to_vec(),
            None => command.default_keys().iter().map(|key| (*key).to_owned()).collect(),
        };
        (command, keys)
    })
}

/// Binds every command's keys: the defaults, or those `user` gives it instead. Returns a
/// problem for each key that cannot be bound (the keymap file's keys are checked when it is
/// read, so normally none).
pub fn bind(cx: &mut App, user: &crate::keymap::UserKeymap) -> Vec<String> {
    let commands = commands();
    let mut bindings = Vec::new();
    let mut problems = Vec::new();
    for (command, keys) in effective_keys(&commands, user) {
        let Some(predicate) = predicate(command.scope) else {
            // A constant of this file; a test parses every one.
            tracing::warn!(scope = ?command.scope, "a scope's predicate does not parse");
            continue;
        };
        for key in keys {
            let action = command.action.boxed_clone();
            match KeyBinding::load(&key, action, Some(predicate.clone()), false, None, cx) {
                Ok(binding) => bindings.push(binding),
                Err(error) => problems.push(format!("{} for {}: {error}", key, command.name())),
            }
        }
    }
    cx.bind_keys(bindings);
    problems
}

/// The parsed predicate of `scope`.
fn predicate(scope: Scope) -> Option<Rc<KeyBindingContextPredicate>> {
    KeyBindingContextPredicate::parse(scope.predicate()).ok().map(Rc::new)
}

/// A key sequence as GPUI parses it on this platform, or `None` when it does not parse or a
/// keystroke has no key (`ctrl-`, which GPUI's parser lets through).
#[must_use]
pub fn parse_keys(keys: &str) -> Option<Vec<Keystroke>> {
    let os = if cfg!(target_os = "macos") {
        gpui::OperatingSystem::Mac
    } else if cfg!(windows) {
        gpui::OperatingSystem::Windows
    } else {
        gpui::OperatingSystem::Linux
    };
    let strokes: Option<Vec<Keystroke>> = keys
        .split_whitespace()
        .map(|part| Keystroke::parse_with_os(part, os).ok().filter(|stroke| !stroke.key.is_empty()))
        .collect();
    strokes.filter(|strokes| !strokes.is_empty())
}

/// Where both scopes apply at once, if anywhere: the first of [`SITUATIONS`].
#[must_use]
pub fn overlap(a: Scope, b: Scope) -> Option<&'static str> {
    let (Some(a), Some(b)) = (predicate(a), predicate(b)) else { return None };
    SITUATIONS.iter().find_map(|(name, contexts)| {
        let stack: Vec<KeyContext> = contexts
            .iter()
            .map(|identifier| {
                let mut context = KeyContext::default();
                context.add(*identifier);
                context
            })
            .collect();
        (a.depth_of(&stack).is_some() && b.depth_of(&stack).is_some()).then_some(*name)
    })
}

/// Two commands with the same keys where both apply: only one of them runs there. One line per
/// conflict, naming the keys, both commands, and where.
pub fn conflicts<'a>(bound: impl IntoIterator<Item = (&'a Command, Vec<String>)>) -> Vec<String> {
    let parsed: Vec<(&Command, String, Vec<Keystroke>)> = bound
        .into_iter()
        .flat_map(|(command, keys)| {
            keys.into_iter().filter_map(move |key| parse_keys(&key).map(|p| (command, key, p)))
        })
        .collect();
    let mut found = Vec::new();
    for (i, (a, key, strokes)) in parsed.iter().enumerate() {
        for (b, _, other) in &parsed[i + 1..] {
            if strokes != other || a.name() == b.name() {
                continue;
            }
            if let Some(place) = overlap(a.scope, b.scope) {
                found.push(format!(
                    "{key} is both \u{201c}{}\u{201d} and \u{201c}{}\u{201d} in {place}",
                    a.title, b.title
                ));
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;
    use crate::keymap::UserKeymap;

    #[test]
    fn every_command_has_a_unique_name_and_a_title() {
        let commands = commands();
        let mut names = HashSet::new();
        for command in &commands {
            assert!(names.insert(command.name()), "{} twice", command.name());
            assert!(!command.title.is_empty() && !command.description.is_empty());
        }
        // The palette's own key is the one command it does not list.
        let unlisted: Vec<&str> =
            commands.iter().filter(|c| !c.listed).map(|command| command.name()).collect();
        assert_eq!(unlisted, ["palette::Toggle"]);
    }

    /// Every action the window's elements handle as a command is in the registry, the ones the
    /// brief names among them.
    #[test]
    fn the_registry_names_the_workbench_find_clipboard_and_live_cell_commands() {
        let names: HashSet<&str> = commands().iter().map(Command::name).collect();
        for name in [
            "workbench::NewNotebook",
            "workbench::SplitRight",
            "workbench::SplitDown",
            "workbench::ClosePane",
            "workbench::ToggleMaximize",
            "workbench::UndoLayout",
            "workbench::RedoLayout",
            "workbench::FocusPaneLeft",
            "workbench::SwapPaneDown",
            "workbench::ResizePaneUp",
            "workbench::RestartKernel",
            "workbench::EndKernel",
            "workbench::DeleteNotebook",
            "workbench::CloseView",
            "workbench::NextRegion",
            "workbench::PreviousRegion",
            "workbench::FocusSidebar",
            "workbench::FocusNextControl",
            "workbench::FocusPreviousControl",
            "workbench::AnswerClipboardQuestion",
            "find::OpenFind",
            "find::FindInCell",
            "find::FindNext",
            "find::FindPrevious",
            "find::CloseFind",
            "find::ToggleFindCase",
            "notebook::SendEscape",
            "notebook::SendNextKey",
            "notebook::InterruptRun",
            "notebook::RunLastAgain",
            "notebook::CopyLastCommand",
            "notebook::CopyLastOutput",
            "notebook::ToggleLastOutput",
            "notebook::GoToCellStart",
            "notebook::GoToCellEnd",
            "notebook::GoToNotebookStart",
            "notebook::GoToNotebookEnd",
            "notebook::FocusPreviousCell",
            "notebook::FocusNextCell",
            "notebook::RunCell",
            "notebook::EditCell",
            "notebook::CancelCellRun",
            "notebook::ClearCellOutput",
            "notebook::ShowRunHistory",
            "notebook::CompareRuns",
            "notebook::CloseComparison",
            "notebook::InsertCommandAbove",
            "notebook::InsertCommandBelow",
            "notebook::InsertMarkdownAbove",
            "notebook::InsertMarkdownBelow",
            "notebook::MoveCellUp",
            "notebook::MoveCellDown",
            "notebook::DeleteCell",
            "notebook::RunAll",
            "notebook::RunFromHere",
            "notebook::RunSelection",
            "notebook::SelectCell",
            "notebook::PinRun",
            "notebook::BookmarkRun",
            "workbench::OpenRunbook",
            "workbench::ExportRunbook",
            "workbench::ShowBookmarks",
            "workbench::ClipboardSetting",
            "workbench::NewWindow",
            "workbench::MovePaneToNewWindow",
            "workbench::ShowInWindow",
            "workbench::Quit",
            "live_input::Paste",
        ] {
            assert!(names.contains(name), "{name} is not in the registry");
        }
    }

    #[test]
    fn every_scope_parses_and_every_default_key_too() {
        for scope in Scope::ALL {
            assert!(predicate(scope).is_some(), "{scope:?}");
        }
        for command in commands() {
            for key in command.keys.iter().chain(command.mac_keys) {
                assert!(parse_keys(key).is_some(), "{key} of {}", command.name());
            }
        }
    }

    /// Spec §8.3: only the reserved scopes take keys from a live cell, and none of them under
    /// passthrough; nothing but the dialog's own keys applies in a dialog.
    #[test]
    fn only_the_reserved_scopes_apply_in_a_live_cell_and_none_under_passthrough() {
        let stack = |names: &[&str]| -> Vec<KeyContext> {
            names
                .iter()
                .map(|name| {
                    let mut context = KeyContext::default();
                    for part in name.split(' ') {
                        context.add(part.to_owned());
                    }
                    context
                })
                .collect()
        };
        let live = stack(&["Workbench", "NotebookPane", "LiveInput"]);
        let passthrough = stack(&["Workbench", "NotebookPane", "LiveInput passthrough"]);
        let dialog = stack(&["Workbench", "Dialog", "InputEditor"]);
        for scope in Scope::ALL {
            let applies =
                |stack: &[KeyContext]| predicate(scope).unwrap().depth_of(stack).is_some();
            let reserved = matches!(scope, Scope::Palette | Scope::Window | Scope::Live);
            assert_eq!(applies(&live), reserved, "{scope:?} in a live cell");
            assert_eq!(applies(&passthrough), scope == Scope::Live, "{scope:?} under passthrough");
            assert!(!applies(&dialog), "{scope:?} in a dialog");
        }
    }

    /// The defaults have no conflict on any platform's key set.
    #[test]
    fn the_default_keys_do_not_conflict() {
        let commands = commands();
        let user = UserKeymap::default();
        assert_eq!(conflicts(effective_keys(&commands, &user)), Vec::<String>::new());
        let mac = commands
            .iter()
            .map(|c| (c, c.mac_keys.iter().map(|key| (*key).to_owned()).collect::<Vec<_>>()));
        assert_eq!(conflicts(mac), Vec::<String>::new());
    }

    #[test]
    fn a_key_given_to_two_commands_where_both_apply_is_a_conflict() {
        let commands = commands();
        let mut user = UserKeymap::default();
        user.set("workbench::ClosePane", vec!["alt-shift-d".to_owned()]);
        let found = conflicts(effective_keys(&commands, &user));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("Split right") && found[0].contains("Close pane"), "{found:?}");
        // The same key in scopes that never apply at once is no conflict: Ctrl+F finds in a
        // pane and is the program's in a live cell.
        let mut user = UserKeymap::default();
        user.set("live_input::Paste", vec!["ctrl-f".to_owned()]);
        assert_eq!(conflicts(effective_keys(&commands, &user)), Vec::<String>::new());
    }
}
