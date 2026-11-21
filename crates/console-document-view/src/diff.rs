//! A bounded line diff of two runs' outputs (spec §3.6 "Compare runs", F-027, §10.3).
//!
//! [`diff_lines`] compares two sequences of lines with Myers' O(ND) algorithm, after the
//! common start and end are set aside. What it allocates is bounded whatever the outputs hold
//! (spec §10.3 "no unbounded allocation"):
//!
//! * at most [`DiffLimits::max_lines`] lines and [`DiffLimits::max_bytes`] bytes of each side
//!   are compared; a longer side is compared up to there and [`Diff::cut`] says so;
//! * the search gives up after [`DiffLimits::max_edits`] differences
//!   ([`Diff::too_different`]); its trace then holds at most `(max_edits + 1)²` positions.
//!
//! The result refers to the lines by index and copies no text. [`side_by_side`] pairs the lines
//! of the two sides into the rows of a side-by-side view.

use std::ops::Range;

/// How much a diff compares at most *(tunable)*.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiffLimits {
    /// Lines of each side.
    pub max_lines: usize,
    /// Bytes of each side, line breaks counted.
    pub max_bytes: usize,
    /// Differences (removed plus added lines) before the diff gives up.
    pub max_edits: usize,
}

impl Default for DiffLimits {
    fn default() -> Self {
        Self { max_lines: 20_000, max_bytes: 4 << 20, max_edits: 1_000 }
    }
}

/// One step of a diff, from the first side (`old`) to the second (`new`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffOp {
    /// Line `old` of the first side is line `new` of the second.
    Same {
        /// Its index in the first side.
        old: usize,
        /// Its index in the second side.
        new: usize,
    },
    /// Line `old` of the first side is not in the second.
    Removed {
        /// Its index in the first side.
        old: usize,
    },
    /// Line `new` of the second side is not in the first.
    Added {
        /// Its index in the second side.
        new: usize,
    },
}

/// The diff of two sequences of lines ([`diff_lines`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diff {
    /// The steps, in order: every compared line of both sides once. Empty when
    /// [`Self::too_different`].
    pub ops: Vec<DiffOp>,
    /// How many lines of each side were compared: all of them unless [`Self::cut`].
    pub compared: (usize, usize),
    /// A side had more than the limits allow: only its start was compared.
    pub cut: bool,
    /// The sides differ in more than [`DiffLimits::max_edits`] lines: there is no
    /// line-by-line diff.
    pub too_different: bool,
    /// Lines of the first side that are not in the second.
    pub removed: usize,
    /// Lines of the second side that are not in the first.
    pub added: usize,
}

impl Diff {
    /// Whether the compared lines of both sides are the same.
    #[must_use]
    pub fn is_same(&self) -> bool {
        !self.too_different && self.removed == 0 && self.added == 0
    }
}

/// How many lines of `lines` fit the limits, and whether that is fewer than all of them.
fn within<S: AsRef<str>>(lines: &[S], limits: DiffLimits) -> (usize, bool) {
    let mut bytes = 0usize;
    for (index, line) in lines.iter().enumerate() {
        bytes = bytes.saturating_add(line.as_ref().len()).saturating_add(1);
        if index >= limits.max_lines || bytes > limits.max_bytes {
            return (index, true);
        }
    }
    (lines.len(), false)
}

