-- Console store schema, version 5: output budgets and retention (spec §10.3).
--
-- Budgets count the bytes the chunk files of output take on disk: per surface (its document)
-- and in total. The database keeps the counts itself, so that a budget check after a flush
-- reads two values instead of summing every chunk:
--
-- * `output_streams.disk_bytes` — the bytes of the stream's chunk files that a row references,
--   kept by the triggers on `output_chunks`;
-- * `documents.output_bytes` — the sum over the document's streams, kept by the triggers on
--   `output_streams`;
-- * `output_usage.bytes` — the sum over every stream, kept by the same triggers.
--
-- A stream records the document it belongs to (`output_streams.document`: the document of the
-- run's cell, or of the cell that holds the output), so that its triggers need no other row:
-- when a surface, a cell, or a run is deleted, the rows above it may already be gone while its
-- chunk rows are deleted. Deleting a stream subtracts what it still counts; a chunk row
-- deleted after its stream counts against nothing.
--
-- `output_streams.kept` marks the output of a pinned or bookmarked run, which retention
-- removes last (spec §10.3).

ALTER TABLE output_streams ADD COLUMN document BLOB
    CHECK (document IS NULL OR length(document) = 16);
ALTER TABLE output_streams ADD COLUMN disk_bytes INTEGER NOT NULL DEFAULT 0
    CHECK (disk_bytes >= 0);
ALTER TABLE output_streams ADD COLUMN kept INTEGER NOT NULL DEFAULT 0
    CHECK (kept IN (0, 1));
ALTER TABLE documents ADD COLUMN output_bytes INTEGER NOT NULL DEFAULT 0
    CHECK (output_bytes >= 0);

CREATE TABLE output_usage (
    one   INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    bytes INTEGER NOT NULL CHECK (bytes >= 0)
) STRICT;

-- The counts of a store written before this version.
UPDATE output_streams SET document = (
    SELECT c.document FROM runs r JOIN cells c ON c.id = r.cell WHERE r.id = output_streams.run
) WHERE run IS NOT NULL;
UPDATE output_streams SET document = (
    SELECT c.document FROM cells c WHERE c.id = output_streams.cell
) WHERE cell IS NOT NULL;
UPDATE output_streams SET disk_bytes = (
    SELECT coalesce(sum(file_len), 0) FROM output_chunks WHERE stream = output_streams.id
);
-- Retention walks a surface's streams oldest first with kept output last; the sums below use
-- the same index, so it exists before them.
CREATE INDEX output_streams_by_document ON output_streams (document, kept, id);
UPDATE documents SET output_bytes = (
    SELECT coalesce(sum(disk_bytes), 0) FROM output_streams WHERE document = documents.id
);
INSERT INTO output_usage (one, bytes)
    VALUES (1, (SELECT coalesce(sum(disk_bytes), 0) FROM output_streams));

-- The total budget walks all streams the same way; the budget check finds the documents above
-- their budget.
CREATE INDEX output_streams_by_age ON output_streams (kept, document, id);
CREATE INDEX documents_by_output_bytes ON documents (output_bytes);

-- Every stream names its document, which never changes.
CREATE TRIGGER output_streams_document BEFORE INSERT ON output_streams
WHEN NEW.document IS NULL
BEGIN SELECT RAISE(ABORT, 'an output stream belongs to a document'); END;

CREATE TRIGGER output_streams_document_fixed BEFORE UPDATE OF document ON output_streams
WHEN NEW.document IS NOT OLD.document
BEGIN SELECT RAISE(ABORT, 'an output stream stays in its document'); END;

-- A stream counts the bytes of the chunk files its rows reference.
CREATE TRIGGER output_chunks_counted AFTER INSERT ON output_chunks
BEGIN
    UPDATE output_streams SET disk_bytes = disk_bytes + NEW.file_len WHERE id = NEW.stream;
END;

CREATE TRIGGER output_chunks_recounted AFTER UPDATE OF file_len ON output_chunks
WHEN NEW.file_len <> OLD.file_len
BEGIN
    UPDATE output_streams SET disk_bytes = disk_bytes - OLD.file_len + NEW.file_len
        WHERE id = NEW.stream;
END;

CREATE TRIGGER output_chunks_uncounted AFTER DELETE ON output_chunks
BEGIN
    UPDATE output_streams SET disk_bytes = disk_bytes - OLD.file_len WHERE id = OLD.stream;
END;

-- A document and the store count what their streams count.
CREATE TRIGGER output_streams_counted AFTER UPDATE OF disk_bytes ON output_streams
WHEN NEW.disk_bytes <> OLD.disk_bytes
BEGIN
    UPDATE documents SET output_bytes = output_bytes - OLD.disk_bytes + NEW.disk_bytes
        WHERE id = NEW.document;
    UPDATE output_usage SET bytes = bytes - OLD.disk_bytes + NEW.disk_bytes WHERE one = 1;
END;

CREATE TRIGGER output_streams_uncounted AFTER DELETE ON output_streams
WHEN OLD.disk_bytes <> 0
BEGIN
    UPDATE documents SET output_bytes = output_bytes - OLD.disk_bytes WHERE id = OLD.document;
    UPDATE output_usage SET bytes = bytes - OLD.disk_bytes WHERE one = 1;
END;
