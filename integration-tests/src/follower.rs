//! A client that keeps a replica of one document and of the live screens it watches, from what
//! arrives on its events (spec §7.4, §7.6), with the keys the end-to-end scenarios of spec §18
//! type.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use console_client::{
    Client, ClientEvent, EventReceiver, StreamMessage, Subscription, UnsubscribedReason,
};
use console_domain::document::Document;
use console_domain::ids::{DocumentId, RunId};
use console_domain::input::{InputEvent, Key, KeyAction, KeyEvent, Modifiers, NamedKey};
use console_domain::output::OutputSource;
use console_domain::run::{Run, RunStatus};
use console_domain::screen::{Screen, ScreenUpdate};
use console_protocol::client::SnapshotAssembler;

/// A client with a replica of one document and of the screens it watches.
pub struct Follower {
    client: Client,
    events: EventReceiver,
    document: Option<Document>,
    pages: Option<SnapshotAssembler>,
    screens: BTreeMap<RunId, Screen>,
}

impl Follower {
    /// A follower over `client`; it replicates nothing until [`Follower::subscribe`].
    #[must_use]
    pub fn new(client: Client) -> Self {
        let events = client.events();
        Self { client, events, document: None, pages: None, screens: BTreeMap::new() }
    }

    /// The client, for requests.
    #[must_use]
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Subscribes to `document` and waits for its snapshot.
    pub fn subscribe(&mut self, document: DocumentId) -> anyhow::Result<()> {
        let reply = self.client.subscribe_document(document, None)?;
        ensure!(reply.snapshot, "a first subscription is answered with a snapshot");
        self.pages = Some(SnapshotAssembler::new());
        self.until("the document's snapshot", Duration::from_secs(20), |f| f.document.is_some())
    }

    /// The replica of the document.
    pub fn document(&self) -> anyhow::Result<&Document> {
        self.document.as_ref().context("no document replica")
    }

    /// The replica's record of `run`.
    #[must_use]
    pub fn run(&self, run: RunId) -> Option<&Run> {
        self.document.as_ref()?.run(run)
    }

    /// The status of `run` in the replica.
    #[must_use]
    pub fn status(&self, run: RunId) -> Option<RunStatus> {
        self.run(run).map(|run| run.status)
    }

    /// The rows of the watched screen of `run`, joined by newlines.
    #[must_use]
    pub fn screen_text(&self, run: RunId) -> String {
        self.screens.get(&run).map_or_else(String::new, |screen| {
            screen.rows().iter().map(|row| row.text.text()).collect::<Vec<_>>().join("\n")
        })
    }

    /// The watched screen of `run`.
    #[must_use]
    pub fn screen(&self, run: RunId) -> Option<&Screen> {
        self.screens.get(&run)
    }

    /// Watches the live screen of `run`.
    pub fn watch(&mut self, run: RunId) -> anyhow::Result<()> {
        self.client.subscribe_screen(run)?;
        Ok(())
    }

    /// Applies what arrives until `done` holds, at most `limit`.
    pub fn until(
        &mut self,
        what: &str,
        limit: Duration,
        done: impl Fn(&Self) -> bool,
    ) -> anyhow::Result<()> {
        let deadline = Instant::now() + limit;
        while !done(self) {
            let left = deadline.saturating_duration_since(Instant::now());
            ensure!(!left.is_zero(), "{what}: not within {limit:?}\n{}", self.describe());
            match self.events.recv_timeout(left.min(Duration::from_millis(200))) {
                Ok(ClientEvent::Stream(body)) => self.apply(StreamMessage::decode(*body)?)?,
                Ok(ClientEvent::Disconnected(reason)) => bail!("{what}: disconnected: {reason:?}"),
                Err(_) => {}
            }
        }
        Ok(())
    }

    /// Waits until `run` has finished and returns its record.
    pub fn finished(&mut self, run: RunId, limit: Duration) -> anyhow::Result<Run> {
        self.until("the run to finish", limit, |f| {
            f.status(run).is_some_and(RunStatus::is_finished)
        })?;
        Ok(self.run(run).context("the run is in the replica")?.clone())
    }

