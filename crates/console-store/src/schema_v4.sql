-- Console store schema, version 4: surfaces being deleted (spec §3.10 "Delete surface").
--
-- A surface whose kernel was live when its deletion was asked for goes once that kernel has
-- ended. The daemon marks it here in the transaction that records the kernel's end, so the
-- deletion is durable when it is answered, and a daemon that starts after a crash carries it
-- out. The mark goes with the surface.

CREATE TABLE surface_deletions (
    surface BLOB NOT NULL PRIMARY KEY REFERENCES surfaces (id) ON DELETE CASCADE
) STRICT, WITHOUT ROWID;
