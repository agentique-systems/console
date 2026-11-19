//! The bounded cache of fetched output lines (spec §7.4 "may be cached forever by `(source,
//! index)`", §10.3 "GUI, per window: fetched lines cache 64 MB").
//!
//! Lines are immutable, so an entry never goes stale. It leaves the cache only by LRU
//! eviction when the byte budget is exceeded, or because the source or the line was removed
//! (retention, deleted cell).

use std::collections::{BTreeMap, HashMap};
use std::ops::Range;
use std::sync::Arc;

use console_domain::output::{Link, LogicalLine, OutputSource, StyleRun};

/// Default budget of the cache in bytes (spec §10.3, tunable).
pub const DEFAULT_LINE_CACHE_BYTES: usize = 64 * 1024 * 1024;

/// A line of a stream: the key lines are cached under.
pub type LineKey = (OutputSource, u64);

/// Fixed cost counted for every entry besides its text, styles, and links.
const ENTRY_OVERHEAD: usize = 96;

struct Entry {
    line: Arc<LogicalLine>,
    cost: usize,
    tick: u64,
}

/// An LRU cache of [`LogicalLine`] segments keyed by `(source, index)` with a byte budget.
///
/// Reads and writes are O(log n). Entries are counted by the memory they hold (text, style
/// runs, link targets, and a fixed overhead), so the budget bounds the process, not the
/// number of lines.
pub struct LineCache {
    budget: usize,
    bytes: usize,
    entries: HashMap<LineKey, Entry>,
    /// Entries by last use, oldest first.
    order: BTreeMap<u64, LineKey>,
    tick: u64,
}

/// The memory one line is counted as.
#[must_use]
pub fn line_cost(line: &LogicalLine) -> usize {
    let links: usize = line
        .text
        .links()
        .iter()
        .map(|link: &Link| std::mem::size_of::<Link>() + link.uri.len())
        .sum();
    ENTRY_OVERHEAD
        + line.text.text().len()
        + line.text.styles().len() * std::mem::size_of::<StyleRun>()
        + links
}

impl LineCache {
    /// An empty cache that holds at most `budget` bytes.
    #[must_use]
    pub fn new(budget: usize) -> Self {
        Self { budget, bytes: 0, entries: HashMap::new(), order: BTreeMap::new(), tick: 0 }
    }

    /// Bytes currently held.
    #[must_use]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// The byte budget.
    #[must_use]
    pub fn budget(&self) -> usize {
        self.budget
    }

    /// Number of cached lines.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing is cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// True when the line is cached. Does not count as a use.
    #[must_use]
    pub fn contains(&self, source: OutputSource, index: u64) -> bool {
        self.entries.contains_key(&(source, index))
    }

    /// The line, without counting as a use.
    #[must_use]
    pub fn peek(&self, source: OutputSource, index: u64) -> Option<&Arc<LogicalLine>> {
        self.entries.get(&(source, index)).map(|entry| &entry.line)
    }

    /// The line, counting as a use: it becomes the last to be evicted.
    pub fn get(&mut self, source: OutputSource, index: u64) -> Option<Arc<LogicalLine>> {
        let key = (source, index);
        self.tick += 1;
        let tick = self.tick;
        let entry = self.entries.get_mut(&key)?;
        self.order.remove(&entry.tick);
        entry.tick = tick;
        self.order.insert(tick, key);
        Some(Arc::clone(&entry.line))
    }

    /// Caches one line (replacing an earlier copy of the same key, which is identical by
    /// spec P-06) and evicts least recently used lines until the budget holds. Returns the
    /// evicted keys. A line larger than the whole budget is not cached and is returned as
    /// evicted.
    pub fn insert(&mut self, source: OutputSource, index: u64, line: LogicalLine) -> Vec<LineKey> {
        let key = (source, index);
        let cost = line_cost(&line);
        self.remove(&key);
        if cost > self.budget {
            return vec![key];
        }
        self.tick += 1;
        self.entries.insert(key, Entry { line: Arc::new(line), cost, tick: self.tick });
        self.order.insert(self.tick, key);
        self.bytes += cost;
        let mut evicted = Vec::new();
        while self.bytes > self.budget {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.bytes -= entry.cost;
            }
            evicted.push(oldest);
        }
        evicted
    }

    /// Caches the lines `first..first + lines.len()` of a stream; returns the evicted keys.
    pub fn insert_range(
        &mut self,
        source: OutputSource,
        first: u64,
        lines: Vec<LogicalLine>,
    ) -> Vec<LineKey> {
        let mut evicted = Vec::new();
        for (offset, line) in (0u64..).zip(lines) {
            evicted.extend(self.insert(source, first.saturating_add(offset), line));
        }
        evicted
    }

    /// The parts of `range` that are not cached, in order.
    #[must_use]
    pub fn missing(&self, source: OutputSource, range: Range<u64>) -> Vec<Range<u64>> {
        let mut gaps: Vec<Range<u64>> = Vec::new();
        for index in range {
            if self.contains(source, index) {
                continue;
            }
            match gaps.last_mut() {
                Some(last) if last.end == index => last.end += 1,
                _ => gaps.push(index..index + 1),
            }
        }
        gaps
    }

    fn remove(&mut self, key: &LineKey) -> bool {
        match self.entries.remove(key) {
            Some(entry) => {
                self.bytes -= entry.cost;
                self.order.remove(&entry.tick);
                true
            }
            None => false,
        }
    }

    /// Drops every line of a source (its cell or run was deleted).
    pub fn remove_source(&mut self, source: OutputSource) {
        self.retain(|key| key.0 != source);
    }

    /// Drops the lines of a source below `first_line` (removed by retention or a clear,
    /// spec §10.3).
    pub fn remove_below(&mut self, source: OutputSource, first_line: u64) {
        self.retain(|key| key.0 != source || key.1 >= first_line);
    }

    /// Drops everything.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
        self.bytes = 0;
    }

    /// O(entries); only for removals, which are rare.
    fn retain(&mut self, keep: impl Fn(&LineKey) -> bool) {
        let doomed: Vec<LineKey> = self.entries.keys().filter(|key| !keep(key)).copied().collect();
        for key in doomed {
            self.remove(&key);
        }
    }
}

