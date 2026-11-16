-- Console store schema, version 1 (spec §10.1).
--
-- Each entity row holds its C-2.0 wire form (`console.common.v1`, protobuf) in `body`, next to
-- the columns the database itself checks: keys, references, revisions, and the state that the
-- constraints and triggers below depend on. The store writes both from one domain value, so
-- they always agree; on load the columns are authoritative for what they hold.
--
-- Output sizes live only in `output_streams`, never in a run or cell body: the published
-- chunks are their single source (spec §10.2).

CREATE TABLE schema_meta (
    version       INTEGER NOT NULL PRIMARY KEY,
    name          TEXT    NOT NULL,
    applied_at_ms INTEGER NOT NULL
) STRICT;

-- Content-addressed files under blobs/ (spec §10.1 "Assets").
CREATE TABLE blobs (
    id            BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 32),
    size          INTEGER NOT NULL CHECK (size >= 0),
    created_at_ms INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Profile". Body: Profile.
CREATE TABLE profiles (
    id   BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    body BLOB NOT NULL
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Workspace". Body: Workspace (name, roots); its views are the rows of `views`.
CREATE TABLE workspaces (
    id       BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    body     BLOB    NOT NULL
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "View". Body: View (name, layout tree, archive time). `position` is the sidebar
-- order within the workspace. Pane state is in `view_panes`.
CREATE TABLE views (
    id        BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    workspace BLOB    NOT NULL REFERENCES workspaces (id) ON DELETE CASCADE,
    position  INTEGER NOT NULL,
    revision  INTEGER NOT NULL CHECK (revision >= 1),
    body      BLOB    NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX views_by_workspace ON views (workspace, position);

-- Spec §2.1 "Surface". Body: Surface (title). A surface owns exactly one document; `kernel` is
-- the kernel session most recently bound, which must be one of this surface's (spec §2.2).
CREATE TABLE surfaces (
    id       BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    document BLOB    NOT NULL UNIQUE CHECK (length(document) = 16),
    profile  BLOB    NOT NULL REFERENCES profiles (id),
    kernel   BLOB,
    revision INTEGER NOT NULL CHECK (revision >= 1),
    body     BLOB    NOT NULL,
    UNIQUE (document, id),
    FOREIGN KEY (kernel, id) REFERENCES kernel_sessions (id, surface)
        DEFERRABLE INITIALLY DEFERRED
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Pane": one placement of a surface in a view, with its scroll anchor and follow
-- mode. A pane ID may be in two views at once while a pane moves between them. A pane always
-- references an existing surface (spec §2.2).
CREATE TABLE view_panes (
    view        BLOB    NOT NULL REFERENCES views (id) ON DELETE CASCADE,
    pane        BLOB    NOT NULL CHECK (length(pane) = 16),
    surface     BLOB    NOT NULL REFERENCES surfaces (id),
    scroll_cell BLOB,
    scroll_line INTEGER,
    follow      INTEGER NOT NULL CHECK (follow IN (0, 1)),
    PRIMARY KEY (view, pane),
    CHECK ((scroll_cell IS NULL) = (scroll_line IS NULL))
) STRICT, WITHOUT ROWID;
CREATE INDEX view_panes_by_pane ON view_panes (pane);
CREATE INDEX view_panes_by_surface ON view_panes (surface);

-- Input drafts, one record per pane (spec §3.3), kept while any view, open or closed, holds
-- the pane (`workspace::orphaned_panes`).
CREATE TABLE pane_drafts (
    pane  BLOB NOT NULL PRIMARY KEY CHECK (length(pane) = 16),
    draft TEXT NOT NULL
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Document": the document of exactly one surface, at its delta sequence number.
CREATE TABLE documents (
    id      BLOB    NOT NULL PRIMARY KEY,
    surface BLOB    NOT NULL UNIQUE,
    seq     INTEGER NOT NULL CHECK (seq >= 0),
    FOREIGN KEY (id, surface) REFERENCES surfaces (document, id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Kernel session", §6.6. Body: KernelSessionInfo (launch spec, level, state, size,
-- cwd). `acked_seq` is the host protocol's acknowledged `through_seq`, written in the same
-- transaction as the data it covers.
CREATE TABLE kernel_sessions (
    id            BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    surface       BLOB    NOT NULL REFERENCES surfaces (id) ON DELETE CASCADE,
    live          INTEGER NOT NULL CHECK (live IN (0, 1)),
    runs_started  INTEGER NOT NULL CHECK (runs_started >= 0),
    started_at_ms INTEGER NOT NULL,
    ended_at_ms   INTEGER,
    acked_seq     INTEGER NOT NULL DEFAULT 0 CHECK (acked_seq >= 0),
    body          BLOB    NOT NULL,
    UNIQUE (id, surface),
    CHECK ((live = 1) = (ended_at_ms IS NULL))
) STRICT, WITHOUT ROWID;
-- A surface binds at most one live kernel session (spec §2.2).
CREATE UNIQUE INDEX kernel_sessions_one_live_per_surface ON kernel_sessions (surface)
    WHERE live = 1;

-- Spec §2.1 "Cell", §2.3. Body: Cell (content, run list). `kind`: 1 command, 2 Markdown,
-- 3 output, 4 system. `position` is the document order, 0-based and dense.
CREATE TABLE cells (
    id       BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    document BLOB    NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    kind     INTEGER NOT NULL CHECK (kind BETWEEN 1 AND 4),
    revision INTEGER NOT NULL CHECK (revision >= 1),
    body     BLOB    NOT NULL,
    UNIQUE (document, position)
) STRICT, WITHOUT ROWID;

-- Spec §2.1 "Run", §2.5, §3.6. Body: Run (without its output size). `status` uses the wire
-- values: 1 queued, 2 running, 3 succeeded, 4 failed, 5 interrupted, 6 unknown.
CREATE TABLE runs (
    id               BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    cell             BLOB    NOT NULL REFERENCES cells (id) ON DELETE CASCADE,
    kernel_session   BLOB    NOT NULL REFERENCES kernel_sessions (id),
    execution_number INTEGER CHECK (execution_number >= 1),
    status           INTEGER NOT NULL CHECK (status BETWEEN 1 AND 6),
    body             BLOB    NOT NULL,
    -- Execution numbers are unique per kernel session (spec §3.6).
    UNIQUE (kernel_session, execution_number),
    CHECK (status <> 1 OR execution_number IS NULL),
    CHECK (status <> 2 OR execution_number IS NOT NULL)
) STRICT, WITHOUT ROWID;
CREATE INDEX runs_by_cell ON runs (cell);

-- One output stream per run, and per cell that holds output itself (background output, kernel
-- startup output; spec §4.4 item 7, §4.5, §7.4 kind 2). The size columns are the run's or
-- cell's `OutputSize`. `open_cells` is the width so far of the last logical line when its last
-- segment continues, NULL otherwise. `next_seq` numbers chunk files; a number is never reused.
CREATE TABLE output_streams (
    id            INTEGER NOT NULL PRIMARY KEY,
    run           BLOB    UNIQUE REFERENCES runs (id) ON DELETE CASCADE,
    cell          BLOB    UNIQUE REFERENCES cells (id) ON DELETE CASCADE,
    lines         INTEGER NOT NULL DEFAULT 0 CHECK (lines >= 0),
    bytes         INTEGER NOT NULL DEFAULT 0 CHECK (bytes >= 0),
    longest_cells INTEGER NOT NULL DEFAULT 0 CHECK (longest_cells >= 0),
    first_line    INTEGER NOT NULL DEFAULT 0 CHECK (first_line >= 0),
    open_cells    INTEGER CHECK (open_cells >= 0),
    next_seq      INTEGER NOT NULL DEFAULT 0 CHECK (next_seq >= 0),
    sealed        INTEGER NOT NULL DEFAULT 0 CHECK (sealed IN (0, 1)),
    CHECK ((run IS NULL) <> (cell IS NULL)),
    CHECK (first_line <= lines)
) STRICT;

-- The line index of a stream, coarse level: chunk `seq` holds lines
-- [first_line, first_line + lines). The chunk file maps each of them to its byte offset.
CREATE TABLE output_chunks (
    stream     INTEGER NOT NULL REFERENCES output_streams (id) ON DELETE CASCADE,
    seq        INTEGER NOT NULL CHECK (seq >= 0),
    first_line INTEGER NOT NULL CHECK (first_line >= 0),
    lines      INTEGER NOT NULL CHECK (lines >= 1),
    file_len   INTEGER NOT NULL CHECK (file_len > 0),
    PRIMARY KEY (stream, seq),
    UNIQUE (stream, first_line)
) STRICT, WITHOUT ROWID;

-- Revisions only increase (spec §3.9, §7.3).
CREATE TRIGGER workspaces_revision BEFORE UPDATE OF revision ON workspaces
WHEN NEW.revision <= OLD.revision
BEGIN SELECT RAISE(ABORT, 'revision must increase'); END;

CREATE TRIGGER views_revision BEFORE UPDATE OF revision ON views
WHEN NEW.revision <= OLD.revision
BEGIN SELECT RAISE(ABORT, 'revision must increase'); END;

CREATE TRIGGER surfaces_revision BEFORE UPDATE OF revision ON surfaces
WHEN NEW.revision <= OLD.revision
BEGIN SELECT RAISE(ABORT, 'revision must increase'); END;

CREATE TRIGGER cells_revision BEFORE UPDATE OF revision ON cells
WHEN NEW.revision <= OLD.revision
BEGIN SELECT RAISE(ABORT, 'revision must increase'); END;

-- A cell's kind never changes (spec §2.3).
CREATE TRIGGER cells_kind BEFORE UPDATE OF kind ON cells
WHEN NEW.kind <> OLD.kind
BEGIN SELECT RAISE(ABORT, 'a cell kind never changes'); END;

-- A surface is deleted only once its kernel session has ended (spec §3.10 "Delete surface").
CREATE TRIGGER surfaces_delete_live BEFORE DELETE ON surfaces
WHEN EXISTS (SELECT 1 FROM kernel_sessions WHERE surface = OLD.id AND live = 1)
BEGIN SELECT RAISE(ABORT, 'the surface has a live kernel session'); END;

-- A run keeps its cell, kernel session, and execution number, its status only moves forward,
-- and a finished run never changes (spec P-06, §3.6).
CREATE TRIGGER runs_update BEFORE UPDATE ON runs
WHEN OLD.status >= 3
  OR NEW.status < OLD.status
  OR NEW.cell IS NOT OLD.cell
  OR NEW.kernel_session IS NOT OLD.kernel_session
  OR (OLD.execution_number IS NOT NULL AND NEW.execution_number IS NOT OLD.execution_number)
BEGIN SELECT RAISE(ABORT, 'a run changed in a way it never may'); END;

-- A final kernel session never changes, except its acknowledged sequence; nothing a kernel
-- session counts ever goes down (spec §6.6).
CREATE TRIGGER kernel_sessions_update BEFORE UPDATE ON kernel_sessions
WHEN NEW.surface IS NOT OLD.surface
  OR NEW.started_at_ms <> OLD.started_at_ms
  OR NEW.runs_started < OLD.runs_started
  OR NEW.acked_seq < OLD.acked_seq
  OR (OLD.live = 0 AND (NEW.live <> OLD.live OR NEW.body IS NOT OLD.body
                        OR NEW.ended_at_ms IS NOT OLD.ended_at_ms
                        OR NEW.runs_started <> OLD.runs_started))
BEGIN SELECT RAISE(ABORT, 'a kernel session changed in a way it never may'); END;

-- Output only grows, lines are only removed from the front, and a sealed stream (a finished
-- run, a sealed output cell) never gains a line (spec P-06, §7.4, §10.3).
CREATE TRIGGER output_streams_update BEFORE UPDATE ON output_streams
WHEN NEW.run IS NOT OLD.run
  OR NEW.cell IS NOT OLD.cell
  OR NEW.lines < OLD.lines
  OR NEW.bytes < OLD.bytes
  OR NEW.longest_cells < OLD.longest_cells
  OR NEW.first_line < OLD.first_line
  OR NEW.next_seq < OLD.next_seq
  OR NEW.sealed < OLD.sealed
  OR (OLD.sealed = 1 AND NEW.lines <> OLD.lines)
BEGIN SELECT RAISE(ABORT, 'an output stream changed in a way it never may'); END;

-- A chunk row only ever describes more of its file: a rewritten open chunk extends it, so its
-- first line and identity never change and its line count never goes down (spec §10.2).
CREATE TRIGGER output_chunks_update BEFORE UPDATE ON output_chunks
WHEN NEW.lines < OLD.lines
  OR NEW.first_line <> OLD.first_line
  OR NEW.stream <> OLD.stream
  OR NEW.seq <> OLD.seq
BEGIN SELECT RAISE(ABORT, 'an output chunk changed in a way it never may'); END;

-- A draft is deleted once no view, open or closed, holds its pane (`orphaned_panes`).
CREATE TRIGGER view_panes_drafts AFTER DELETE ON view_panes
WHEN NOT EXISTS (SELECT 1 FROM view_panes WHERE pane = OLD.pane)
BEGIN DELETE FROM pane_drafts WHERE pane = OLD.pane; END;
