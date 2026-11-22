-- Console store schema, version 7: client protocol 2.3 state (spec §3.4, §3.6, §10.3, §10.6,
-- §12.2; client.md "Run marks", "Run batches", "Workspace settings", "Profiles").
--
-- * `runs.pinned`, `runs.bookmarked`: a run's marks. They are the one change a finished run
--   allows besides losing output, so they live in columns of their own, out of the run's body,
--   and the trigger that keeps a finished run unchanged no longer looks at them. Retention
--   prunes the output of a marked run last (`output_streams.kept`, schema v5), which the store
--   keeps equal to the marks.
-- * `output_streams.removed`: why the stream's lines below `first_line` were removed: 1 by
--   retention, 2 by the user's clear; NULL when not recorded (output removed before this
--   version) or when nothing was removed.
-- * `run_batches`, `run_batch_runs`: the run batches with runs still queued or running, so that
--   "stop at the first failure" survives a daemon restart. A batch is named by its first run; its
--   runs are listed in the order they were queued. The daemon deletes a batch once none of its
--   runs is queued or running; a run deleted with its cell leaves its batch.
-- * `workspace_settings`: a workspace's settings once they differ from the defaults (revision 0,
--   no row), with their own revision; they go with the workspace.
-- * `default_profile`: the profile that opens by default, at most one row.
-- * `profiles.detected`: the detection ID of a detected profile.

ALTER TABLE runs ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1));
ALTER TABLE runs ADD COLUMN bookmarked INTEGER NOT NULL DEFAULT 0 CHECK (bookmarked IN (0, 1));

-- A run keeps its cell, kernel session, and execution number, its status only moves forward,
-- and a finished run never changes (spec P-06, §3.6), apart from its marks.
DROP TRIGGER runs_update;
CREATE TRIGGER runs_update
BEFORE UPDATE OF id, cell, kernel_session, execution_number, status, body ON runs
WHEN OLD.status >= 3
  OR NEW.status < OLD.status
  OR NEW.cell IS NOT OLD.cell
  OR NEW.kernel_session IS NOT OLD.kernel_session
  OR (OLD.execution_number IS NOT NULL AND NEW.execution_number IS NOT OLD.execution_number)
BEGIN SELECT RAISE(ABORT, 'a run changed in a way it never may'); END;

ALTER TABLE output_streams ADD COLUMN removed INTEGER CHECK (removed IS NULL OR removed IN (1, 2));

-- Only removed lines have a reason.
CREATE TRIGGER output_streams_removed BEFORE UPDATE OF removed ON output_streams
WHEN NEW.removed IS NOT NULL AND NEW.first_line = 0
BEGIN SELECT RAISE(ABORT, 'a reason without removed lines'); END;

CREATE TABLE run_batches (
    id                  BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    continue_on_failure INTEGER NOT NULL CHECK (continue_on_failure IN (0, 1))
) STRICT, WITHOUT ROWID;

CREATE TABLE run_batch_runs (
    run      BLOB    NOT NULL PRIMARY KEY REFERENCES runs (id) ON DELETE CASCADE,
    batch    BLOB    NOT NULL REFERENCES run_batches (id) ON DELETE CASCADE,
    position INTEGER NOT NULL CHECK (position >= 0),
    UNIQUE (batch, position)
) STRICT, WITHOUT ROWID;

-- A batch whose last run was deleted (with its cell or surface) goes with it.
CREATE TRIGGER run_batch_runs_last AFTER DELETE ON run_batch_runs
WHEN NOT EXISTS (SELECT 1 FROM run_batch_runs WHERE batch = OLD.batch)
BEGIN DELETE FROM run_batches WHERE id = OLD.batch; END;

CREATE TABLE workspace_settings (
    workspace BLOB    NOT NULL PRIMARY KEY REFERENCES workspaces (id) ON DELETE CASCADE,
    revision  INTEGER NOT NULL CHECK (revision >= 1),
    -- 1 ask, 2 allow, 3 deny (spec §12.2).
    clipboard INTEGER NOT NULL CHECK (clipboard IN (1, 2, 3))
) STRICT, WITHOUT ROWID;

CREATE TRIGGER workspace_settings_revision BEFORE UPDATE OF revision ON workspace_settings
WHEN NEW.revision <= OLD.revision
BEGIN SELECT RAISE(ABORT, 'revision must increase'); END;

-- The ID detection gives a profile's shell (`host:pwsh`, `wsl:Ubuntu`), by which detection on
-- demand finds the profile again; NULL for a profile stored before this version, which the daemon
-- matches by its name once and then gives its ID.
ALTER TABLE profiles ADD COLUMN detected TEXT
    CHECK (detected IS NULL OR length(detected) BETWEEN 1 AND 256);
CREATE UNIQUE INDEX profiles_by_detected ON profiles (detected) WHERE detected IS NOT NULL;

CREATE TABLE default_profile (
    one     INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    profile BLOB    NOT NULL REFERENCES profiles (id)
) STRICT;
