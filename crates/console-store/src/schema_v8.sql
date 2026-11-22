-- Console store schema, version 8: typed output items and their assets (spec §2.3, §9.1, §9.5,
-- §10.1; client.md "Typed output items and assets"; host.md "Rich output (1.3)").
--
-- * `items`: an item attached to a run or an `Output` cell of a document: its descriptor (the
--   wire form of `OutputItem`, document metadata) and its content (the payload the daemon
--   validated and the whole fallback text), written in the transaction that attaches it. It goes
--   with its run, its cell, or its document, and with a delta that removes it.
-- * `assets`: an asset a kernel session uploaded, recorded once complete. Its bytes are a
--   content-addressed file of `blobs` (two assets of the same bytes share one). `item` is the
--   item that names it, NULL until one does; it goes with that item. An asset no item names goes
--   when its kernel session ends, or to keep the quotas.
-- * An asset no item names goes when its kernel session ends (`kernel_sessions.live` becomes 0),
--   whatever ends it, also at a daemon's start for a session found lost.
-- * `asset_uploads`: an asset still being received, as far as its bytes are durable. Its file
--   (`blobs/uploads/<id as hex>`) holds at least `received` bytes, flushed before the commit that
--   records them, which comes before the session host is told that those parts are stored; a
--   daemon's start goes on from there. The row goes when the asset is recorded, when its upload
--   is given up, and when its kernel session ends.
-- * `blob_garbage`: blobs that lost their last asset in the transaction; the store removes those
--   still unreferenced at its commit (rows then, files after the commit).

CREATE TABLE items (
    id         BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    document   BLOB NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
    run        BLOB REFERENCES runs (id) ON DELETE CASCADE,
    cell       BLOB REFERENCES cells (id) ON DELETE CASCADE,
    descriptor BLOB NOT NULL,
    payload    TEXT NOT NULL DEFAULT '',
    fallback   TEXT NOT NULL DEFAULT '',
    CHECK ((run IS NULL) <> (cell IS NULL))
) STRICT, WITHOUT ROWID;

CREATE INDEX items_by_document ON items (document);
CREATE INDEX items_by_run ON items (run) WHERE run IS NOT NULL;
CREATE INDEX items_by_cell ON items (cell) WHERE cell IS NOT NULL;

CREATE TABLE assets (
    id             BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    kernel_session BLOB    NOT NULL CHECK (length(kernel_session) = 16),
    document       BLOB    NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
    item           BLOB    REFERENCES items (id) ON DELETE CASCADE,
    blob           BLOB    NOT NULL REFERENCES blobs (id),
    media_type     TEXT    NOT NULL CHECK (length(media_type) BETWEEN 3 AND 127),
    size           INTEGER NOT NULL CHECK (size BETWEEN 1 AND 100000000),
    created_at_ms  INTEGER NOT NULL
) STRICT, WITHOUT ROWID;

CREATE INDEX assets_by_blob ON assets (blob);
CREATE INDEX assets_by_item ON assets (item) WHERE item IS NOT NULL;

CREATE TABLE asset_uploads (
    id             BLOB    NOT NULL PRIMARY KEY CHECK (length(id) = 16),
    kernel_session BLOB    NOT NULL CHECK (length(kernel_session) = 16),
    document       BLOB    NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
    media_type     TEXT    NOT NULL CHECK (length(media_type) BETWEEN 3 AND 127),
    size           INTEGER NOT NULL CHECK (size BETWEEN 1 AND 100000000),
    received       INTEGER NOT NULL CHECK (received BETWEEN 0 AND size)
) STRICT, WITHOUT ROWID;

CREATE TABLE blob_garbage (
    id BLOB NOT NULL PRIMARY KEY CHECK (length(id) = 32)
) STRICT, WITHOUT ROWID;

-- An asset that goes (by itself, or with its item, run, cell, or document) may leave its blob
-- without an asset.
CREATE TRIGGER assets_gone AFTER DELETE ON assets
BEGIN INSERT OR IGNORE INTO blob_garbage (id) VALUES (OLD.blob); END;

CREATE TRIGGER kernel_sessions_end_assets AFTER UPDATE OF live ON kernel_sessions
WHEN OLD.live = 1 AND NEW.live = 0
BEGIN
    DELETE FROM assets WHERE kernel_session = NEW.id AND item IS NULL;
    DELETE FROM asset_uploads WHERE kernel_session = NEW.id;
END;
