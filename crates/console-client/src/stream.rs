//! Stream messages decoded into the domain's types (spec §7.4): what arrives on
//! [`Client::events`](crate::Client::events) after a subscription.

use console_domain::clipboard::ClipboardRequest;
use console_domain::document::Delta;
use console_domain::ids::{DocumentId, KernelSessionId, RunId};
use console_domain::screen::ScreenUpdate;
use console_protocol::client::{ClipboardSettled, KernelSessionChange, WorkbenchEvent, pb};
use console_protocol::common::ConvertError;
use console_protocol::common::convert::id;

use crate::client::Answer;

/// Which subscription the daemon ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Subscription {
    /// A document's metadata.
    Document(DocumentId),
    /// A run's live screen.
    Screen(RunId),
    /// Kernel session status.
    KernelSessions,
    /// The workbench stream (client protocol 2.3): subscribe again with `resume_after`.
    Workbench,
}

/// Why the daemon ended a subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UnsubscribedReason {
    /// The document or surface was deleted.
    Deleted,
    /// The run finished: its output is now lines to fetch.
    Finished,
    /// The client fell behind what the daemon keeps for it (spec §6.5): subscribe again, with
    /// `resume_after` for a document.
    Overrun,
    /// A reason this build does not know: subscribe again if still wanted.
    Other,
}

/// The daemon ended a subscription (client.md "`unsubscribed`").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Unsubscribed {
    /// The subscription.
    pub subscription: Subscription,
    /// Why.
    pub reason: UnsubscribedReason,
}

/// A stream message, decoded and checked: a received screen update is validated (spec §12.2:
/// rows and cursor within the screen, a bounded title without control characters, valid
/// paths), a delta is the domain's.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamMessage {
    /// A page of a document snapshot, as `console_document_view::DocumentModel::push_page`
    /// takes it (it assembles the pages).
    SnapshotPage(pb::DocumentSnapshotPage),
    /// The next delta of a document.
    Delta(Delta),
    /// A part of a live screen update.
    Screen(ScreenUpdate),
    /// A kernel session's status, and (client protocol 2.3) its last input, for the indicator
    /// "another client typed here" ([`console_protocol::client::LastInput::another_client_typed`],
    /// spec §4.6).
    KernelSession(Box<KernelSessionChange>),
    /// A kernel session the daemon no longer holds: a deleted surface's (client protocol 2.3).
    /// Forget it.
    KernelSessionRemoved(KernelSessionId),
    /// A change of workspaces, views, surfaces, profiles, or workspace settings (client protocol
    /// 2.3, after [`Client::subscribe_workbench`](crate::Client::subscribe_workbench)).
    Workbench(Box<WorkbenchEvent>),
    /// The daemon ended a subscription.
    Unsubscribed(Unsubscribed),
    /// A program asked to write the clipboard (OSC 52, client protocol 2.2; client.md
    /// "Clipboard"): without `ask` this client is the kernel session's one writer and writes
    /// the text; with `ask` it asks the user and answers with
    /// [`Client::decide_clipboard`](crate::Client::decide_clipboard). Keep per kernel session
    /// only the latest question, and drop it when the connection ends. A request without `ask`
    /// is the only time a client writes the clipboard.
    Clipboard(ClipboardRequest),
    /// A client answered the question about a kernel session's writes (`clipboard_settled`):
    /// close the prompt. Nothing is written because of it: the writer, the client that
    /// allowed, gets the writes as requests without `ask`.
    ClipboardSettled(ClipboardSettled),
}

impl StreamMessage {
    /// Decodes a stream message ([`crate::ClientEvent::Stream`]). A message that does not
    /// decode, breaks the domain's rules, or is not a stream message is an error: for a document
    /// the client subscribes again; a screen waits for its next reset.
    pub fn decode(answer: Answer) -> Result<StreamMessage, ConvertError> {
        Ok(match answer {
            Answer::SnapshotPage(page) => StreamMessage::SnapshotPage(page),
            Answer::Delta(delta) => StreamMessage::Delta(delta.try_into()?),
            Answer::Screen(update) => StreamMessage::Screen(update.try_into()?),
            Answer::KernelSessionChanged(changed) => {
                StreamMessage::KernelSession(Box::new(changed.try_into()?))
            }
            Answer::KernelSessionRemoved(removed) => {
                StreamMessage::KernelSessionRemoved(id("kernel_session", &removed.kernel_session)?)
            }
            Answer::WorkbenchEvent(event) => StreamMessage::Workbench(Box::new(event.try_into()?)),
            Answer::Unsubscribed(notice) => StreamMessage::Unsubscribed(unsubscribed(&notice)?),
            Answer::ClipboardRequest(request) => StreamMessage::Clipboard(request.try_into()?),
            Answer::ClipboardSettled(settled) => {
                StreamMessage::ClipboardSettled(settled.try_into()?)
            }
            _ => {
                return Err(ConvertError::Invalid {
                    field: "stream",
                    reason: "not a stream message".into(),
                });
            }
        })
    }
}

