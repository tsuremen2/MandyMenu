//! Ahead's prefix-maximum lookup from avatarmanz c83e54c80, with a
//! default-off switch. No query/reset or parallel-asking experiments.

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let env = *ON.get_or_init(|| std::env::var_os("VICTORY_ASK_HALVING").is_some_and(|v| v == "1"));
    victory_core::flip::ASK_HALVING.on(env)
}

/// The page ranges of Journal::ahead, by their starts, and for each the
/// furthest end of it and those before it: whether one holds a range is
/// found in a few steps. Each refresh asked it two or three times, through
/// all of the ranges (10,000 refreshes a frame, a few hundred ranges).
pub(super) struct Ahead {
    ranges: Vec<(usize, usize)>,
    most: Vec<usize>,
}

impl Ahead {
    pub(super) const fn new() -> Ahead {
        Ahead {
            ranges: Vec::new(),
            most: Vec::new(),
        }
    }

    pub(super) fn set(&mut self, ranges: Vec<(usize, usize)>) {
        self.set_mode(ranges, on());
    }

    fn set_mode(&mut self, mut ranges: Vec<(usize, usize)>, enabled: bool) {
        self.most.clear();
        if enabled {
            ranges.sort_unstable();
            let mut most = 0;
            self.most.extend(ranges.iter().map(|r| {
                most = most.max(r.1);
                most
            }));
        }
        self.ranges = ranges;
    }

    pub(super) fn clear(&mut self) {
        self.ranges.clear();
        self.most.clear();
    }

    pub(super) fn take(&mut self) -> Vec<(usize, usize)> {
        self.most.clear();
        std::mem::take(&mut self.ranges)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    /// Whether one of the ranges holds pages `[first, last)`.
    pub(super) fn holds(&self, first: usize, last: usize) -> bool {
        self.holds_mode(first, last, on())
    }

    fn holds_mode(&self, first: usize, last: usize, enabled: bool) -> bool {
        // A flip may precede the next set. An unindexed answer stays valid
        // through the linear path; disabling uses it too. No query is lost
        // or forced by a flip, and off does not sort or build an index.
        if !enabled || self.most.len() != self.ranges.len() {
            return self.ranges.iter().any(|&(a, b)| a <= first && last <= b);
        }
        // Those that start at `first` or before; of them the furthest end.
        let n = self.ranges.partition_point(|r| r.0 <= first);
        n > 0 && self.most[n - 1] >= last
    }
}

/// The indexed half of ask_rest. Keep its already-asked ranges immutable
/// while collecting successful singles; no re-sort after each kernel call.
/// Singles still use the same serial read/reset and deduplication as before.
pub(super) fn remaining(
    ranges: &[(usize, usize)],
    ahead: Vec<(usize, usize)>,
) -> (Vec<(usize, usize)>, Vec<(usize, u16)>) {
    let mut held_ahead = Ahead::new();
    held_ahead.set(ahead);
    let mut alone_ranges = Vec::new();
    let mut written = Vec::new();
    for &(start, end) in ranges {
        if start >= end || super::published(start, end) {
            continue;
        }
        let (first, last) = (start / super::PAGE, end.div_ceil(super::PAGE));
        if !held_ahead.holds(first, last)
            && !alone_ranges.iter().any(|&(a, b)| a <= first && last <= b)
            && let Some(pages) = super::kernel_written(first, last)
        {
            written.extend(pages);
            alone_ranges.push((first, last));
        }
    }
    let mut ahead = held_ahead.take();
    ahead.extend(alone_ranges);
    (ahead, written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_asked_ahead_hold_what_lies_in_one_of_them() {
        // Unsorted, nested, duplicate starts, overlapping, touching and gaps.
        let all = [
            (10, 20),
            (12, 14),
            (30, 40),
            (15, 35),
            (50, 51),
            (10, 13),
            (40, 45),
        ];
        for built_on in [false, true] {
            let mut ahead = Ahead::new();
            ahead.set_mode(all.to_vec(), built_on);
            for read_on in [false, true] {
                for first in 0..60 {
                    for last in first + 1..62 {
                        let slow = all.iter().any(|&(a, b)| a <= first && last <= b);
                        assert_eq!(
                            ahead.holds_mode(first, last, read_on),
                            slow,
                            "{first}..{last}, {built_on}/{read_on}"
                        );
                    }
                }
            }
            if !built_on {
                assert_eq!(ahead.ranges, all, "off must preserve the old vector order");
                assert!(ahead.most.is_empty());
            }
            assert_eq!(ahead.take().len(), all.len());
            assert!(ahead.is_empty() && !ahead.holds_mode(10, 11, true));
        }
        assert!(!Ahead::new().holds_mode(0, 1, true));
    }

    #[test]
    fn prefix_maximum_does_not_join_adjacent_or_overlapping_answers() {
        let mut ahead = Ahead::new();
        ahead.set_mode(vec![(1, 10), (3, 4), (9, 15), (15, 20)], true);
        assert!(
            ahead.holds_mode(5, 10, true),
            "an earlier enclosing range beats the nearer nested one"
        );
        assert!(
            !ahead.holds_mode(1, 15, true),
            "overlap does not certify the union"
        );
        assert!(
            !ahead.holds_mode(9, 20, true),
            "adjacency does not certify the union"
        );
        ahead.clear();
        assert!(ahead.is_empty() && !ahead.holds_mode(3, 4, true));
        ahead.set_mode(vec![(usize::MAX - 2, usize::MAX)], true);
        assert!(!ahead.holds_mode(3, 4, true));
        assert!(ahead.holds_mode(usize::MAX - 1, usize::MAX, true));
    }
}
