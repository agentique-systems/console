-- Console store schema, version 3: the burst number of an output cell (spec §4.5 rule 2).
--
-- Background output comes in bursts the session host numbers; each burst gets an `Output`
-- cell of its own. The number is kept with the cell's output stream, so that a daemon that
-- restarts while a burst's cell takes lines continues that burst in it, and gives the next
-- burst a new cell. NULL for runs, for startup output, and for cells stored before version 3
-- (whose burst is unknown: the next burst gets a new cell). A burst number never changes.

ALTER TABLE output_streams ADD COLUMN burst INTEGER CHECK (burst >= 0);

CREATE TRIGGER output_streams_burst BEFORE UPDATE OF burst ON output_streams
WHEN (NEW.burst IS NOT NULL AND NEW.run IS NOT NULL)
  OR (OLD.burst IS NOT NULL AND NEW.burst IS NOT OLD.burst)
BEGIN SELECT RAISE(ABORT, 'a burst number belongs to an output cell and never changes'); END;