fn unsubscribed(notice: &pb::Unsubscribed) -> Result<Unsubscribed, ConvertError> {
    use pb::unsubscribed::Target;
    let subscription = match &notice.target {
        Some(Target::Document(document)) => Subscription::Document(id("document", document)?),
        Some(Target::ScreenRun(run)) => Subscription::Screen(id("screen_run", run)?),
        Some(Target::KernelSessions(_)) => Subscription::KernelSessions,
        Some(Target::Workbench(_)) => Subscription::Workbench,
        None => return Err(ConvertError::Missing("target")),
    };
    let reason = match pb::UnsubscribedReason::try_from(notice.reason) {
        Ok(pb::UnsubscribedReason::Deleted) => UnsubscribedReason::Deleted,
        Ok(pb::UnsubscribedReason::Finished) => UnsubscribedReason::Finished,
        Ok(pb::UnsubscribedReason::Overrun) => UnsubscribedReason::Overrun,
        Ok(pb::UnsubscribedReason::Unspecified) | Err(_) => UnsubscribedReason::Other,
    };
    Ok(Unsubscribed { subscription, reason })
}

#[cfg(test)]
mod tests {
    use console_domain::document::{Document, NewCell};
    use console_domain::ids::{CellId, SurfaceId};
    use console_domain::kernel::TerminalSize;
    use console_domain::screen::{Cursor, ScreenModes};
    use console_protocol::common::{WireId, pb as common_pb};

    use super::*;

    #[test]
    fn stream_messages_decode_into_domain_types() {
        let mut document = Document::new(DocumentId::new(), SurfaceId::new());
        let delta =
            document.insert_cell(CellId::new(), None, NewCell::Command("ls".into())).unwrap();
        let wire = pb::DocumentDelta::try_from(&delta).unwrap();
        assert_eq!(StreamMessage::decode(Answer::Delta(wire)), Ok(StreamMessage::Delta(delta)));

        let run = RunId::new();
        let update = ScreenUpdate {
            run,
            reset: true,
            size: TerminalSize::new(80, 24).unwrap(),
            alternate: true,
            cursor: Cursor::default(),
            modes: ScreenModes::default(),
            title: Some("vim".into()),
            cwd: None,
            rows: Vec::new(),
            more: false,
        };
        let wire = common_pb::ScreenUpdate::from(&update);
        assert_eq!(StreamMessage::decode(Answer::Screen(wire)), Ok(StreamMessage::Screen(update)));

        let notice = pb::Unsubscribed {
            target: Some(pb::unsubscribed::Target::ScreenRun(run.to_wire())),
            reason: pb::UnsubscribedReason::Finished.into(),
        };
        let expected = Unsubscribed {
            subscription: Subscription::Screen(run),
            reason: UnsubscribedReason::Finished,
        };
        assert_eq!(
            StreamMessage::decode(Answer::Unsubscribed(notice)),
            Ok(StreamMessage::Unsubscribed(expected))
        );
        let clipboard = ClipboardRequest {
            kernel_session: console_domain::ids::KernelSessionId::new(),
            surface: SurfaceId::new(),
            write: console_domain::clipboard::ClipboardWrite {
                run: Some(run),
                clipboard: true,
                primary: false,
                text: "copied".into(),
            },
            ask: true,
        };
        let wire = pb::ClipboardRequest::from(&clipboard);
        let settled = ClipboardSettled {
            kernel_session: clipboard.kernel_session,
            verdict: console_domain::clipboard::ClipboardVerdict::Deny,
        };
        assert_eq!(
            StreamMessage::decode(Answer::ClipboardRequest(wire)),
            Ok(StreamMessage::Clipboard(clipboard))
        );
        assert_eq!(
            StreamMessage::decode(Answer::ClipboardSettled((&settled).into())),
            Ok(StreamMessage::ClipboardSettled(settled))
        );
        let newer = pb::Unsubscribed {
            target: Some(pb::unsubscribed::Target::KernelSessions(true)),
            reason: 99,
        };
        assert!(matches!(
            StreamMessage::decode(Answer::Unsubscribed(newer)),
            Ok(StreamMessage::Unsubscribed(Unsubscribed {
                subscription: Subscription::KernelSessions,
                reason: UnsubscribedReason::Other
            }))
        ));
    }

    #[test]
    fn invalid_or_foreign_messages_are_refused() {
        let mut bad = common_pb::ScreenUpdate::from(&ScreenUpdate {
            run: RunId::new(),
            reset: true,
            size: TerminalSize::new(80, 24).unwrap(),
            alternate: false,
            cursor: Cursor::default(),
            modes: ScreenModes::default(),
            title: None,
            cwd: None,
            rows: Vec::new(),
            more: false,
        });
        bad.cursor.as_mut().unwrap().row = 24;
        assert!(StreamMessage::decode(Answer::Screen(bad)).is_err(), "cursor off the screen");
        assert!(StreamMessage::decode(Answer::Done(pb::Done {})).is_err());
        let no_target = pb::Unsubscribed { target: None, reason: 1 };
        assert!(StreamMessage::decode(Answer::Unsubscribed(no_target)).is_err());
    }
}
