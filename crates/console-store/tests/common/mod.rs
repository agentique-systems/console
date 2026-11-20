//! Helpers shared by the store's integration tests. The inspection helpers look at the store
//! from the outside: their own SQLite connection and plain file reads, never the code under
//! test. The notebook fixtures drive the store through its public API the way the daemon does.

#![allow(dead_code, reason = "each test binary uses a different subset")]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use console_domain::document::Document;
use console_domain::env::ExecEnv;
use console_domain::ids::{CellId, DocumentId, KernelSessionId, ProfileId, RunId, SurfaceId};
use console_domain::kernel::{
    KernelEvent, KernelLevel, KernelSession, LaunchSpec, Profile, TerminalSize,
};
use console_domain::output::{
    Color, Link, LogicalLine, OutputSize, OutputSource, Style, StyleFlags, StyleRun, StyledText,
};
use console_domain::run::RunOrigin;
use console_domain::time::Timestamp;
use console_domain::workspace::Surface;
use console_store::rusqlite::Connection;
use console_store::{BlobId, KernelSessionRecord, Store};

/// Database file under a store root.
pub fn db_path(root: &Path) -> PathBuf {
    root.join("db").join("console.db")
}

/// Where the store keeps the file of `id`.
pub fn blob_file(root: &Path, id: &BlobId) -> PathBuf {
    let hex = id.to_hex();
    root.join("blobs").join(&hex[..2]).join(hex)
}

/// Every regular file below `dir`, as full paths.
pub fn files_under(dir: &Path) -> Vec<PathBuf> {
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

/// Every directory below `dir`, as full paths.
pub fn dirs_under(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(dirs_under(&path));
            found.push(path);
        }
    }
    found.sort();
    found
}

/// Opens the database with a connection of its own. The store must be closed: it holds the
/// database exclusively while open.
pub fn connection(root: &Path) -> Connection {
    // SQLite itself is not long-path aware on Windows, so give it the `\\?\` form.
    let db = console_platform::fs::long_path_safe(&db_path(root)).unwrap();
    Connection::open(db).unwrap()
}

/// The rows of the `blobs` table, read with an independent connection. The store must be
/// closed.
pub fn blob_rows(root: &Path) -> Vec<(BlobId, u64)> {
    let conn = connection(root);
    let mut statement = conn.prepare("SELECT id, size FROM blobs ORDER BY id").unwrap();
    statement
        .query_map([], |row| Ok((row.get::<_, [u8; 32]>(0)?, row.get::<_, i64>(1)?)))
        .unwrap()
        .map(|row| {
            let (digest, size) = row.unwrap();
            (BlobId::from_bytes(digest), size as u64)
        })
        .collect()
}

/// The decisive invariant (spec §10.2): every row's file exists, has the recorded size, and
/// hashes to the row's id. Returns the recorded ids. The store must be closed.
pub fn assert_no_dangling_rows(root: &Path) -> BTreeSet<BlobId> {
    blob_rows(root)
        .into_iter()
        .map(|(id, size)| {
            let path = blob_file(root, &id);
            let bytes = std::fs::read(&path)
                .unwrap_or_else(|err| panic!("row {id} has no readable file: {err}"));
            assert_eq!(bytes.len() as u64, size, "row {id}: size differs from its file");
            assert_eq!(BlobId::of(&bytes), id, "row {id}: content differs from its hash");
            id
        })
        .collect()
}

