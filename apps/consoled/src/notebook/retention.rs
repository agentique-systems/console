//! Retention (spec §10.3): output that the store removed to keep its disk budgets reaches the
//! documents.
//!
//! The store enforces the budgets itself, in the transaction that publishes output
//! (`console_store::Txn::enforce_budgets`, called by the store thread, `crate::storage`), and
//! reports what it removed. The documents learn it here, one `remove_output_by` delta per stream
//! with the reason (clients see `first_line` advance: "earlier output removed", or "output
//! removed by retention" once nothing is left; client 2.3 `OutputSize.removed`, which the store
//! records too), and a stream that still takes lines counts from its new
//! first line, so that its next size delta keeps the removed lines removed.
//!
//! The deltas only tell; the store holds the removal already (output sizes in deltas are not
//! what the store keeps). The notebook is ahead of the store, so a report may name output
//! that is gone from the document meanwhile (a deleted cell) or was removed further by a clear:
//! nothing is planned for it.

use console_domain::output::{OutputRemoval, OutputSource};
use console_store::Pruned;

use super::{Notebook, Plan};

impl Notebook {
    /// The store removed the output `pruned` names to keep its budgets: the documents say so.
    pub fn output_pruned(&mut self, pruned: &[Pruned]) -> Plan {
        let mut plan = Plan::default();
        for p in pruned {
            let Some(document) = self.documents.get(&p.document) else { continue };
            let kept_from = match p.source {
                OutputSource::Run(run) => document.run(run).map(|run| run.output.first_line),
                OutputSource::Cell(cell) => {
                    document.cell(cell).and_then(|cell| cell.output()).map(|o| o.output.first_line)
                }
            };
            if kept_from.is_none() {
                continue;
            }
            self.stream_pruned(p.source, p.first_line);
            if kept_from.is_some_and(|first| first >= p.first_line) {
                continue;
            }
            let removed = self.change_document(&mut plan, p.document, |doc| {
                doc.remove_output_by(p.source, p.first_line, OutputRemoval::Retention)
            });
            if let Err(error) = removed {
                tracing::warn!(source = ?p.source, %error, "removed output could not be shown");
            }
        }
        plan
    }
}

#[cfg(test)]
mod tests {
    use console_domain::document::DocumentChange;
    use console_domain::env::ExecEnv;
    use console_domain::ids::{DocumentId, ProfileId, SurfaceId};
    use console_domain::kernel::{KernelLevel, LaunchSpec, Profile, TerminalSize};
    use console_domain::output::{LogicalLine, OutputSize, StyledText};
    use console_domain::time::Timestamp;
    use console_domain::workspace::Surface;
    use console_protocol::host::{HostEvent, HostStatus, OutputStream};

    use console_domain::document::Document;

    use super::*;
    use crate::notebook::{Now, Tunables};
    use crate::storage::{Step, Write};

    fn at(ms: u64) -> Now {
        Now { wall: Timestamp(ms), mono: tokio::time::Instant::now() }
    }

    fn line(text: &str) -> LogicalLine {
        LogicalLine::segment(
            StyledText::plain(text).expect("plain text"),
            text.chars().count() as u32,
            false,
        )
    }

    fn deltas(plan: &Plan) -> Vec<&console_domain::document::Delta> {
        plan.steps()
            .iter()
            .filter_map(|step| match step {
                Step::Commit(commit) => Some(commit.writes.iter()),
                _ => None,
            })
            .flatten()
            .filter_map(|write| match write {
                Write::Delta(delta) => Some(delta),
                _ => None,
            })
            .collect()
    }