    /// Applies what arrives for `window`.
    pub fn pump(&mut self, window: Duration) {
        let deadline = Instant::now() + window;
        // Only the window's end ends the wait; a disconnect is reported by the next check.
        let _ = self
            .until("the window", window + Duration::from_secs(1), |_| Instant::now() >= deadline);
    }

    /// What the replica holds, for a failure message: the runs and the watched screens.
    fn describe(&self) -> String {
        let mut text = String::new();
        if let Some(document) = &self.document {
            for run in document.runs() {
                text.push_str(&format!(
                    "run {} {:?} {:?}\n",
                    run.id, run.status, run.submitted_text
                ));
            }
        }
        for (run, screen) in &self.screens {
            text.push_str(&format!(
                "screen of {run} (alternate {}):\n{}\n",
                screen.alternate(),
                self.screen_text(*run)
            ));
        }
        text
    }

    fn apply(&mut self, message: StreamMessage) -> anyhow::Result<()> {
        match message {
            StreamMessage::SnapshotPage(page) => {
                let pages = self.pages.as_mut().context("a page without a subscription")?;
                if let Some(snapshot) = pages.push(page)? {
                    self.document = Some(Document::from_snapshot(snapshot)?);
                    self.pages = None;
                }
            }
            StreamMessage::Delta(delta) => {
                let document = self.document.as_mut().context("a delta without a document")?;
                document.apply(&delta)?;
            }
            StreamMessage::Screen(update) => self.screen_update(&update)?,
            StreamMessage::Unsubscribed(notice) => {
                if let Subscription::Screen(_) = notice.subscription {
                    ensure!(notice.reason == UnsubscribedReason::Finished, "{notice:?}");
                }
            }
            StreamMessage::KernelSession(_)
            | StreamMessage::KernelSessionRemoved(_)
            | StreamMessage::Workbench(_)
            | StreamMessage::Clipboard(_)
            | StreamMessage::ClipboardSettled(_) => {}
        }
        Ok(())
    }

    fn screen_update(&mut self, update: &ScreenUpdate) -> anyhow::Result<()> {
        if update.reset {
            self.screens.insert(update.run, Screen::new(update.size));
        }
        let screen = self.screens.get_mut(&update.run).context("a change before the reset")?;
        screen.apply(update)?;
        Ok(())
    }

    /// The finished output of `run`, one string per stored line.
    pub fn output(&self, run: RunId) -> anyhow::Result<Vec<String>> {
        output_of(&self.client, run)
    }
}

/// The stored lines of `run`'s output, fetched from the daemon in pages.
pub fn output_of(client: &Client, run: RunId) -> anyhow::Result<Vec<String>> {
    let mut all = Vec::new();
    let mut next = 0;
    loop {
        let page = client.fetch_output(OutputSource::Run(run), next, 0)?;
        if page.lines.is_empty() {
            return Ok(all);
        }
        next = page.first_line + page.lines.len() as u64;
        all.extend(page.lines.iter().map(|line| line.text.text().to_owned()));
        if next >= page.size.lines {
            return Ok(all);
        }
    }
}

/// A key press of a character key without modifiers.
#[must_use]
pub fn char_key(c: char) -> InputEvent {
    key(Key::Char(c), Modifiers::empty(), c.to_string())
}

/// A press of a named key.
#[must_use]
pub fn named_key(named: NamedKey) -> InputEvent {
    key(Key::Named(named), Modifiers::empty(), String::new())
}

/// Control and a letter (`ctrl('c')` is Ctrl-C).
#[must_use]
pub fn ctrl(c: char) -> InputEvent {
    key(Key::Char(c), Modifiers::CTRL_LEFT, String::new())
}

fn key(key: Key, modifiers: Modifiers, text: String) -> InputEvent {
    InputEvent::Key(KeyEvent {
        key,
        action: KeyAction::Press,
        modifiers,
        text,
        physical: None,
        shifted: None,
        windows_vk: None,
    })
}

/// Types `text` into `run` one key at a time: a character key per character, Enter for `\n`.
pub fn type_text(client: &Client, run: RunId, text: &str) -> anyhow::Result<()> {
    for c in text.chars() {
        let event = if c == '\n' { named_key(NamedKey::Enter) } else { char_key(c) };
        client.input(run, &event)?;
    }
    Ok(())
}
