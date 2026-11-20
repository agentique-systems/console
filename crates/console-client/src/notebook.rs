//! Typed requests for a notebook surface, its input editor, and search (spec §3.3, §3.8, §4.6,
//! §4.8, §7.4, §7.6): each one builds its request, sends it with [`Client::request`], and
//! decodes the reply into the domain's types, checked. Stream messages are decoded with
//! [`StreamMessage::decode`](crate::StreamMessage::decode).
//!
//! What follows a subscription arrives on [`Client::events`]; call it before subscribing.

use std::time::Duration;

use console_domain::clipboard::ClipboardVerdict;
use console_domain::completion::{CompletionRequest, Completions};
use console_domain::history::{HistoryEntry, HistoryQuery};
use console_domain::ids::{DocumentId, KernelSessionId, RunId, SurfaceId};
use console_domain::input::{InputEvent, PastePart};
use console_domain::kernel::TerminalSize;
use console_domain::output::{LogicalLine, OutputSize, OutputSource};
use console_domain::run::Run;
use console_domain::search::{SearchPage, SearchRequest};
use console_protocol::client::{ClipboardSettled, Reply, complete_request, pb};
use console_protocol::common::convert::optional_id_bytes;
use console_protocol::common::{ConvertError, ErrorCode, RemoteError, WireId, pb as common_pb};

use crate::client::{Answer, Client, Request};
use crate::error::ClientError;

/// Bytes of pasted text per `paste` part *(tunable)*: well inside a frame (spec §7.2).
pub const PASTE_PART_BYTES: usize = 256 * 1024;

/// The pauses before a paste part refused with `BUSY` is sent again, in turn *(tunable)*:
/// together under 3 s, well within the daemon's paste timeout (5 s, client.md "Paste"), after
/// which it ends the open paste itself.
pub const PASTE_RETRY_PAUSES: [Duration; 8] = [
    Duration::from_millis(10),
    Duration::from_millis(25),
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1000),
];

/// The lines of one `fetch_output` reply (spec §7.4 kind 2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputLines {
    /// The stream.
    pub source: OutputSource,
    /// The index of `lines[0]`: the requested line, or the first line still kept.
    pub first_line: u64,
    /// The lines; fewer than asked for when the stream ends or a frame is full. Immutable: they
    /// may be cached forever under `(source, index)`.
    pub lines: Vec<LogicalLine>,
    /// The stream's size now.
    pub size: OutputSize,
}

/// One page of Console's history (spec §3.3): newest first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    /// The entries.
    pub entries: Vec<HistoryEntry>,
    /// Entries remain after the last one: ask again with its run ID as `after`.
    pub more: bool,
}

/// A request refused on this side, before anything was sent: the daemon would refuse it too.
fn refused(why: impl Into<String>) -> ClientError {
    ClientError::Remote(RemoteError::new(ErrorCode::Unsupported, why.into()))
}

fn unexpected(expected: Reply) -> ClientError {
    ClientError::UnexpectedReply { expected }
}

fn done(answer: Answer) -> Result<(), ClientError> {
    match answer {
        Answer::Done(_) => Ok(()),
        _ => Err(unexpected(Reply::Done)),
    }
}

/// The parts in which `text` is pasted: at most `max` bytes each, cut at character boundaries,
/// the first with `first` and the last with `last` (client.md "Paste"). None for empty text.
#[must_use]
pub fn paste_parts(text: &str, max: usize) -> Vec<PastePart> {
    let mut parts = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let mut cut = rest.len().min(max.max(4));
        while !rest.is_char_boundary(cut) {
            cut -= 1;
        }
        let (part, tail) = rest.split_at(cut);
        parts.push(PastePart { text: part.to_owned(), first: parts.is_empty(), last: false });
        rest = tail;
    }
    if let Some(last) = parts.last_mut() {
        last.last = true;
    }
    parts
}

impl Client {
    // --- documents (spec §7.4 kind 1) ----------------------------------------------------------

    /// Subscribes to a document's metadata, resuming after `resume_after` (the sequence number
    /// of the replica held, from this same daemon instance) when the daemon still keeps the
    /// deltas since. The reply says whether snapshot pages or only deltas follow on
    /// [`Client::events`]; `console_document_view::DocumentModel` takes both.
    pub fn subscribe_document(
        &self,
        document: DocumentId,
        resume_after: Option<u64>,
    ) -> Result<pb::DocumentSubscribed, ClientError> {
        let request = pb::SubscribeDocument { document: document.to_wire(), resume_after };
        match self.request(Request::SubscribeDocument(request))? {
            Answer::DocumentSubscribed(reply) => Ok(reply),
            _ => Err(unexpected(Reply::DocumentSubscribed)),
        }
    }

