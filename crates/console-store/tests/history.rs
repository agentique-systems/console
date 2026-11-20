//! Console's command history (spec §3.3, §4.8) and the output size arithmetic the daemon shares
//! with the writer (spec §7.4 kind 1).

mod common;

use std::path::PathBuf;

use anyhow::Result;
use common::{line, notebook, start_run};
use console_domain::env::EnvPath;
use console_domain::ids::{RunId, WorkspaceId};
use console_domain::kernel::{KernelEvent, KernelExit};
use console_domain::output::OutputSource;
use console_domain::run::RunStatus;
use console_domain::time::Timestamp;
use console_store::history::{HistoryPageQuery, MAX_HISTORY_PAGE};
use console_store::{
    HistoryEntry, HistoryQuery, KernelSessionRecord, NewHistoryEntry, Store, StoreError,
    StreamSize, TextMatch,
};
use tempfile::TempDir;

fn open() -> (TempDir, PathBuf, Store) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("store");
    let store = Store::open(&root).unwrap();
    (dir, root, store)
}

fn host(path: &str) -> EnvPath {
    EnvPath::Host(PathBuf::from(path))
}

fn texts(entries: &[HistoryEntry]) -> Vec<&str> {
    entries.iter().map(|entry| entry.text.as_str()).collect()
}

#[test]
fn every_submitted_command_is_kept_with_its_outcome_and_survives_a_reopen() -> Result<()> {
    let (_dir, root, mut store) = open();
    let nb = notebook(&mut store);
    let workspace = WorkspaceId::new();
    let (first, second) = (RunId::new(), RunId::new());
    let mut txn = store.begin()?;
    for (run, text, at) in [(first, "git status", 10), (second, "cargo test", 20)] {
        txn.add_history(&NewHistoryEntry {
            run,
            surface: nb.surface.id,
            workspace: Some(workspace),
            text: text.into(),
            cwd: Some(host("C:\\src")),
            submitted_at: Timestamp(at),
        })?;
    }
    txn.history_started(first, Some(&host("C:\\src\\api")), Timestamp(11))?;
    txn.history_finished(first, RunStatus::Failed(101), Timestamp(12))?;
    // Unknown runs (pruned entries) change nothing.
    txn.history_finished(RunId::new(), RunStatus::Succeeded, Timestamp(13))?;
    txn.commit()?;
    drop(store);

    let store = Store::open(&root)?;
    let all = store.history(&HistoryQuery::default())?;
    assert_eq!(texts(&all), ["cargo test", "git status"], "newest first");
    let done = store.history_entry(first)?.expect("kept");
    assert_eq!(done.status, RunStatus::Failed(101));
    assert_eq!(done.cwd, Some(host("C:\\src\\api")), "the cwd the run started in");
    assert_eq!((done.started_at, done.ended_at), (Some(Timestamp(11)), Some(Timestamp(12))));
    assert_eq!(done.workspace, Some(workspace));
    let queued = store.history_entry(second)?.expect("kept");
    assert_eq!(
        (queued.status, queued.started_at, queued.cwd),
        (RunStatus::Queued, None, Some(host("C:\\src")))
    );
    assert!(all[0].id > all[1].id, "IDs follow submission order");
    Ok(())
}

#[test]
fn queries_filter_by_workspace_directory_and_text_and_page_backwards() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let nb = notebook(&mut store);
    let (mine, theirs) = (WorkspaceId::new(), WorkspaceId::new());
    let wsl = EnvPath::Wsl { distro: "Ubuntu".into(), path: "/src".into() };
    let rows = [
        (mine, "git status", host("/src")),
        (mine, "git log --oneline", host("/src")),
        (theirs, "git status", host("/srv")),
        (mine, "cargo build 100%_done", wsl.clone()),
        (mine, "echo git", host("/src")),
    ];
    let mut txn = store.begin()?;
    for (n, (workspace, text, cwd)) in rows.iter().enumerate() {
        txn.add_history(&NewHistoryEntry {
            run: RunId::new(),
            surface: nb.surface.id,
            workspace: Some(*workspace),
            text: (*text).into(),
            cwd: Some(cwd.clone()),
            submitted_at: Timestamp(n as u64),
        })?;
    }
    txn.commit()?;

    let query = |q: HistoryQuery| store.history(&q).unwrap();
    let prefix = |text: &str| Some(TextMatch::Prefix(text.into()));
    let substring = |text: &str| Some(TextMatch::Substring(text.into()));
    assert_eq!(
        texts(&query(HistoryQuery { workspace: Some(theirs), ..Default::default() })),
        ["git status"]
    );
    assert_eq!(
        texts(&query(HistoryQuery { text: prefix("git"), ..Default::default() })),
        ["git status", "git log --oneline", "git status"]
    );
    assert_eq!(
        texts(&query(HistoryQuery {
            text: substring("git"),
            workspace: Some(mine),
            cwd: Some(host("/src")),
            ..Default::default()
        })),
        ["echo git", "git log --oneline", "git status"]
    );
    // A WSL path is not the host path with the same text (spec §13.4).
    assert_eq!(
        texts(&query(HistoryQuery { cwd: Some(wsl), ..Default::default() })),
        ["cargo build 100%_done"]
    );
    assert!(query(HistoryQuery { cwd: Some(host("/src/")), ..Default::default() }).is_empty());
    // Text is matched exactly: `%` and `_` are no wildcards.
    assert_eq!(
        texts(&query(HistoryQuery { text: substring("%_"), ..Default::default() })),
        ["cargo build 100%_done"]
    );
    assert!(query(HistoryQuery { text: substring("1_0"), ..Default::default() }).is_empty());

    // Paging: two at a time, older pages through `before`.
    let first = query(HistoryQuery { limit: 2, ..Default::default() });
    assert_eq!(texts(&first), ["echo git", "cargo build 100%_done"]);
    let next = query(HistoryQuery { limit: 2, before: Some(first[1].id), ..Default::default() });
    assert_eq!(texts(&next), ["git status", "git log --oneline"]);
    assert_eq!(MAX_HISTORY_PAGE, 1_000);
    Ok(())
}

