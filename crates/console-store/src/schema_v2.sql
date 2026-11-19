-- Console store schema, version 2: Console's own command history (spec §3.3) and the
-- operation IDs of mutating requests (spec §7.5).
--
-- One row per submitted command of every surface, in submission order (`id`), with the
-- surface and workspace it was submitted in, the kernel's working directory, its times, and
-- its outcome. History of a surface goes with the surface (spec §3.10 "Delete surface:
-- surface, document, and history deleted"); it outlives the cell and the run, which a user
-- may delete. The history is bounded (`history_size`, pruned oldest first by the store).
--
-- `cwd_distro` is NULL for a host path and names the WSL distribution otherwise (spec §13.4).
-- `status` uses the wire values of the run status (1 queued ... 6 unknown); `exit_code` is
-- the code of a failed run and 0 otherwise.

CREATE TABLE history (
    id              INTEGER NOT NULL PRIMARY KEY,
    run             BLOB    NOT NULL UNIQUE CHECK (length(run) = 16),
    surface         BLOB    NOT NULL REFERENCES surfaces (id) ON DELETE CASCADE,
    workspace       BLOB    CHECK (workspace IS NULL OR length(workspace) = 16),
    text            TEXT    NOT NULL,
    cwd_distro      TEXT,
    cwd             TEXT,
    submitted_at_ms INTEGER NOT NULL,
    started_at_ms   INTEGER,
    ended_at_ms     INTEGER,
    status          INTEGER NOT NULL CHECK (status BETWEEN 1 AND 6),
    exit_code       INTEGER NOT NULL DEFAULT 0,
    CHECK (cwd_distro IS NULL OR cwd IS NOT NULL)
) STRICT;
CREATE INDEX history_by_workspace ON history (workspace, id);
CREATE INDEX history_by_cwd ON history (cwd, id);
CREATE INDEX history_by_surface ON history (surface);

-- The size of the history, kept exact by the triggers below, so that pruning never has to
-- count the whole table.
CREATE TABLE history_size (
    one     INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    entries INTEGER NOT NULL CHECK (entries >= 0),
    bytes   INTEGER NOT NULL CHECK (bytes >= 0)
) STRICT;
INSERT INTO history_size (one, entries, bytes) VALUES (1, 0, 0);

CREATE TRIGGER history_counted AFTER INSERT ON history
BEGIN
    UPDATE history_size SET entries = entries + 1,
        bytes = bytes + length(CAST(NEW.text AS BLOB)) WHERE one = 1;
END;

CREATE TRIGGER history_uncounted AFTER DELETE ON history
BEGIN
    UPDATE history_size SET entries = entries - 1,
        bytes = bytes - length(CAST(OLD.text AS BLOB)) WHERE one = 1;
END;

-- What was submitted never changes (spec §2.1 "Run": every run keeps the exact text it ran).
CREATE TRIGGER history_fixed BEFORE UPDATE OF run, surface, workspace, text, submitted_at_ms
ON history
BEGIN SELECT RAISE(ABORT, 'a history entry keeps what was submitted'); END;

-- Operation IDs of mutating requests with their answers (spec §7.5 "idempotent within 5
-- minutes, across reconnects"; `console_store::operations`, ADR-112), recorded in the
-- transaction that makes the operation's change durable and pruned by time. `kind` is the
-- request's field number in `ClientMessage.body`; `answer` the answer as the daemon encoded it.
CREATE TABLE operations (
    id     BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    kind   INTEGER NOT NULL CHECK (kind > 0),
    answer BLOB    NOT NULL,
    at_ms  INTEGER NOT NULL
) STRICT, WITHOUT ROWID;
CREATE INDEX operations_by_time ON operations (at_ms);