/// The diff of `old` and `new`, line by line, within `limits` (see the module documentation).
#[must_use]
pub fn diff_lines<S: AsRef<str>>(old: &[S], new: &[S], limits: DiffLimits) -> Diff {
    let (old_len, old_cut) = within(old, limits);
    let (new_len, new_cut) = within(new, limits);
    let eq = |i: usize, j: usize| old[i].as_ref() == new[j].as_ref();
    let mut prefix = 0;
    while prefix < old_len && prefix < new_len && eq(prefix, prefix) {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old_len - prefix
        && suffix < new_len - prefix
        && eq(old_len - 1 - suffix, new_len - 1 - suffix)
    {
        suffix += 1;
    }
    let middle = myers(prefix..old_len - suffix, prefix..new_len - suffix, &eq, limits.max_edits);
    let mut diff =
        Diff { compared: (old_len, new_len), cut: old_cut || new_cut, ..Diff::default() };
    let Some(middle) = middle else {
        diff.too_different = true;
        diff.removed = old_len - prefix - suffix;
        diff.added = new_len - prefix - suffix;
        return diff;
    };
    let mut ops = Vec::with_capacity(prefix + middle.len() + suffix);
    ops.extend((0..prefix).map(|i| DiffOp::Same { old: i, new: i }));
    ops.extend(middle);
    ops.extend(
        (0..suffix).map(|i| DiffOp::Same { old: old_len - suffix + i, new: new_len - suffix + i }),
    );
    diff.removed = ops.iter().filter(|op| matches!(op, DiffOp::Removed { .. })).count();
    diff.added = ops.iter().filter(|op| matches!(op, DiffOp::Added { .. })).count();
    diff.ops = ops;
    diff
}

/// The shortest edit script from lines `a` of the first side to lines `b` of the second
/// (Myers 1986), or `None` when it has more than `max_edits` steps that are not `Same`.
fn myers(
    a: Range<usize>,
    b: Range<usize>,
    eq: &impl Fn(usize, usize) -> bool,
    max_edits: usize,
) -> Option<Vec<DiffOp>> {
    let (n, m) = (a.len(), b.len());
    let max = n.saturating_add(m).min(max_edits);
    // `v[k + offset]`: the furthest `x` reached on diagonal `k = x - y`. Diagonals run from
    // `-max - 1` to `max + 1` (the step looks at both neighbours).
    let offset = max + 1;
    let mut v = vec![0usize; 2 * max + 3];
    // After step `d`, the values of diagonals `-d..=d`: at most `(max + 1)²` in all.
    let mut trace: Vec<Vec<usize>> = Vec::new();
    for d in 0..=max {
        let mut k = offset - d;
        while k <= offset + d {
            let down = k == offset - d || (k != offset + d && v[k - 1] < v[k + 1]);
            let mut x = if down { v[k + 1] } else { v[k - 1] + 1 };
            // `y = x - (k - offset)`, never below 0 on a reachable diagonal.
            let mut y = (x + offset).saturating_sub(k);
            while x < n && y < m && eq(a.start + x, b.start + y) {
                x += 1;
                y += 1;
            }
            v[k] = x;
            if x >= n && y >= m {
                trace.push(v[offset - d..=offset + d].to_vec());
                return Some(backtrack(&trace, &a, &b));
            }
            k += 2;
        }
        trace.push(v[offset - d..=offset + d].to_vec());
    }
    None
}

/// The steps that led to the end of both sides, from the trace of [`myers`], in order.
fn backtrack(trace: &[Vec<usize>], a: &Range<usize>, b: &Range<usize>) -> Vec<DiffOp> {
    // Diagonal `k` (`x - y`) of step `d` is at index `k + d` of `trace[d]`.
    let at = |d: usize, k: isize| trace[d][(k + d as isize) as usize];
    let (mut x, mut y) = (a.len(), b.len());
    let mut ops = Vec::new();
    for d in (1..trace.len()).rev() {
        let k = x as isize - y as isize;
        let di = d as isize;
        let down = k == -di || (k != di && at(d - 1, k - 1) < at(d - 1, k + 1));
        let prev_k = if down { k + 1 } else { k - 1 };
        let prev_x = at(d - 1, prev_k);
        let prev_y = (prev_x as isize - prev_k) as usize;
        let (step_x, step_y) = if down { (prev_x, prev_y + 1) } else { (prev_x + 1, prev_y) };
        while x > step_x && y > step_y {
            x -= 1;
            y -= 1;
            ops.push(DiffOp::Same { old: a.start + x, new: b.start + y });
        }
        if down {
            y -= 1;
            ops.push(DiffOp::Added { new: b.start + y });
        } else {
            x -= 1;
            ops.push(DiffOp::Removed { old: a.start + x });
        }
    }
    while x > 0 && y > 0 {
        x -= 1;
        y -= 1;
        ops.push(DiffOp::Same { old: a.start + x, new: b.start + y });
    }
    ops.reverse();
    ops
}

/// One row of a side-by-side view: a line of each side, or of one of them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SideBySideRow {
    /// The line of the first side, if the row has one.
    pub old: Option<usize>,
    /// The line of the second side, if the row has one.
    pub new: Option<usize>,
    /// The row is not the same on both sides.
    pub changed: bool,
}