    /// Ends a document subscription. Messages already on their way still arrive.
    pub fn unsubscribe_document(&self, document: DocumentId) -> Result<(), ClientError> {
        let request = pb::UnsubscribeDocument { document: document.to_wire() };
        done(self.request(Request::UnsubscribeDocument(request))?)
    }

    /// Lines `[first_line, first_line + max_lines)` of an output stream, or fewer (spec §7.4
    /// kind 2): from the first line still kept, cut to one frame, at least one when any is
    /// available from there. `max_lines` 0 lets the daemon choose.
    pub fn fetch_output(
        &self,
        source: OutputSource,
        first_line: u64,
        max_lines: u32,
    ) -> Result<OutputLines, ClientError> {
        let request = pb::FetchOutput { source: Some(source.into()), first_line, max_lines };
        let Answer::OutputLines(reply) = self.request(Request::FetchOutput(request))? else {
            return Err(unexpected(Reply::OutputLines));
        };
        let decode = || -> Result<OutputLines, ConvertError> {
            let missing = |field| ConvertError::Missing(field);
            Ok(OutputLines {
                source: reply.source.ok_or(missing("source"))?.try_into()?,
                first_line: reply.first_line,
                lines: reply.lines.into_iter().map(TryInto::try_into).collect::<Result<_, _>>()?,
                size: reply.size.ok_or(missing("size"))?.try_into()?,
            })
        };
        decode().map_err(ClientError::Malformed)
    }

    /// Appends a command cell with `text` to the document and queues its run on the surface's
    /// live kernel (spec §3.3, §3.6). The run as queued.
    pub fn submit_command(&self, document: DocumentId, text: &str) -> Result<Run, ClientError> {
        let request = pb::SubmitCommand { document: document.to_wire(), text: text.to_owned() };
        match self.request(Request::SubmitCommand(request))? {
            Answer::Run(run) => Run::try_from(run).map_err(ClientError::Malformed),
            _ => Err(unexpected(Reply::Run)),
        }
    }

    /// Interrupts a running run's foreground program (spec §3.10 "Interrupt").
    pub fn interrupt_run(&self, document: DocumentId, run: RunId) -> Result<(), ClientError> {
        let request = pb::InterruptRun { document: document.to_wire(), run: run.to_wire() };
        done(self.request(Request::InterruptRun(request))?)
    }

    // --- live screens (spec §7.4 kind 3) ------------------------------------------------------

    /// Watches the live screen of a running run: a `screen` update with `reset` follows on
    /// [`Client::events`], then changes. `NOT_FOUND` when the run is not running.
    pub fn subscribe_screen(&self, run: RunId) -> Result<(), ClientError> {
        done(self.request(Request::SubscribeScreen(pb::SubscribeScreen { run: run.to_wire() }))?)
    }

    /// Stops watching a run's screen. Updates already on their way still arrive: after
    /// watching again, a client ignores updates until one with `reset`.
    pub fn unsubscribe_screen(&self, run: RunId) -> Result<(), ClientError> {
        let request = pb::UnsubscribeScreen { run: run.to_wire() };
        done(self.request(Request::UnsubscribeScreen(request))?)
    }

    // --- kernel sessions (spec §7.3) -----------------------------------------------------------

    /// Subscribes to kernel session status: every kernel session the daemon holds follows on
    /// [`Client::events`], then changes.
    pub fn subscribe_kernel_sessions(&self) -> Result<(), ClientError> {
        let request = pb::SubscribeKernelSessions {};
        done(self.request(Request::SubscribeKernelSessions(request))?)
    }

    /// Ends the kernel session subscription.
    pub fn unsubscribe_kernel_sessions(&self) -> Result<(), ClientError> {
        let request = pb::UnsubscribeKernelSessions {};
        done(self.request(Request::UnsubscribeKernelSessions(request))?)
    }

    // --- input and size (spec §4.6, §7.6) -------------------------------------------------------