#[test]
fn a_client_page_filters_in_the_store_ignores_ascii_case_and_continues_by_comparison() -> Result<()>
{
    let (_dir, _root, mut store) = open();
    let nb = notebook(&mut store);
    let texts_in = ["Git Status", "GIT log", "gitk", "echo ÉCOLE git", "école 100%_done"];
    let mut runs = Vec::new();
    let mut txn = store.begin()?;
    for (n, text) in texts_in.iter().enumerate() {
        let run = RunId::new();
        runs.push(run);
        txn.add_history(&NewHistoryEntry {
            run,
            surface: nb.surface.id,
            workspace: None,
            text: (*text).into(),
            cwd: None,
            submitted_at: Timestamp(n as u64),
        })?;
    }
    txn.commit()?;
    let page = |q: HistoryPageQuery| store.history_page(&q).unwrap();
    let text = |mode: fn(String) -> TextMatch, t: &str| Some(mode(t.into()));
    // ASCII letters fold; other characters match only themselves; `%` and `_` are literal.
    let found = page(HistoryPageQuery {
        text: text(TextMatch::Prefix, "git"),
        ignore_case: true,
        ..Default::default()
    });
    assert_eq!(texts(&found), ["gitk", "GIT log", "Git Status"]);
    let exact =
        page(HistoryPageQuery { text: text(TextMatch::Prefix, "git"), ..Default::default() });
    assert_eq!(texts(&exact), ["gitk"]);
    let accented = page(HistoryPageQuery {
        text: text(TextMatch::Substring, "école"),
        ignore_case: true,
        ..Default::default()
    });
    assert_eq!(texts(&accented), ["école 100%_done"], "É is not é");
    let literal = page(HistoryPageQuery {
        text: text(TextMatch::Substring, "0%_D"),
        ignore_case: true,
        ..Default::default()
    });
    assert_eq!(texts(&literal), ["école 100%_done"]);
    assert!(
        page(HistoryPageQuery {
            text: text(TextMatch::Substring, "1_0"),
            ignore_case: true,
            ..Default::default()
        })
        .is_empty()
    );

    // Pages continue below `after` by run ID, even when its entry is gone.
    let first = page(HistoryPageQuery { limit: 2, ..Default::default() });
    assert_eq!(first.iter().map(|e| e.run).collect::<Vec<_>>(), [runs[4], runs[3]]);
    let mut txn = store.begin()?;
    txn.prune_history(1, u64::MAX)?;
    txn.commit()?;
    let mut txn = store.begin()?;
    txn.add_history(&NewHistoryEntry {
        run: runs[2],
        surface: nb.surface.id,
        workspace: None,
        text: "gitk".into(),
        cwd: None,
        submitted_at: Timestamp(9),
    })?;
    txn.commit()?;
    // Now only runs[4] (newest) and runs[2] (added again) are left; `after` names runs[3].
    let next =
        store.history_page(&HistoryPageQuery { after: Some(runs[3]), ..Default::default() })?;
    assert_eq!(next.iter().map(|e| e.run).collect::<Vec<_>>(), [runs[2]]);
    Ok(())
}

