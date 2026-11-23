//! The workbench (spec §3.1, §3.9, §3.10, F-014–F-017): the sidebar of workspaces and views,
//! views as split layouts of notebook panes, and the lifecycle dialogs.
//!
//! | Part | What it is |
//! |---|---|
//! | [`Workbench`] | the GPUI-free model: what the daemon listed, the window's selection, layout transactions with undo, close impact; every action returns its requests |
//! | [`layout`] | layout operations ([`LayoutOp`]) and geometry: neighbours, keyboard resize, divider drags, minimum pane size |
//! | [`Dialog`] | the lifecycle and naming dialogs and their element |
//! | [`cache`] | the window's own cache of the workbench, shown before the daemon answers (spec §10.4) |
//! | [`windows`] | several windows: the window set the cache keeps, when a window claims the terminal size, the "another window is typing" indicator (spec §4.6, §7.6, F-032) |
//! | actions | every workbench command as a named GPUI action, so the command palette can list it |
//!
//! The root view ([`crate::RootView`]) puts them together: it renders the sidebar and the
//! shown view, hands the connection's messages to the model and to the notebook panes, and
//! carries out what the user does.
//!
//! # Keys (Windows and Linux)
//!
//! The commands' keys are in the command registry ([`crate::commands`]), which binds them and
//! lets the keymap file change them (spec §3.1, §10.6): chords that a program in a live cell
//! rarely uses. Alt with the arrows moves the focus between panes, Alt+Shift with the arrows
//! resizes the focused pane, Ctrl+Alt+Shift with the arrows swaps it with its neighbour;
//! Alt+Shift+D and Alt+Shift+S split it to the right and downwards with a new notebook;
//! Ctrl+Shift+N asks for the new notebook's profile; Ctrl+Shift+W closes the pane; Alt+Shift+M
//! maximizes or restores it; Alt+Shift+U and Alt+Shift+Y undo and redo layout changes;
//! Ctrl+Shift+E focuses the sidebar; F6 and Shift+F6 move between the sidebar, the panes, and
//! their open clipboard questions (spec §8.5 focus order); Ctrl+Shift+F6, also from a running
//! program, moves the focus to the focused pane's clipboard question (spec §12.2); Ctrl+Shift+Q
//! quits, keeping the window set for the next start. *New window*, *Move pane to new window*
//! and *Show notebook in another window…* are in the palette and the notebook's menu. None of
//! them applies while a dialog or the command palette is open or passthrough is on (spec §8.3).
//!
//! [`init`] binds the keys that move in the sidebar's tree and in a dialog.

pub mod cache;
pub mod dialog;
pub mod layout;
mod model;
pub mod windows;

use console_domain::ids::{KernelSessionId, ViewId};
use gpui::{App, KeyBinding, actions};

pub use dialog::{
    Answer, BatchKind, Dialog, DialogInput, Purpose, WindowAction, body_id, command_face,
    command_id, dialog_element, dialog_id,
};
pub use layout::{Direction, LayoutOp};
pub use model::{
    ClosedPane, FIRST_VIEW_NAME, Impact, KernelRow, Selection, SidebarItem, Workbench,
};

/// The key context of the window's root: the workbench's bindings apply in it.
pub const KEY_CONTEXT: &str = "Workbench";
/// The key context of the sidebar's tree.
pub const SIDEBAR_CONTEXT: &str = "Sidebar";
/// The key context of an open dialog.
pub const DIALOG_CONTEXT: &str = "Dialog";

