//! The driver's window: Console's input editor ([`InputEditor`]) at the bottom and a live
//! cell's capture ([`LiveInput`]) above it, with a scripted owner in place of the notebook and
//! the daemon (scripted history and completions). Everything observable goes to the journal.

use std::path::PathBuf;
use std::time::Duration;

use console_domain::completion::{
    CompletionItem, CompletionKind, CompletionSource, Completions, KernelCompletion,
};
use console_domain::history::HistoryEntry;
use console_domain::ids::{RunId, SurfaceId};
use console_domain::input::{InputEvent, KeyAction};
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_ui::editor::{self, EditorEvent, HistoryPage, InputEditor, Prompt};
use console_ui::keys::{self, LiveInput, LiveInputEvent};
use gpui::{
    App, Bounds, Context, Entity, Focusable, Render, Subscription, TitlebarOptions, Window,
    WindowBounds, WindowOptions, div, point, prelude::*, px, rgb, size,
};
use serde_json::json;

use crate::journal;

/// The window's title; the driver finds the window by it.
pub(crate) const TITLE: &str = "M1-09 input";

/// History the scripted owner answers with, most recent first.
const HISTORY: &[&str] =
    &["cargo build", "git status", "ls -la", "echo one\necho two", "cargo test", "git status"];

/// Commands the scripted owner completes.
const COMMANDS: &[(&str, &str)] = &[
    ("Get-ChildItem", "Gets the items in one or more locations."),
    ("Get-Checkpoint", "Gets checkpoints of a virtual machine."),
    ("Get-Character", "A command with a long description that the list cuts at its width."),
    ("Get-Command", "Gets all commands."),
    ("Get-Content", "Gets the content of an item."),
    ("git", "The stupid content tracker."),
];

/// Which area has the keyboard focus when the window opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Area {
    Editor,
    Live,
}

impl Area {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Area::Editor => "editor",
            Area::Live => "live",
        }
    }
}

pub(crate) struct AppArgs {
    log: PathBuf,
    focus: Area,
    exit_after: Duration,
}