/// After a clean `Store::open` there is also nothing unreferenced: the published files are
/// exactly the recorded blobs and the temp directory is empty. The store must be closed.
pub fn assert_files_match_rows(root: &Path) -> BTreeSet<BlobId> {
    let recorded = assert_no_dangling_rows(root);
    let on_disk: BTreeSet<String> = files_under(&root.join("blobs"))
        .iter()
        .map(|path| path.strip_prefix(root.join("blobs")).unwrap().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = recorded
        .iter()
        .map(|id| {
            let hex = id.to_hex();
            Path::new(&hex[..2]).join(&hex).to_string_lossy().into_owned()
        })
        .collect();
    assert_eq!(on_disk, expected, "files in blobs/ differ from the recorded blobs");
    recorded
}

/// Where the store keeps chunk `seq` of `source` (the documented layout:
/// `output/<last ID byte>/<r|c><32 hex>-<seq, 8+ hex>.chunk`).
pub fn chunk_file(root: &Path, source: OutputSource, seq: u64) -> PathBuf {
    let (tag, bytes) = match source {
        OutputSource::Run(run) => ('r', run.to_bytes()),
        OutputSource::Cell(cell) => ('c', cell.to_bytes()),
    };
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    root.join("output")
        .join(format!("{:02x}", bytes[15]))
        .join(format!("{tag}{hex}-{seq:08x}.chunk"))
}

/// The chunk rows, read with an independent connection: `(file, first line, lines, file
/// length)`. The store must be closed.
pub fn chunk_rows(root: &Path) -> Vec<(PathBuf, u64, u64, u64)> {
    let conn = connection(root);
    let mut statement = conn
        .prepare(
            "SELECT s.run, s.cell, c.seq, c.first_line, c.lines, c.file_len FROM output_chunks c \
             JOIN output_streams s ON s.id = c.stream ORDER BY s.id, c.seq",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            let run: Option<[u8; 16]> = row.get(0)?;
            let cell: Option<[u8; 16]> = row.get(1)?;
            let source = match (run, cell) {
                (Some(run), _) => OutputSource::Run(RunId::from_bytes(&run).unwrap()),
                (None, Some(cell)) => OutputSource::Cell(CellId::from_bytes(&cell).unwrap()),
                (None, None) => panic!("an output stream without a source"),
            };
            Ok((chunk_file(root, source, row.get(2)?), row.get(3)?, row.get(4)?, row.get(5)?))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Spec §10.2 "metadata never points to a missing chunk", checked from outside: every chunk
/// row's file exists, starts with the documented header (magic of format version 2, first
/// line), and the prefix the row records is whole frames holding exactly the row's line count
/// (the file may go on after it: frames not recorded yet). Returns the number of rows. The
/// store must be closed.
pub fn assert_no_row_without_its_chunk(root: &Path) -> usize {
    let u32_at =
        |bytes: &[u8], at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let rows = chunk_rows(root);
    for (file, first_line, lines, file_len) in &rows {
        let bytes = std::fs::read(file)
            .unwrap_or_else(|err| panic!("chunk row has no file {}: {err}", file.display()));
        let recorded = usize::try_from(*file_len).unwrap();
        assert!(bytes.len() >= recorded, "{} is shorter than its row", file.display());
        assert_eq!(&bytes[..8], b"CNSLOUT\x02", "{}", file.display());
        assert_eq!(u64::from_le_bytes(bytes[8..16].try_into().unwrap()), *first_line);
        // Frames: line count, records length, one offset per line, records, checksum.
        let (mut at, mut in_prefix) = (16usize, 0u64);
        while at < recorded {
            let (count, records) = (u32_at(&bytes, at), u32_at(&bytes, at + 4));
            assert!(count > 0, "{}: a frame without lines", file.display());
            at += 8 + 4 * count as usize + records as usize + 4;
            in_prefix += u64::from(count);
        }
        assert_eq!(at, recorded, "{}: the row ends inside a frame", file.display());
        assert_eq!(in_prefix, *lines, "{} differs from its row", file.display());
    }
    rows.len()
}

/// After a clean open there is also no chunk file without a row and no temporary chunk.
pub fn assert_chunk_files_match_rows(root: &Path) {
    assert_no_row_without_its_chunk(root);
    let mut referenced: Vec<PathBuf> = chunk_rows(root).into_iter().map(|row| row.0).collect();
    referenced.sort();
    assert_eq!(files_under(&root.join("output")), referenced, "chunk files differ from rows");
}

// --- notebook fixtures through the public API ----------------------------------------------

/// A stored surface, its document, and its kernel session, as the daemon holds them.
pub struct Notebook {
    pub profile: Profile,
    pub surface: Surface,
    pub document: Document,
    pub kernel: KernelSession,
}

/// A Full-level PowerShell profile.
pub fn profile() -> Profile {
    let launch = LaunchSpec {
        env: ExecEnv::Host,
        program: "pwsh".into(),
        args: vec!["-NoLogo".into()],
        cwd: None,
        env_overrides: vec![("TERM_PROGRAM".into(), "Console".into())],
        level: KernelLevel::Full,
    };
    Profile { id: ProfileId::new(), name: "PowerShell 7".into(), launch }
}

/// The record of a kernel session as the daemon stores it.
pub fn record(kernel: &KernelSession) -> KernelSessionRecord {
    KernelSessionRecord {
        info: kernel.info(),
        runs_started: kernel.runs_started(),
        started_at: Timestamp(1_000),
        ended_at: kernel.state().is_final().then_some(Timestamp(2_000)),
    }
}

/// Stores a profile, a surface, and a ready Full-level kernel session bound to it.
pub fn notebook(store: &mut Store) -> Notebook {
    let profile = profile();
    let mut surface =
        Surface::new(SurfaceId::new(), "api".into(), DocumentId::new(), profile.id).unwrap();
    let mut kernel = KernelSession::new(
        KernelSessionId::new(),
        surface.id,
        profile.launch.clone(),
        TerminalSize::new(120, 40).unwrap(),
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
    Notebook { profile, surface, document, kernel }
}

/// Appends a command cell, queues and starts its run, storing each daemon step in its own
/// transaction. Returns the run.
pub fn start_run(store: &mut Store, notebook: &mut Notebook, text: &str) -> RunId {
    let (cell, run) = (CellId::new(), RunId::new());
    let queued = notebook
        .document
        .append_command(cell, run, notebook.kernel.id(), text.into(), RunOrigin::User)
        .unwrap();
    notebook.kernel.submit(run).unwrap();
    // The queued run is committed before it is handed to the kernel (C-2.0 host protocol).
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&queued).unwrap();
    txn.commit().unwrap();

    assert_eq!(notebook.kernel.dispatch(), Some(run));
    let number = notebook.kernel.run_started(run).unwrap();
    let started = notebook.document.start_run(run, number, Timestamp(10), None, true, 0).unwrap();
    let mut txn = store.begin().unwrap();
    txn.apply_delta(&started).unwrap();
    txn.update_kernel_session(&record(&notebook.kernel)).unwrap();
    txn.commit().unwrap();
    run
}

/// Line `index` of stream `stream`: plain, styled with a link, empty, long, or a continued
/// segment, depending on the index. Deterministic, so a reader can check what it reads.
pub fn line(stream: u64, index: u64) -> LogicalLine {
    let text = match index % 6 {
        0 => format!("stream {stream} line {index}"),
        1 => String::new(),
        2 => format!("{index}: {}", "é".repeat((index % 40) as usize)),
        _ => format!("s{stream}/{index} {}", "x".repeat((index * 37 % 300) as usize)),
    };
    let cells = text.chars().count() as u32;
    let styled = if index.is_multiple_of(6) {
        let style = Style { fg: Color::Indexed(2), flags: StyleFlags::BOLD, ..Style::default() };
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

/// Appends lines `range` of `stream` to `source` and publishes them, with the document's
/// output-size delta, in one transaction. Returns the new size.
pub fn publish_lines(
    store: &mut Store,
    notebook: &mut Notebook,
    source: OutputSource,
    stream: u64,
    range: std::ops::Range<u64>,
) -> OutputSize {
    let mut writer = store.output_writer(source).unwrap();
    assert_eq!(writer.next_line(), range.start);
    let lines: Vec<LogicalLine> = range.clone().map(|i| line(stream, i)).collect();
    writer.append(range.start, &lines).unwrap();
    let mut txn = store.begin().unwrap();
    let size = txn.publish(&mut writer).unwrap();
    let grown = notebook.document.grow_output(source, size).unwrap();
    txn.apply_delta(&grown).unwrap();
    txn.commit().unwrap();
    assert_eq!(writer.durable(), size);
    size
}
