-- Console store schema, version 6: the search index of output (spec §3.8, §10.5, F-019;
-- client.md "Search"; `crate::search`).
--
-- `output_search` has one row per stretch of a stream's lines: lines [first_line, end_line),
-- all in chunk `seq`. A publish records the lines it adds to each chunk as one row; the
-- indexer splits a row into pieces of at most `search::INDEX_PIECE_BYTES` of text. The rows of
-- a stream cover its kept lines without gap or overlap, in the order of their IDs: the stream's
-- ID in the high 32 bits, a number counting up within the stream in the low 32 bits. A row owns
-- the IDs [id, id_end): a piece split off it takes the next of them. A row goes with its chunk
-- (the foreign key), so output removed by retention, by a clear, or with its run, cell, or
-- surface leaves the index in the same transaction (spec §10.5).
--
-- `output_text` holds the indexed text of a row under the row's ID: its lines with the segments
-- of a logical line joined and logical lines ended by a line feed, each character folded with
-- `console_domain::search::fold_case` at the Unicode version in `output_search_meta`. It is
-- contentless (the text stays in the chunk files only), tokenised into trigrams with case kept
-- (the store folds, SQLite does not), and keeps only which rows hold a trigram, not where
-- (`detail = none`). A search looks for every trigram of its text in it and checks each
-- candidate against the lines themselves.
--
-- `indexed`: 0 waiting to be indexed (a publish records the row; the store indexes it in
-- bounded steps while it is idle); 1 indexed; 2 its chunk could not be read (a search tries it
-- and skips it with a warning; every open of the store sets it waiting again); 3 left out of
-- the index to keep the index within its share of the budget (a search reads it; it waits
-- again once the index has room).
-- `continues`: the row's last line continues a logical line into the next row. A search reads
-- every row that is not indexed or that continues, whatever the index says.
--
-- `index_bytes`: an estimate of what an indexed row's text takes in the index; their sum is
-- `output_search_meta.index_bytes`, kept by the triggers below, held within the index's share
-- of the store's total budget for output and counted with the chunk files against that budget
-- (spec §10.3).

CREATE VIRTUAL TABLE output_text USING fts5(
    text,
    content = '',
    contentless_delete = 1,
    detail = none,
    tokenize = 'trigram case_sensitive 1'
);

CREATE TABLE output_search (
    id          INTEGER NOT NULL PRIMARY KEY,
    id_end      INTEGER NOT NULL,
    stream      INTEGER NOT NULL,
    seq         INTEGER NOT NULL,
    first_line  INTEGER NOT NULL CHECK (first_line >= 0),
    end_line    INTEGER NOT NULL,
    continues   INTEGER NOT NULL CHECK (continues IN (0, 1)),
    indexed     INTEGER NOT NULL CHECK (indexed IN (0, 1, 2, 3)),
    index_bytes INTEGER NOT NULL DEFAULT 0 CHECK (index_bytes >= 0),
    FOREIGN KEY (stream, seq) REFERENCES output_chunks (stream, seq) ON DELETE CASCADE,
    CHECK (first_line < end_line),
    CHECK (id < id_end),
    CHECK (id >> 32 = stream AND (id_end - 1) >> 32 = stream)
) STRICT;
CREATE INDEX output_search_by_chunk ON output_search (stream, seq);
CREATE INDEX output_search_by_line ON output_search (stream, end_line);
-- The rows a search reads whatever the index says, the rows waiting to be indexed, and the
-- indexed rows (oldest first, for the budget).
CREATE INDEX output_search_read ON output_search (id) WHERE continues = 1 OR indexed <> 1;
CREATE INDEX output_search_waiting ON output_search (id) WHERE indexed = 0;
CREATE INDEX output_search_indexed ON output_search (id) WHERE indexed = 1;

CREATE TABLE output_search_meta (
    one         INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    -- The Unicode version of the folding in `output_text`; the store empties the index and
    -- indexes everything again when its own differs (`crate::search::check_unicode`).
    unicode     TEXT    NOT NULL,
    -- The sum of `index_bytes` over the indexed rows.
    index_bytes INTEGER NOT NULL CHECK (index_bytes >= 0)
) STRICT;
INSERT INTO output_search_meta (one, unicode, index_bytes) VALUES (1, '', 0);

-- A row's text leaves the index with the row, or when it stops being indexed.
CREATE TRIGGER output_search_removed AFTER DELETE ON output_search
WHEN OLD.indexed = 1
BEGIN
    DELETE FROM output_text WHERE rowid = OLD.id;
    UPDATE output_search_meta SET index_bytes = index_bytes - OLD.index_bytes WHERE one = 1;
END;

CREATE TRIGGER output_search_unindexed AFTER UPDATE OF indexed ON output_search
WHEN OLD.indexed = 1 AND NEW.indexed <> 1
BEGIN
    DELETE FROM output_text WHERE rowid = OLD.id;
    UPDATE output_search_meta SET index_bytes = index_bytes - OLD.index_bytes WHERE one = 1;
END;

CREATE TRIGGER output_search_counted AFTER UPDATE OF indexed ON output_search
WHEN OLD.indexed <> 1 AND NEW.indexed = 1
BEGIN
    UPDATE output_search_meta SET index_bytes = index_bytes + NEW.index_bytes WHERE one = 1;
END;

-- The output of a store written before this version: one row per chunk, indexed later. Each
-- reserves IDs for the pieces its file's bytes can make (`search::ids_for`).
INSERT INTO output_search (id, id_end, stream, seq, first_line, end_line, continues, indexed)
SELECT (stream << 32) + coalesce(sum(ids) OVER (PARTITION BY stream ORDER BY first_line
            ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING), 0),
       (stream << 32) + sum(ids) OVER (PARTITION BY stream ORDER BY first_line
            ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW),
       stream, seq, kept_from, end_line, 0, 0
FROM (
    SELECT c.stream AS stream, c.seq AS seq, max(c.first_line, s.first_line) AS kept_from,
           c.first_line + c.lines AS end_line, c.first_line AS first_line,
           1 + c.file_len / 49152 AS ids
    FROM output_chunks c JOIN output_streams s ON s.id = c.stream
    WHERE c.first_line + c.lines > s.first_line
);