pub(crate) fn parse_args(args: &[String]) -> Result<AppArgs, String> {
    let mut parsed =
        AppArgs { log: PathBuf::new(), focus: Area::Editor, exit_after: Duration::from_secs(120) };
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let invalid = || format!("invalid value for {flag}: {value}");
        match flag.as_str() {
            "--log" => parsed.log = PathBuf::from(value),
            "--focus" => {
                parsed.focus = match value.as_str() {
                    "editor" => Area::Editor,
                    "live" => Area::Live,
                    _ => return Err(invalid()),
                }
            }
            "--exit-after" => {
                parsed.exit_after = Duration::from_secs(value.parse().map_err(|_| invalid())?)
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    if parsed.log.as_os_str().is_empty() {
        return Err("--log is required".into());
    }
    Ok(parsed)
}

pub(crate) fn run(args: AppArgs) -> Result<(), String> {
    journal::init(&args.log).map_err(|error| format!("cannot create the log: {error}"))?;
    gpui_platform::application().run(move |cx: &mut App| {
        editor::init(cx);
        keys::init(cx);
        // At the top of the 800 × 600 desktop, clear of the taskbar.
        let bounds = Bounds::new(point(px(10.), px(0.)), size(px(780.), px(540.)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            titlebar: Some(TitlebarOptions { title: Some(TITLE.into()), ..Default::default() }),
            focus: true,
            show: true,
            ..Default::default()
        };
        let window = match cx.open_window(options, |window, cx| cx.new(|cx| Bench::new(window, cx)))
        {
            Ok(window) => window,
            Err(error) => {
                journal::write("error", json!({"error": error.to_string()}));
                cx.quit();
                return;
            }
        };
        let focus = args.focus;
        let opened = window.update(cx, |bench, window, cx| {
            let handle = match focus {
                Area::Editor => bench.editor.focus_handle(cx),
                Area::Live => bench.live.focus_handle(cx),
            };
            window.focus(&handle, cx);
            window.activate_window();
            journal::write(
                "ready",
                json!({
                    "pid": std::process::id(),
                    "focus": focus.as_str(),
                    "scale": window.scale_factor(),
                    "klid": crate::layout_id(),
                }),
            );
        });
        if let Err(error) = opened {
            journal::write("error", json!({"error": error.to_string()}));
        }
        cx.activate(true);
        cx.on_keyboard_layout_change(|_| {
            journal::write("layout", json!({"klid": crate::layout_id()}));
        })
        .detach();
        let exit_after = args.exit_after;
        cx.spawn(async move |cx| {
            cx.background_executor().timer(exit_after).await;
            journal::write("exit", json!({"reason": "exit-after"}));
            cx.update(|cx| cx.quit());
        })
        .detach();
    });
    Ok(())
}

/// The scripted owner of the two components.
struct Bench {
    editor: Entity<InputEditor>,
    live: Entity<LiveInput>,
    /// What the live cell received, newest last.
    lines: Vec<String>,
    /// The editor's text and composition last written to the journal.
    editor_state: Option<(String, Option<String>)>,
    /// The live cell's composition last written to the journal.
    live_composition: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl Bench {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let editor = cx.new(InputEditor::new);
        editor.update(cx, |editor, cx| {
            editor.set_prompt(Prompt { kernel: "pwsh".into(), cwd: "C:\\src\\api".into() }, cx);
        });
        let live = cx.new(|cx| LiveInput::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(&editor, window, Self::editor_event),
            cx.subscribe_in(&live, window, Self::live_event),
            // Every change of the editor and of the live cell's composition (an input method
            // composing shows only here).
            cx.observe(&editor, |this, editor, cx| {
                let editor = editor.read(cx);
                let state = (editor.text().to_owned(), editor.composition().map(str::to_owned));
                if this.editor_state.as_ref() != Some(&state) {
                    journal::write(
                        "editor_state",
                        json!({"content": state.0, "composition": state.1}),
                    );
                    this.editor_state = Some(state);
                }
            }),
            cx.observe(&live, |this, live, cx| {
                let composition = live.read(cx).composition().map(str::to_owned);
                if this.live_composition != composition {
                    journal::write("live_state", json!({"composition": composition}));
                    this.live_composition = composition;
                }
            }),
        ];
        Self {
            editor,
            live,
            lines: Vec::new(),
            editor_state: None,
            live_composition: None,
            _subscriptions: subscriptions,
        }
    }

    fn show(&mut self, line: String, cx: &mut Context<Self>) {
        if self.lines.len() == 12 {
            self.lines.remove(0);
        }
        self.lines.push(line);
        cx.notify();
    }

    fn editor_event(
        &mut self,
        editor: &Entity<InputEditor>,
        event: &EditorEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            EditorEvent::Submit(text) => {
                journal::write("submit", json!({"text": text}));
                self.show(format!("submitted {text:?}"), cx);
            }
            EditorEvent::Interrupt => {
                journal::write("interrupt", json!({}));
                self.show("interrupt".into(), cx);
            }
            EditorEvent::DraftChanged => {
                let state = editor.read(cx);
                journal::write(
                    "editor",
                    json!({
                        "content": state.text(),
                        "caret": state.caret(),
                        "completing": state.is_completing(),
                        "search": state.search_query(),
                    }),
                );
            }
            EditorEvent::CompletionRequested { id, request } => {
                journal::write(
                    "completion_request",
                    json!({"id": id, "before": request.before, "after": request.after}),
                );
                // A kernel's items replace the last word before the caret (K-0).
                let word = request.before.rsplit(' ').next().unwrap_or("").to_owned();
                let items: Vec<CompletionItem> = COMMANDS
                    .iter()
                    .filter(|(name, _)| {
                        !word.is_empty() && name.to_lowercase().starts_with(&word.to_lowercase())
                    })
                    .map(|(name, description)| CompletionItem {
                        text: (*name).to_owned(),
                        replace_before: word.len() as u32,
                        replace_after: 0,
                        display: None,
                        description: Some((*description).to_owned()),
                        kind: Some(CompletionKind::Command),
                        source: CompletionSource::Kernel,
                    })
                    .collect();
                let answer =
                    Completions { items, truncated: false, kernel: KernelCompletion::Answered };
                let id = *id;
                let editor = editor.clone();
                // A daemon answers after a round trip: answer on a later turn of the loop.
                cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(Duration::from_millis(30)).await;
                    let _ = editor.update_in(cx, |editor, window, cx| {
                        editor.supply_completions(id, answer, window, cx);
                        let rows = editor.completion_rows().map(|(rows, selected)| {
                            (rows.into_iter().map(|row| row.text).collect::<Vec<_>>(), selected)
                        });
                        journal::write(
                            "completions",
                            json!({"id": id, "text": editor.text(), "rows": rows}),
                        );
                    });
                })
                .detach();
            }
            EditorEvent::HistoryRequested(request) => {
                let search = request.text.as_ref().map(|filter| filter.text.clone());
                journal::write("history_request", json!({"id": request.id, "search": search}));
                // The daemon's filter: `HistoryQuery` semantics, one page.
                let entries: Vec<HistoryEntry> = HISTORY
                    .iter()
                    .filter(|text| request.text.as_ref().is_none_or(|filter| filter.matches(text)))
                    .map(|text| HistoryEntry {
                        run: RunId::new(),
                        text: (*text).to_owned(),
                        surface: SurfaceId::new(),
                        workspace: None,
                        cwd: None,
                        started_at: Some(Timestamp(1)),
                        status: RunStatus::Succeeded,
                    })
                    .collect();
                let id = request.id;
                let editor = editor.clone();
                cx.spawn_in(window, async move |_, cx| {
                    cx.background_executor().timer(Duration::from_millis(10)).await;
                    let _ = editor.update_in(cx, |editor, window, cx| {
                        editor.supply_history(id, HistoryPage { entries, more: false }, window, cx);
                        journal::write(
                            "history",
                            json!({
                                "id": id,
                                "text": editor.text(),
                                "search": editor.search_query(),
                                "match": editor.search_match(),
                            }),
                        );
                    });
                })
                .detach();
            }
        }
    }

    fn live_event(
        &mut self,
        _live: &Entity<LiveInput>,
        event: &LiveInputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            LiveInputEvent::Input(InputEvent::Key(key)) => {
                journal::write(
                    "key_event",
                    json!({"area": "live", "event": crate::key_event_json(key)}),
                );
                if key.action != KeyAction::Release {
                    let name = crate::key_name(key.key);
                    self.show(format!("{:?} {name} {:?}", key.action, key.text), cx);
                }
            }
            LiveInputEvent::Input(InputEvent::Text(text)) => {
                journal::write("text_event", json!({"area": "live", "text": text}));
                self.show(format!("TEXT {text:?}"), cx);
            }
            LiveInputEvent::Input(InputEvent::Focus(focused)) => {
                journal::write("focus_event", json!({"focused": focused}));
            }
            LiveInputEvent::Input(other) => {
                journal::write("input_event", json!({"event": format!("{other:?}")}));
            }
            LiveInputEvent::ReturnToEditor => {
                journal::write("return_to_editor", json!({}));
                self.show("return to the editor".into(), cx);
                window.focus(&self.editor.focus_handle(cx), cx);
            }
            LiveInputEvent::ConfirmPaste(text) => {
                journal::write("confirm_paste", json!({"bytes": text.len()}));
            }
        }
    }
}

impl Render for Bench {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let screen = div()
            .size_full()
            .p(px(6.))
            .flex()
            .flex_col()
            .text_size(px(14.))
            .line_height(px(20.))
            .children(self.lines.iter().cloned().map(|line| div().child(line)));
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x11111b))
            .text_color(rgb(0xcdd6f4))
            .font_family("Consolas")
            .text_size(px(18.))
            .child(div().px(px(8.)).py(px(4.)).child("Live cell (key capture)"))
            .child(
                div()
                    .h(px(300.))
                    .mx(px(8.))
                    .bg(rgb(0x1e1e2e))
                    .border_1()
                    .border_color(rgb(0x45475a))
                    .child(LiveInput::element(&self.live, screen, cx)),
            )
            .child(div().flex_grow(1.))
            .child(div().px(px(8.)).py(px(4.)).child("Input editor"))
            .child(self.editor.clone())
    }
}
