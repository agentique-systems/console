//! The shared cache of recently read chunk files (spec §10.3 "Daemon, shared cache: recently
//! read output chunks, 64 MB").
//!
//! The daemon holds no output in memory beyond the tail of each kernel session not yet written
//! to its chunk file and this cache: lines are read from chunk files by range ([`super::read_lines`]), and the chunks
//! read last are kept, least recently used first out, within a byte budget. A cached chunk is
//! keyed by its stream and chunk number, which are never reused (`super::chunk_path`), so an
//! entry can never stand for another file. It is used only while it holds every line its row
//! in the line index describes: an open chunk that later commits extended is handed to the
//! loader, which adds only the frames appended since (`super::read_lines`), so following the
//! end of a growing stream reads each byte once.

use std::collections::{BTreeMap, HashMap};

use console_domain::output::OutputSource;

use super::chunk::Chunk;

/// Bytes of chunk files the cache holds (spec §10.3: 64 MB, *tunable*).
pub const CHUNK_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A chunk file: its stream and its number.
type Key = (OutputSource, u64);

/// Parsed chunk files, least recently used first out, within a byte budget. The bytes counted
/// are what a parsed chunk holds: the bytes its row records and its frame table.
pub(crate) struct ChunkCache {
    budget: usize,
    held: usize,
    clock: u64,
    entries: HashMap<Key, (Chunk, u64)>,
    by_use: BTreeMap<u64, Key>,
}

impl std::fmt::Debug for ChunkCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkCache")
            .field("budget", &self.budget)
            .field("held", &self.held)
            .field("chunks", &self.entries.len())
            .finish()
    }
}

impl ChunkCache {
    /// An empty cache that holds at most `budget` bytes, or one chunk when a single chunk is
    /// larger than that.
    pub(crate) fn new(budget: usize) -> Self {
        Self { budget, held: 0, clock: 0, entries: HashMap::new(), by_use: BTreeMap::new() }
    }

    /// Changes the budget; what no longer fits is dropped.
    pub(crate) fn set_budget(&mut self, budget: usize) {
        self.budget = budget;
        self.make_room(0);
    }

    /// Bytes held.
    pub(crate) fn held(&self) -> usize {
        self.held
    }

    /// The chunk `seq` of `source`, which must start at `first_line` and hold at least `lines`
    /// lines (its row in the line index): from the cache when the cached copy does, else from
    /// `load`, which is then cached. `load` gets the cached copy that holds fewer lines, if
    /// any, to extend.
    pub(crate) fn get_or_load<E>(
        &mut self,
        source: OutputSource,
        seq: u64,
        first_line: u64,
        lines: u64,
        load: impl FnOnce(Option<Chunk>) -> Result<Chunk, E>,
    ) -> Result<&Chunk, E> {
        self.clock += 1;
        let tick = self.clock;
        let key = (source, seq);
        let fresh = self.entries.get(&key).is_some_and(|(chunk, _)| {
            chunk.first_line() == first_line && chunk.lines() as u64 >= lines
        });
        if fresh {
            if let Some((_, used)) = self.entries.get_mut(&key) {
                self.by_use.remove(used);
                *used = tick;
                self.by_use.insert(tick, key);
            }
        } else {
            let stale = self.forget(&key);
            let chunk = load(stale)?;
            self.make_room(chunk.held_bytes());
            self.held += chunk.held_bytes();
            self.by_use.insert(tick, key);
            self.entries.insert(key, (chunk, tick));
        }
        // The entry is in the map: it was there, or it was just inserted and `make_room` ran
        // before the insertion, so nothing removed it.
        match self.entries.get(&key) {
            Some((chunk, _)) => Ok(chunk),
            None => unreachable!("the chunk was cached just above"),
        }
    }

    /// Drops the entry of `key`, if any, and returns it.
    fn forget(&mut self, key: &Key) -> Option<Chunk> {
        let (chunk, used) = self.entries.remove(key)?;
        self.by_use.remove(&used);
        self.held -= chunk.held_bytes();
        Some(chunk)
    }

    /// Drops the least recently used entries until `incoming` more bytes fit the budget, or
    /// nothing is left.
    fn make_room(&mut self, incoming: usize) {
        while self.held + incoming > self.budget {
            let Some((_, key)) = self.by_use.pop_first() else { break };
            if let Some((chunk, _)) = self.entries.remove(&key) {
                self.held -= chunk.held_bytes();
            }
        }
    }
}