/// The rows of a side-by-side view of `diff`: equal lines side by side, and each stretch of
/// changes as its removed lines beside its added ones. A diff that is
/// [`too_different`](Diff::too_different) is shown line beside line, every row marked changed.
/// At most `compared.0 + compared.1` rows.
#[must_use]
pub fn side_by_side(diff: &Diff) -> Vec<SideBySideRow> {
    let (old_len, new_len) = diff.compared;
    if diff.too_different {
        return (0..old_len.max(new_len))
            .map(|i| SideBySideRow {
                old: (i < old_len).then_some(i),
                new: (i < new_len).then_some(i),
                changed: true,
            })
            .collect();
    }
    let mut rows = Vec::with_capacity(old_len.max(new_len));
    let (mut removed, mut added) = (Vec::new(), Vec::new());
    let flush =
        |rows: &mut Vec<SideBySideRow>, removed: &mut Vec<usize>, added: &mut Vec<usize>| {
            for i in 0..removed.len().max(added.len()) {
                rows.push(SideBySideRow {
                    old: removed.get(i).copied(),
                    new: added.get(i).copied(),
                    changed: true,
                });
            }
            removed.clear();
            added.clear();
        };
    for op in &diff.ops {
        match *op {
            DiffOp::Same { old, new } => {
                flush(&mut rows, &mut removed, &mut added);
                rows.push(SideBySideRow { old: Some(old), new: Some(new), changed: false });
            }
            DiffOp::Removed { old } => removed.push(old),
            DiffOp::Added { new } => added.push(new),
        }
    }
    flush(&mut rows, &mut removed, &mut added);
    rows
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn diff(old: &[&str], new: &[&str]) -> Diff {
        diff_lines(old, new, DiffLimits::default())
    }

    /// The first side again from the steps (`Same` and `Removed`), and the second (`Same` and
    /// `Added`).
    fn sides<'a>(diff: &Diff, old: &[&'a str], new: &[&'a str]) -> (Vec<&'a str>, Vec<&'a str>) {
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for op in &diff.ops {
            match *op {
                DiffOp::Same { old: i, new: j } => {
                    assert_eq!(old[i], new[j], "a `Same` step joins equal lines");
                    a.push(old[i]);
                    b.push(new[j]);
                }
                DiffOp::Removed { old: i } => a.push(old[i]),
                DiffOp::Added { new: j } => b.push(new[j]),
            }
        }
        (a, b)
    }

    /// The length of the longest common subsequence, by dynamic programming (small inputs).
    fn lcs(a: &[&str], b: &[&str]) -> usize {
        let mut table = vec![vec![0usize; b.len() + 1]; a.len() + 1];
        for i in (0..a.len()).rev() {
            for j in (0..b.len()).rev() {
                table[i][j] = if a[i] == b[j] {
                    table[i + 1][j + 1] + 1
                } else {
                    table[i + 1][j].max(table[i][j + 1])
                };
            }
        }
        table[0][0]
    }

    #[test]
    fn equal_outputs_are_the_same() {
        let lines = ["running 3 tests", "test a ... ok", "test result: ok"];
        let found = diff(&lines, &lines);
        assert!(found.is_same());
        assert_eq!(found.ops.len(), 3);
        assert_eq!(found.compared, (3, 3));
        assert!(!found.cut && !found.too_different);
        assert!(diff::<&str>(&[], &[]).is_same());
    }

    /// Scenario B: `cargo test` failed, `cargo test parser` passed.
    #[test]
    fn a_changed_test_run_shows_what_was_removed_and_added() {
        let old = [
            "running 3 tests",
            "test tests::adds ... FAILED",
            "test tests::parser_reads_a_number ... ok",
            "test result: FAILED. 1 passed; 1 failed",
        ];
        let new = [
            "running 1 test",
            "test tests::parser_reads_a_number ... ok",
            "test result: ok. 1 passed; 0 failed",
        ];
        let found = diff(&old, &new);
        let same: Vec<DiffOp> =
            found.ops.iter().copied().filter(|op| matches!(op, DiffOp::Same { .. })).collect();
        assert_eq!(same, [DiffOp::Same { old: 2, new: 1 }]);
        assert_eq!((found.removed, found.added), (3, 2));
        assert_eq!(sides(&found, &old, &new), (old.to_vec(), new.to_vec()));
        let rows = side_by_side(&found);
        assert_eq!(
            rows,
            [
                SideBySideRow { old: Some(0), new: Some(0), changed: true },
                SideBySideRow { old: Some(1), new: None, changed: true },
                SideBySideRow { old: Some(2), new: Some(1), changed: false },
                SideBySideRow { old: Some(3), new: Some(2), changed: true },
            ]
        );
    }

    #[test]
    fn one_side_empty() {
        let found = diff(&["a", "b"], &[]);
        assert_eq!(found.ops, [DiffOp::Removed { old: 0 }, DiffOp::Removed { old: 1 }]);
        let found = diff(&[], &["a"]);
        assert_eq!(found.ops, [DiffOp::Added { new: 0 }]);
        assert_eq!(
            side_by_side(&found),
            [SideBySideRow { old: None, new: Some(0), changed: true }]
        );
    }

    /// Spec §10.3: a huge output is compared only up to the limits, and the diff says so.
    #[test]
    fn a_side_beyond_the_limits_is_cut_and_says_so() {
        let limits = DiffLimits { max_lines: 10, max_bytes: 1 << 20, max_edits: 100 };
        let old: Vec<String> = (0..1_000_000).map(|i| format!("line {i}")).collect();
        let found = diff_lines(&old, &old, limits);
        assert!(found.cut);
        assert_eq!(found.compared, (10, 10));
        assert_eq!(found.ops.len(), 10, "only the compared lines");

        // Bytes count too: three 10-byte lines and their breaks fit in 40 bytes, a fourth not.
        let limits = DiffLimits { max_lines: 100, max_bytes: 40, max_edits: 100 };
        let lines = ["0123456789"; 8];
        let found = diff_lines(&lines, &lines[..2], limits);
        assert!(found.cut);
        assert_eq!(found.compared, (3, 2));
        assert_eq!(found.added, 0);
        assert_eq!(found.removed, 1);
    }

    /// Spec §10.3: two outputs that differ everywhere are not searched beyond the bound.
    #[test]
    fn outputs_that_differ_too_much_have_no_line_diff() {
        let limits = DiffLimits { max_lines: 100_000, max_bytes: 64 << 20, max_edits: 50 };
        let old: Vec<String> = (0..10_000).map(|i| format!("a {i}")).collect();
        let new: Vec<String> = (0..10_000).map(|i| format!("b {i}")).collect();
        let found = diff_lines(&old, &new, limits);
        assert!(found.too_different);
        assert!(found.ops.is_empty());
        assert_eq!((found.removed, found.added), (10_000, 10_000));
        let rows = side_by_side(&found);
        assert_eq!(rows.len(), 10_000);
        assert!(rows.iter().all(|row| row.changed));

        // Exactly at the bound it is found.
        let old = ["x"; 25];
        let new = ["y"; 25];
        let limits = DiffLimits { max_edits: 50, ..DiffLimits::default() };
        let found = diff_lines(&old, &new, limits);
        assert!(!found.too_different);
        assert_eq!((found.removed, found.added), (25, 25));
    }

    proptest! {
        /// The steps rebuild both sides, and are as few as the longest common subsequence
        /// allows (the diff is minimal).
        #[test]
        fn a_diff_rebuilds_both_sides_and_is_minimal(
            old in proptest::collection::vec(0u8..4, 0..24),
            new in proptest::collection::vec(0u8..4, 0..24),
        ) {
            let names = ["a", "b", "c", "d"];
            let old: Vec<&str> = old.iter().map(|i| names[*i as usize]).collect();
            let new: Vec<&str> = new.iter().map(|i| names[*i as usize]).collect();
            let found = diff(&old, &new);
            let (a, b) = sides(&found, &old, &new);
            prop_assert_eq!(&a, &old);
            prop_assert_eq!(&b, &new);
            let common = lcs(&old, &new);
            prop_assert_eq!(found.removed, old.len() - common);
            prop_assert_eq!(found.added, new.len() - common);
            // Side by side shows every line of each side once, in order.
            let rows = side_by_side(&found);
            let left: Vec<usize> = rows.iter().filter_map(|row| row.old).collect();
            let right: Vec<usize> = rows.iter().filter_map(|row| row.new).collect();
            prop_assert_eq!(left, (0..old.len()).collect::<Vec<_>>());
            prop_assert_eq!(right, (0..new.len()).collect::<Vec<_>>());
        }
    }
}