#[cfg(test)]
mod tests {
    use console_domain::ids::{CellId, RunId};
    use console_domain::output::StyledText;
    use proptest::prelude::*;

    use super::*;

    fn line(text: &str) -> LogicalLine {
        LogicalLine { text: StyledText::plain(text).unwrap(), cells: 0, continues: false }
    }

    fn run() -> OutputSource {
        OutputSource::Run(RunId::new())
    }

    #[test]
    fn a_line_is_found_by_source_and_index() {
        let mut cache = LineCache::new(10_000);
        let (a, b) = (run(), OutputSource::Cell(CellId::new()));
        cache.insert(a, 0, line("zero"));
        cache.insert(b, 0, line("other"));
        assert_eq!(cache.get(a, 0).unwrap().text.text(), "zero");
        assert_eq!(cache.get(b, 0).unwrap().text.text(), "other");
        assert!(cache.get(a, 1).is_none());
        assert_eq!(cache.len(), 2);
    }

    #[test]
    fn the_least_recently_used_line_is_evicted_first() {
        let one = line_cost(&line("xxxx"));
        let mut cache = LineCache::new(one * 3);
        let source = run();
        for i in 0..3 {
            cache.insert(source, i, line("xxxx"));
        }
        // Touch line 0, so line 1 is now the oldest.
        assert!(cache.get(source, 0).is_some());
        let evicted = cache.insert(source, 3, line("xxxx"));
        assert_eq!(evicted, vec![(source, 1)]);
        assert!(cache.contains(source, 0) && !cache.contains(source, 1));
        assert!(cache.bytes() <= cache.budget());
    }

    #[test]
    fn a_line_larger_than_the_budget_is_not_cached() {
        let mut cache = LineCache::new(50);
        let source = run();
        assert_eq!(cache.insert(source, 0, line("x")), vec![(source, 0)]);
        assert!(cache.is_empty());
        assert_eq!(cache.bytes(), 0);
    }

    #[test]
    fn missing_reports_the_uncached_stretches() {
        let mut cache = LineCache::new(100_000);
        let source = run();
        cache.insert_range(source, 5, vec![line("a"), line("b"), line("c")]);
        assert_eq!(cache.missing(source, 0..10), vec![0..5, 8..10]);
        assert!(cache.missing(source, 5..8).is_empty());
    }

    #[test]
    fn removing_a_source_or_the_lines_below_a_line_frees_their_bytes() {
        let mut cache = LineCache::new(100_000);
        let (a, b) = (run(), run());
        cache.insert_range(a, 0, vec![line("a"), line("b"), line("c")]);
        cache.insert_range(b, 0, vec![line("x")]);
        cache.remove_below(a, 2);
        assert!(!cache.contains(a, 1) && cache.contains(a, 2));
        cache.remove_source(a);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.bytes(), line_cost(&line("x")));
        cache.clear();
        assert_eq!(cache.bytes(), 0);
    }

    proptest! {
        #[test]
        fn the_budget_always_holds_and_the_byte_count_is_exact(
            budget in 100usize..2_000,
            ops in prop::collection::vec((0u64..30, 0usize..60), 0..120),
        ) {
            let mut cache = LineCache::new(budget);
            let source = run();
            for (index, len) in ops {
                cache.insert(source, index, line(&"x".repeat(len)));
                prop_assert!(cache.bytes() <= budget);
                let counted: usize = cache.entries.values().map(|e| e.cost).sum();
                prop_assert_eq!(counted, cache.bytes());
                prop_assert_eq!(cache.order.len(), cache.entries.len());
            }
        }
    }
}
