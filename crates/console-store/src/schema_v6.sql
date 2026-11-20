-- Console store schema, version 6: the search index of output (spec §3.8, §10.5, F-019;
-- client.md "Search"; `crate::search`).
--
-- `output_search` has one row per published batch of a stream's lines: lines
-- [first_line, end_line) of the stream, all in chunk `seq`. The rows of a stream cover its kept
-- lines without gap or overlap, in the order of their IDs, which are the stream's ID in the high
-- 32 bits and a number counting up within the stream in the low 32 bits. A row goes with its
-- chunk (the foreign key), so output removed by retention, by a clear, or with its run, cell, or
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
-- `indexed`: 0 the row's text is not in `output_text` yet (a publish records the row; the store
-- indexes it in bounded steps when it is idle); 1 it is; 2 its chunk could not be read, and a
-- search reads it again. `continues`: the row's last line continues a logical line into the next
-- row. A search reads every row that is not indexed or that continues, whatever the index says.

CREATE VIRTUAL TABLE output_text USING fts5(
    text,
    content = '',
    contentless_delete = 1,
    detail = none,
    tokenize = 'trigram case_sensitive 1'
);

CREATE TABLE output_search (
    id         INTEGER NOT NULL PRIMARY KEY,
    stream     INTEGER NOT NULL,
    seq        INTEGER NOT NULL,
    first_line INTEGER NOT NULL CHECK (first_line >= 0),
    end_line   INTEGER NOT NULL,
    continues  INTEGER NOT NULL CHECK (continues IN (0, 1)),
    indexed    INTEGER NOT NULL CHECK (indexed IN (0, 1, 2)),
    FOREIGN KEY (stream, seq) REFERENCES output_chunks (stream, seq) ON DELETE CASCADE,
    CHECK (first_line < end_line),
    CHECK (id >> 32 = stream)
) STRICT;
CREATE INDEX output_search_by_chunk ON output_search (stream, seq);
CREATE INDEX output_search_by_line ON output_search (stream, end_line);
-- The rows a search reads whatever the index says, and the rows waiting to be indexed.
CREATE INDEX output_search_read ON output_search (id) WHERE continues = 1 OR indexed <> 1;
CREATE INDEX output_search_waiting ON output_search (id) WHERE indexed = 0;

-- A row's text leaves the index with the row.
CREATE TRIGGER output_search_removed AFTER DELETE ON output_search
WHEN OLD.indexed = 1
BEGIN DELETE FROM output_text WHERE rowid = OLD.id; END;

CREATE TABLE output_search_meta (
    one     INTEGER NOT NULL PRIMARY KEY CHECK (one = 1),
    -- The Unicode version of the folding in `output_text`; the store empties the index and
    -- indexes everything again when its own differs (`crate::search::check_unicode`).
    unicode TEXT    NOT NULL
) STRICT;
INSERT INTO output_search_meta (one, unicode) VALUES (1, '');

-- The output of a store written before this version: one row per chunk, indexed later.
INSERT INTO output_search (id, stream, seq, first_line, end_line, continues, indexed)
SELECT (c.stream << 32) + row_number() OVER (PARTITION BY c.stream ORDER BY c.first_line) - 1,
       c.stream, c.seq, max(c.first_line, s.first_line), c.first_line + c.lines, 0, 0
FROM output_chunks c JOIN output_streams s ON s.id = c.stream
WHERE c.first_line + c.lines > s.first_line;