    fn expected(plan: &Plan) -> Vec<(OutputSource, OutputSize)> {
        plan.steps()
            .iter()
            .filter_map(|step| match step {
                Step::Commit(commit) => Some(commit.expect.iter().copied()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// A notebook whose surface runs a Raw kernel with ten lines of output in its one run.
    fn running() -> (Notebook, DocumentId, console_domain::ids::KernelSessionId, OutputSource) {
        let mut notebook = Notebook::new(Tunables::default());
        let launch = LaunchSpec {
            env: ExecEnv::Host,
            program: "kernel".into(),
            args: Vec::new(),
            cwd: None,
            env_overrides: Vec::new(),
            level: KernelLevel::Raw,
        };
        let profile = Profile { id: ProfileId::new(), name: "Shell".into(), launch };
        let surface = Surface::new(SurfaceId::new(), "Shell".into(), DocumentId::new(), profile.id)
            .expect("a valid surface");
        notebook.profiles.insert(profile.id, profile);
        let document = surface.document;
        notebook.documents.insert(document, Document::new(document, surface.id));
        let surface_id = surface.id;
        notebook.surfaces.insert(surface_id, surface);
        let size = TerminalSize::new(80, 24).expect("a valid size");
        let (info, _) = notebook.start_kernel(surface_id, size, None, at(1)).expect("started");
        let kernel = info.id;
        let status = HostStatus {
            kernel_session: kernel,
            launched: false,
            next_seq: 1,
            size,
            run: None,
            last_input_seq: 0,
        };
        notebook.host_connected(kernel, &status, console_protocol::host::V1_2, at(2));
        let run = notebook.live(kernel).raw_run().expect("the run of a Raw kernel");
        let started =
            HostEvent::RunStarted { run, at: Timestamp(3), cwd: None, type_ahead_discarded: 0 };
        notebook.host_event(kernel, 1, started, 0, at(3));
        let lines: Vec<LogicalLine> = (0..10).map(|i| line(&format!("line {i}"))).collect();
        let output = HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 0,
            lines,
            at: Timestamp(4),
        };
        notebook.host_event(kernel, 2, output, 100, at(4));
        // The flush: the document now holds the ten lines.
        notebook
            .tick(kernel, Now { mono: at(5).mono + std::time::Duration::from_secs(2), ..at(5) });
        (notebook, document, kernel, OutputSource::Run(run))
    }

    #[test]
    fn removed_output_reaches_the_document_and_the_next_sizes() {
        let (mut notebook, document, kernel, source) = running();
        let OutputSource::Run(run) = source else { unreachable!("a run's stream") };
        assert_eq!(notebook.document(document).unwrap().run(run).unwrap().output.lines, 10);

        let pruned = [Pruned { document, source, first_line: 6 }];
        let plan = notebook.output_pruned(&pruned);
        let changes: Vec<&DocumentChange> =
            deltas(&plan).into_iter().flat_map(|delta| delta.changes.iter()).collect();
        assert!(
            matches!(changes[..], [DocumentChange::RunUpdated(r)] if r.output.first_line == 6),
            "{changes:?}"
        );
        let output = notebook.document(document).unwrap().run(run).unwrap().output;
        assert_eq!((output.first_line, output.lines), (6, 10));
        assert_eq!(notebook.counted(kernel, source).unwrap().size().first_line, 6);

        // The next lines' size delta keeps the removed lines removed.
        let more = HostEvent::Output {
            stream: OutputStream::Run(run),
            first_line: 10,
            lines: vec![line("eleven")],
            at: Timestamp(6),
        };
        notebook.host_event(kernel, 3, more, 10, at(6));
        let plan = notebook
            .tick(kernel, Now { mono: at(7).mono + std::time::Duration::from_secs(2), ..at(7) });
        let grown = expected(&plan);
        assert_eq!(grown.len(), 1);
        assert_eq!((grown[0].1.first_line, grown[0].1.lines), (6, 11));
        let output = notebook.document(document).unwrap().run(run).unwrap().output;
        assert_eq!((output.first_line, output.lines), (6, 11));

        // A report that is behind the document plans nothing.
        assert!(notebook.output_pruned(&[Pruned { document, source, first_line: 4 }]).is_empty());
        let gone = Pruned { document: DocumentId::new(), source, first_line: 8 };
        assert!(notebook.output_pruned(&[gone]).is_empty());
    }
}
