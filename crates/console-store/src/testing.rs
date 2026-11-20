//! Fixtures for the crate's unit tests: a stored surface with a live kernel session, and
//! running runs whose output streams take lines.

use std::path::{Path, PathBuf};

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    KernelEvent, KernelLevel, KernelSession, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{Link, LogicalLine, Style, StyleFlags, StyleRun, StyledText};
use console_domain::run::RunOrigin;
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use rusqlite::Connection;

use crate::{KernelSessionRecord, Store};

/// A stored surface, its document, and its live kernel session, as the daemon holds them.
pub(crate) struct Notebook {
    pub(crate) surface: Surface,
    pub(crate) document: Document,
    pub(crate) kernel: KernelSession,
}

pub(crate) fn record(kernel: &KernelSession) -> KernelSessionRecord {
    KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(1),
        ended_at: kernel.state().is_final().then_some(Timestamp(2)),
    }
}

/// Stores a profile, a surface, and a ready Full-level kernel session bound to it.
pub(crate) fn notebook(store: &mut Store) -> Notebook {
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".into(),
        args: Vec::new(),
        cwd: None,
        env_overrides: Vec::new(),
        level: KernelLevel::Full,
    };
    let profile = Profile { id: ProfileId::new(), name: "PowerShell".into(), launch };
    let mut surface =
        Surface::new(SurfaceId::new(), "notes".into(), DocumentId::new(), profile.id).unwrap();
    let mut kernel = KernelSession::new(
        KernelSessionId::new(),
        surface.id,
        profile.launch.clone(),
        TerminalSize::new(80, 24).unwrap(),
    )
    .unwrap();
    kernel.apply(KernelEvent::Hello(KernelLevel::Full)).unwrap();
    let document = Document::new(surface.document, surface.id);

    let mut txn = store.begin().unwrap();
    txn.put_profile(&profile).unwrap();
    txn.insert_surface(&surface).unwrap();
    txn.insert_kernel_session(&record(&kernel)).unwrap();
    let before = surface.revision;
    surface.bind_kernel(&kernel, None).unwrap();
    txn.update_surface(&surface, before).unwrap();
    txn.commit().unwrap();
    Notebook { surface, document, kernel }
}

/// Appends a command cell, queues and starts its run, and stores all of it. Returns the run.
pub(crate) fn start_run(store: &mut Store, notebook: &mut Notebook, text: &str) -> RunId {
    let (cell, run) = (CellId::new(), RunId::new());
    let kernel = notebook.kernel.id();
    let queued =
        notebook.document.append_command(cell, run, kernel, text.into(), RunOrigin::User).unwrap();
    notebook.kernel.submit(run).unwrap();
    assert_eq!(notebook.kernel.dispatch(), Some(run));
    let number = notebook.kernel.run_started(run).unwrap();
    let started = notebook.document.start_run(run, number, Timestamp(10), None, true, 0).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&queued).unwrap();
    txn.apply_delta(&started).unwrap();
    txn.update_kernel_session(&record(&notebook.kernel)).unwrap();
    txn.commit().unwrap();
    run
}

/// Line `index` of stream number `stream`: plain, styled with a link, empty, long, or a
/// continued segment, depending on the index.
pub(crate) fn line(stream: usize, index: u64) -> LogicalLine {
    let text = match index % 6 {
        0 => format!("stream {stream} line {index}"),
        1 => String::new(),
        2 => format!("{index}: {}", "é".repeat((index % 40) as usize)),
        _ => format!("s{stream}/{index} {}", "x".repeat((index * 37 % 300) as usize)),
    };
    let cells = text.chars().count() as u32;
    let styled = if index.is_multiple_of(6) && !text.is_empty() {
        let style = Style { flags: StyleFlags::BOLD, ..Style::default() };
        let len = text.len() as u32;
        StyledText::new(
            text,
            vec![StyleRun { len: 6, style }],
            vec![Link { start: 0, len, uri: format!("https://example.com/{index}") }],
        )
        .unwrap()
    } else {
        StyledText::plain(text).unwrap()
    };
    LogicalLine::segment(styled, cells, index % 7 == 3)
}

/// The database file of a store root.
pub(crate) fn db_path(root: &Path) -> PathBuf {
    root.join("db").join("console.db")
}

/// Every regular file below `dir`.
pub(crate) fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// The chunk files every row references, from an independent connection (the store must be
/// closed): `(path, row's first line, row's line count, row's file length)`.
pub(crate) fn chunk_rows(root: &Path) -> Vec<(PathBuf, u64, u64, u64)> {
    let conn = Connection::open(db_path(root)).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT s.run, s.cell, c.seq, c.first_line, c.lines, c.file_len \
             FROM output_chunks c JOIN output_streams s ON s.id = c.stream",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            let run: Option<[u8; 16]> = row.get(0)?;
            let cell: Option<[u8; 16]> = row.get(1)?;
            let source = match (run, cell) {
                (Some(run), _) => {
                    console_domain::output::OutputSource::Run(RunId::from_bytes(&run).unwrap())
                }
                (None, Some(cell)) => {
                    console_domain::output::OutputSource::Cell(CellId::from_bytes(&cell).unwrap())
                }
                (None, None) => panic!("a stream without a source"),
            };
            let seq: u64 = row.get(2)?;
            Ok((
                crate::output::chunk_path(&root.join("output"), source, seq),
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The decisive invariant (spec §10.2), checked from outside the store: every chunk row has
/// its file, and the prefix of that file the row records (header and whole frames, see
/// `output::chunk`) holds exactly the row's lines from the row's first line.
pub(crate) fn assert_no_row_without_its_chunk(root: &Path) -> usize {
    let rows = chunk_rows(root);
    for (path, first_line, lines, file_len) in &rows {
        let mut bytes = std::fs::read(path)
            .unwrap_or_else(|err| panic!("row of {} has no file: {err}", path.display()));
        assert!(bytes.len() as u64 >= *file_len, "{} is shorter than its row", path.display());
        // A version 1 file is whole and may hold more lines than its row records.
        let whole = bytes.starts_with(&crate::output::chunk::MAGIC_V1);
        if !whole {
            bytes.truncate(*file_len as usize);
        }
        let chunk = crate::output::chunk::Chunk::parse(bytes)
            .unwrap_or_else(|reason| panic!("{} is corrupt: {reason}", path.display()));
        assert_eq!(chunk.first_line(), *first_line, "{}", path.display());
        if whole {
            assert!(chunk.lines() as u64 >= *lines, "{} differs from its row", path.display());
        } else {
            assert_eq!(chunk.lines() as u64, *lines, "{} differs from its row", path.display());
        }
    }
    rows.len()
}

/// After a clean open there is also no chunk file without a row, and no temporary file.
pub(crate) fn assert_chunk_files_match_rows(root: &Path) {
    assert_no_row_without_its_chunk(root);
    let mut referenced: Vec<PathBuf> = chunk_rows(root).into_iter().map(|row| row.0).collect();
    referenced.sort();
    let on_disk: Vec<PathBuf> = files_under(&root.join("output"));
    assert_eq!(on_disk, referenced, "chunk files differ from the chunk rows");
}