actions!(
    workbench,
    [
        /// Asks for a profile and opens a new notebook beside the focused pane.
        NewNotebook,
        /// A new notebook to the right of the focused pane, with its profile.
        SplitRight,
        /// A new notebook below the focused pane, with its profile.
        SplitDown,
        /// Closes the focused pane; its kernel keeps running (spec §3.10).
        ClosePane,
        /// Shows the focused pane alone, or every pane again.
        ToggleMaximize,
        /// Undoes the last layout change of the view.
        UndoLayout,
        /// Redoes the last undone layout change of the view.
        RedoLayout,
        /// Moves the focus to the pane on the left.
        FocusPaneLeft,
        /// Moves the focus to the pane on the right.
        FocusPaneRight,
        /// Moves the focus to the pane above.
        FocusPaneUp,
        /// Moves the focus to the pane below.
        FocusPaneDown,
        /// Swaps the focused pane with the one on the left.
        SwapPaneLeft,
        /// Swaps the focused pane with the one on the right.
        SwapPaneRight,
        /// Swaps the focused pane with the one above.
        SwapPaneUp,
        /// Swaps the focused pane with the one below.
        SwapPaneDown,
        /// Moves the focused pane's divider to the left.
        ResizePaneLeft,
        /// Moves the focused pane's divider to the right.
        ResizePaneRight,
        /// Moves the focused pane's divider up.
        ResizePaneUp,
        /// Moves the focused pane's divider down.
        ResizePaneDown,
        /// Restarts the focused notebook's kernel (asks first if a run is in progress).
        RestartKernel,
        /// Ends the focused notebook's kernel (asks first if a run is in progress).
        EndKernel,
        /// Deletes the focused notebook (always asks).
        DeleteNotebook,
        /// Closes the shown view (asks when kernels would be detached).
        CloseView,
        /// Moves the focus to the next region: the sidebar, then each pane.
        NextRegion,
        /// Moves the focus to the previous region.
        PreviousRegion,
        /// Moves the focus to the sidebar.
        FocusSidebar,
        /// Moves the focus to the next control.
        FocusNextControl,
        /// Moves the focus to the previous control.
        FocusPreviousControl,
        /// Moves the focus to the focused pane's clipboard question, else the first one shown
        /// (spec §12.2), which never takes it by itself. It answers nothing; F6 reaches the
        /// questions too.
        AnswerClipboardQuestion,
        /// Asks for a name and creates a workspace with a first view, and shows it.
        NewWorkspace,
        /// Asks for a name and adds an empty view to the shown view's workspace.
        NewView,
        /// Renames the shown view.
        RenameView,
        /// Renames the shown view's workspace.
        RenameWorkspace,
        /// Deletes the shown view's workspace (always asks).
        DeleteWorkspace,
        /// Shows the focused pane's notebook in another view of the workspace as well.
        ShowInView,
        /// Reads the keymap file again (spec §10.6).
        ReloadKeyBindings,
        /// Opens a Markdown file as a runbook in a notebook of its own; nothing runs (spec §3.7).
        OpenRunbook,
        /// Writes the focused notebook as a runbook: its notes and commands (spec §3.7).
        ExportRunbook,
        /// Changes the clipboard setting of the shown view's workspace (spec §10.6, §12.2).
        ClipboardSetting,
        /// Lists the bookmarked runs of the focused notebook (spec §3.4).
        ShowBookmarks,
        /// Opens another window with the whole workbench, showing the view this one shows
        /// (spec §2.2 "one process, many windows", F-032).
        NewWindow,
        /// Moves the focused notebook to a view of its own in a new window (spec §3.9 "move a
        /// surface to another … window"); its kernel keeps running.
        MovePaneToNewWindow,
        /// Shows the focused notebook in another window as well, or in a new one (F-032).
        ShowInWindow,
        /// Closes every window and quits; the windows come back on the next start (spec
        /// §10.4).
        Quit,
    ]
);

actions!(
    sidebar,
    [
        /// Moves the sidebar's cursor up.
        SelectPrevious,
        /// Moves the sidebar's cursor down.
        SelectNext,
        /// Opens the entry under the cursor: shows a view, expands a workspace, reopens a closed
        /// view.
        Activate,
        /// Renames the workspace or view under the cursor.
        Rename,
        /// Closes the view, or deletes the workspace, under the cursor.
        Delete,
        /// Gives the focus back to the shown view.
        Leave,
    ]
);

actions!(
    dialog,
    [
        /// Carries the dialog out (the default button, or the one under the cursor).
        Confirm,
        /// Closes the dialog; nothing happens.
        Cancel,
        /// Moves the cursor to the next control.
        NextControl,
        /// Moves the cursor to the previous control.
        PreviousControl,
        /// Activates the control under the cursor.
        Choose,
    ]
);

/// Binds the keys that move in the sidebar's tree and in a dialog; the commands' keys are the
/// registry's ([`crate::commands`]).
pub fn init(cx: &mut App) {
    let sidebar = Some(SIDEBAR_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("up", SelectPrevious, sidebar),
        KeyBinding::new("down", SelectNext, sidebar),
        KeyBinding::new("enter", Activate, sidebar),
        KeyBinding::new("space", Activate, sidebar),
        KeyBinding::new("f2", Rename, sidebar),
        KeyBinding::new("delete", Delete, sidebar),
        KeyBinding::new("escape", Leave, sidebar),
    ]);
    // Escape and Enter also reach the dialog from its name field (the editor leaves an Escape
    // it has no use for to its owner; its own Enter submits the name). The other keys are the
    // name field's while it has the focus.
    let dialog = Some(DIALOG_CONTEXT);
    let controls = Some("Dialog && !InputEditor");
    cx.bind_keys([
        KeyBinding::new("escape", Cancel, dialog),
        KeyBinding::new("enter", Confirm, dialog),
        KeyBinding::new("tab", NextControl, controls),
        KeyBinding::new("shift-tab", PreviousControl, controls),
        KeyBinding::new("right", NextControl, controls),
        KeyBinding::new("left", PreviousControl, controls),
        KeyBinding::new("down", NextControl, controls),
        KeyBinding::new("up", PreviousControl, controls),
        KeyBinding::new("space", Choose, controls),
    ]);
}

/// A notice at the bottom of the window (spec §3.10 "Close pane": "a toast offers *Undo* and
/// *End kernel*").
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    /// What it says.
    pub text: String,
    /// *Undo* undoes the last layout change of this view.
    pub undo: Option<ViewId>,
    /// *End kernel* ends this kernel.
    pub end_kernel: Option<KernelSessionId>,
}

/// Stable ids of the toast's elements.
pub mod toast_id {
    /// The toast.
    pub const TOAST: &str = "console.toast";
    /// Its *Undo* button.
    pub const UNDO: &str = "console.toast.undo";
    /// Its *End kernel* button.
    pub const END_KERNEL: &str = "console.toast.end-kernel";
    /// Its *Dismiss* button.
    pub const DISMISS: &str = "console.toast.dismiss";
}