#[test]
fn the_history_is_bounded_oldest_first_and_goes_with_its_surface() -> Result<()> {
    let (_dir, _root, mut store) = open();
    let nb = notebook(&mut store);
    let other = notebook(&mut store);
    let mut txn = store.begin()?;
    for n in 0..10u64 {
        let surface = if n % 2 == 0 { nb.surface.id } else { other.surface.id };
        txn.add_history(&NewHistoryEntry {
            run: RunId::new(),
            surface,
            workspace: None,
            text: format!("command {n:02} {}", "x".repeat(100)),
            cwd: None,
            submitted_at: Timestamp(n),
        })?;
    }
    txn.commit()?;
    // Bounds below the content: four entries, then 250 bytes (entries are 111 bytes each).
    let mut txn = store.begin()?;
    txn.prune_history(4, u64::MAX)?;
    txn.commit()?;
    let kept = store.history(&HistoryQuery::default())?;
    assert_eq!(kept.len(), 4);
    assert!(texts(&kept)[3].starts_with("command 06"), "the oldest went first");
    let mut txn = store.begin()?;
    txn.prune_history(u64::MAX, 250)?;
    txn.commit()?;
    let kept = store.history(&HistoryQuery::default())?;
    assert_eq!(kept.len(), 2, "the byte bound holds too, removing no more than needed");
    assert!(texts(&kept)[1].starts_with("command 08"));

    // Deleting a surface deletes its history (spec §3.10). Its kernel session must have ended.
    let mut ended = other.kernel.clone();
    ended.apply(KernelEvent::Exited(KernelExit::Code(0)))?;
    let mut txn = store.begin()?;
    let record: KernelSessionRecord = common::record(&ended);
    assert!(record.ended_at.is_some());
    txn.update_kernel_session(&record)?;
    txn.delete_surface(other.surface.id, other.surface.revision)?;
    txn.commit()?;
    let left = store.history(&HistoryQuery::default())?;
    assert!(left.iter().all(|entry| entry.surface == nb.surface.id), "{left:?}");
    assert_eq!(left.len(), 1);
    Ok(())
}

#[test]
fn a_history_entry_never_changes_what_was_submitted() -> Result<()> {
    let (_dir, root, mut store) = open();
    let nb = notebook(&mut store);
    let run = RunId::new();
    let mut txn = store.begin()?;
    txn.add_history(&NewHistoryEntry {
        run,
        surface: nb.surface.id,
        workspace: None,
        text: "ls".into(),
        cwd: None,
        submitted_at: Timestamp(1),
    })?;
    txn.commit()?;
    drop(store);
    let conn = common::connection(&root);
    let err = conn.execute("UPDATE history SET text = 'rm -rf /' WHERE run = ?1", [run.to_bytes()]);
    assert!(err.is_err(), "the database refuses it");
    // A second entry for the same run is refused too.
    drop(conn);
    let mut store = Store::open(&root)?;
    let mut txn = store.begin()?;
    let again = txn.add_history(&NewHistoryEntry {
        run,
        surface: nb.surface.id,
        workspace: None,
        text: "ls".into(),
        cwd: None,
        submitted_at: Timestamp(2),
    });
    assert!(matches!(again, Err(StoreError::Constraint { .. })), "{again:?}");
    Ok(())
}

/// The daemon counts what the lines it hands to a writer add to a stream's size
/// (`StreamSize`), and the publish arrives at the same size; a stream continued after a reopen
/// starts from the stored size and its open line's width.
#[test]
fn the_size_the_daemon_counts_is_the_size_a_publish_makes_durable() -> Result<()> {
    let (_dir, root, mut store) = open();
    let mut nb = notebook(&mut store);
    let run = start_run(&mut store, &mut nb, "flood");
    let source = OutputSource::Run(run);
    let lines: Vec<_> = (0..300).map(|i| line(0, i)).collect();
    let mut counted = store.stream_size(source)?;
    assert_eq!(counted, StreamSize::default());

    // Resent lines are skipped; a gap is refused.
    assert_eq!(counted.append(0, &lines[..120])?, 120);
    assert_eq!(counted.append(100, &lines[100..200])?, 80);
    assert!(matches!(counted.append(250, &lines[250..]), Err(StoreError::OutputGap { .. })));
    let mut writer = store.output_writer(source)?;
    writer.append(0, &lines[..200])?;
    assert_eq!(writer.projected(), counted);
    let mut txn = store.begin()?;
    let published = txn.publish(&mut writer)?;
    txn.commit()?;
    assert_eq!(published, counted.size());
    assert!(counted.open_cells().is_some(), "line 199 continues: the fixture covers it");
    drop(writer);
    drop(store);

    let store = Store::open(&root)?;
    let stored = store.stream_size(source)?;
    assert_eq!(stored, counted, "including the width of a continued last line");
    let mut continued = stored;
    continued.append(200, &lines[200..])?;
    let mut writer = store.output_writer(source)?;
    writer.append(200, &lines[200..])?;
    assert_eq!(writer.projected(), continued);
    Ok(())
}