    /// Sends one input event to a running run (spec §4.6) and returns its place in the kernel
    /// session's input order. Checked first ([`InputEvent::validate`]); `BUSY` when the run is
    /// not running, or while another client's paste is open on the session.
    ///
    /// Numbered on the connection's own stream (client protocol 2.1), never repeated: a key
    /// whose answer was lost with the connection is not typed again on the next one, which may
    /// even reach another daemon process. A caller that needs it repeated performs an
    /// [`crate::Operation`] of an [`crate::OperationStream`] instead.
    pub fn input(&self, run: RunId, event: &InputEvent) -> Result<u64, ClientError> {
        event.validate().map_err(|error| refused(format!("invalid input event: {error}")))?;
        let request =
            pb::Input { run: run.to_wire(), event: Some(common_pb::InputEvent::from(event)) };
        match self.request(Request::Input(request))? {
            Answer::InputAccepted(accepted) => Ok(accepted.seq),
            _ => Err(unexpected(Reply::InputAccepted)),
        }
    }

    /// Pastes `text` into a running run: in parts of at most [`PASTE_PART_BYTES`], one after
    /// the other (client.md "Paste"; the session host sanitizes the whole paste and brackets it
    /// when the program asked for bracketed paste, spec §4.6, §12.2). Nothing is sent for empty
    /// text. While the paste is open, other input of this client to the session is refused
    /// (`BUSY`).
    ///
    /// A part after the first that is refused with `BUSY` (the session's input is backed up) is
    /// sent again after a pause, a few times ([`PASTE_RETRY_PAUSES`], well within the daemon's
    /// paste timeout), so that the open paste completes; a refused first part opened nothing
    /// and is not repeated. When a part fails for good, the daemon ends the paste itself.
    pub fn paste(&self, run: RunId, text: &str) -> Result<(), ClientError> {
        for (index, part) in paste_parts(text, PASTE_PART_BYTES).into_iter().enumerate() {
            let event = InputEvent::Paste(part);
            let mut pauses = PASTE_RETRY_PAUSES.iter();
            loop {
                match self.input(run, &event) {
                    Ok(_) => break,
                    Err(error) if index > 0 && error.code() == Some(ErrorCode::Busy) => {
                        match pauses.next() {
                            Some(pause) => std::thread::sleep(*pause),
                            None => return Err(error),
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }

    /// Tells the daemon this client's size for a kernel session's terminal (spec §7.6). The
    /// size authority is the client that most recently claimed it or sent keyboard input; the
    /// daemon applies its size, debounced, clamped to at least 20 × 4. With `claim_authority`
    /// (when the client's pane gets focus) this client becomes the authority. Returns the size
    /// in effect, which other clients render clipped or letterboxed.
    pub fn resize(
        &self,
        kernel_session: KernelSessionId,
        size: TerminalSize,
        claim_authority: bool,
    ) -> Result<TerminalSize, ClientError> {
        let request = pb::Resize {
            kernel_session: kernel_session.to_wire(),
            size: Some(size.into()),
            claim_authority,
        };
        match self.request(Request::Resize(request))? {
            Answer::Size(size) => TerminalSize::try_from(size).map_err(ClientError::Malformed),
            _ => Err(unexpected(Reply::Size)),
        }
    }

    // --- the input editor (spec §3.3, §4.8; client protocol 2.1) --------------------------------

    /// Completions for the editor's text around the cursor in `surface` (spec §4.8). The
    /// daemon answers within `deadline_ms` (0: its default of 150 ms; at most 1,000), with the
    /// kernel's completions when the kernel answered in time and Console's own history and
    /// path completions otherwise. `UNSUPPORTED` without sending on a 2.0 connection.
    pub fn complete(
        &self,
        surface: SurfaceId,
        request: &CompletionRequest,
        deadline_ms: u32,
    ) -> Result<Completions, ClientError> {
        request
            .validate()
            .map_err(|error| refused(format!("invalid completion request: {error}")))?;
        let request = complete_request(surface, request, deadline_ms);
        match self.request(Request::Complete(request))? {
            Answer::Completions(reply) => {
                Completions::try_from(reply).map_err(ClientError::Malformed)
            }
            _ => Err(unexpected(Reply::Completions)),
        }
    }

    /// One page of Console's history (spec §3.3): the entries `query` selects, newest first,
    /// after the entry of run `after` (`None`: from the newest), at most `limit` (0: the
    /// daemon's choice). `UNSUPPORTED` without sending on a 2.0 connection.
    pub fn query_history(
        &self,
        query: &HistoryQuery,
        after: Option<RunId>,
        limit: u32,
    ) -> Result<HistoryPage, ClientError> {
        query.validate().map_err(|error| refused(format!("invalid history query: {error}")))?;
        let mut request = pb::QueryHistory::try_from(query)
            .map_err(|error| refused(format!("invalid history query: {error}")))?;
        request.after = optional_id_bytes(after);
        request.limit = limit;
        let Answer::History(reply) = self.request(Request::QueryHistory(request))? else {
            return Err(unexpected(Reply::History));
        };
        let entries = reply
            .entries
            .into_iter()
            .map(HistoryEntry::try_from)
            .collect::<Result<_, _>>()
            .map_err(ClientError::Malformed)?;
        Ok(HistoryPage { entries, more: reply.more })
    }

    // --- OSC 52 clipboard writes (spec §12.2; client protocol 2.2) ------------------------------

    /// Answers a [`crate::StreamMessage::Clipboard`] that asked: the user's decision on the OSC
    /// 52 writes of `kernel_session` (client.md "Clipboard"). Only an answer to the open question
    /// counts, the first one; a repeat, or an answer while no question is open (a stale prompt),
    /// changes nothing. Returns the verdict in effect, for the prompt; the client writes nothing
    /// because of it: it writes only on [`crate::StreamMessage::ClipboardSettled`] with Allow,
    /// which every asked client gets (the text of the latest request it holds for the kernel
    /// session, unless written already, never older text), or on an allowed request.
    /// `NOT_FOUND` for a kernel session the daemon does not hold or that has ended;
    /// `UNSUPPORTED` without sending on a 2.0 or 2.1 connection.
    pub fn decide_clipboard(
        &self,
        kernel_session: KernelSessionId,
        allow: bool,
    ) -> Result<ClipboardVerdict, ClientError> {
        let request = pb::DecideClipboard { kernel_session: kernel_session.to_wire(), allow };
        match self.request(Request::DecideClipboard(request))? {
            Answer::ClipboardDecided(decided) => ClipboardSettled::try_from(decided)
                .map(|settled| settled.verdict)
                .map_err(ClientError::Malformed),
            _ => Err(unexpected(Reply::ClipboardDecided)),
        }
    }

    // --- search (spec §3.4, §3.8, F-019; client protocol 2.2) -----------------------------------

    /// One page of a search of output (client.md "Search"): the matches of `request` after its
    /// `after`, in the order of [`console_domain::search::SearchPosition`], including output no
    /// client has loaded, checked against the request. Ask again with the page's `next` as
    /// `after` until a page comes without one; a page may hold no match and still have a
    /// `next`. `UNSUPPORTED` without sending on a 2.0 or 2.1 connection.
    pub fn search(&self, request: &SearchRequest) -> Result<SearchPage, ClientError> {
        request.query.validate().map_err(|error| refused(format!("invalid search: {error}")))?;
        let Answer::SearchResults(reply) = self.request(Request::Search(request.into()))? else {
            return Err(unexpected(Reply::SearchResults));
        };
        let page = SearchPage::try_from(reply).map_err(ClientError::Malformed)?;
        page.validate(request.after.as_ref()).map_err(|error| {
            ClientError::Malformed(ConvertError::Invalid {
                field: "search_results",
                reason: error.to_string(),
            })
        })?;
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paste_is_cut_into_ordered_parts_at_character_boundaries() {
        assert!(paste_parts("", 10).is_empty());
        let one = paste_parts("ls -la\n", 100);
        assert_eq!(one, [PastePart { text: "ls -la\n".into(), first: true, last: true }]);

        let text = "é".repeat(10); // 20 bytes
        let parts = paste_parts(&text, 7);
        assert_eq!(parts.iter().map(|p| p.text.as_str()).collect::<String>(), text);
        assert!(parts.iter().all(|p| p.text.len() <= 7 && !p.text.is_empty()));
        assert!(parts[0].first && !parts[0].last);
        assert!(parts[1..].iter().all(|p| !p.first));
        assert!(parts.last().is_some_and(|p| p.last));
        assert_eq!(parts.iter().filter(|p| p.last).count(), 1);
        for part in &parts {
            assert_eq!(InputEvent::Paste(part.clone()).validate(), Ok(()));
        }
    }
}
