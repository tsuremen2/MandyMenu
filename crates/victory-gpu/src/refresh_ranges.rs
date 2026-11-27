//! PR #2428's sorted pending ranges, with fxceless 78914980's zero gap
//! for unwatched copies. Keep the usual single range inline.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Ranges {
    #[default]
    Empty,
    One((usize, usize)),
    Many(Vec<(usize, usize)>),
}

impl Ranges {
    pub(crate) fn iter(&self) -> std::slice::Iter<'_, (usize, usize)> {
        self.as_slice().iter()
    }

    pub(crate) fn as_slice(&self) -> &[(usize, usize)] {
        match self {
            Self::Empty => &[],
            Self::One(r) => std::slice::from_ref(r),
            Self::Many(rs) => rs,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub(crate) fn note(&self) {
        use crate::copyfix::{Count, add};
        add(Count::RefreshRanges, self.as_slice().len());
        add(Count::RefreshBytes, self.iter().map(|&(a, b)| b - a).sum());
        if let (Some(first), Some(last)) = (self.as_slice().first(), self.as_slice().last()) {
            add(Count::RefreshEnvelope, last.1 - first.0);
        }
    }

    // Coverage must lie in ONE copied range. Never bridge separately
    // copied halves: neither refresh may have guarded the whole page.
    pub(crate) fn covers(&self, from: usize, to: usize) -> bool {
        self.iter().any(|&(a, b)| a <= from && to <= b)
    }

    /// Take whole pending ranges that meet a write, leaving disjoint ranges
    /// of the same copy pending too. A single range needs no allocation.
    pub(crate) fn take_overlapping(&mut self, written: &[(usize, usize)]) -> Self {
        let meets = |(a, b): (usize, usize)| {
            written.iter().any(|&(c, d)| c < d && a < d && c < b)
        };
        match self {
            Self::Empty => Self::Empty,
            Self::One(r) => {
                if meets(*r) { std::mem::take(self) } else { Self::Empty }
            }
            Self::Many(ranges) => {
                let mut selected = Self::Empty;
                ranges.retain(|&(a, b)| {
                    if !meets((a, b)) { return true; }
                    selected.push(a, b, 0);
                    false
                });
                match ranges.as_slice() {
                    [] => *self = Self::Empty,
                    [r] => *self = Self::One(*r),
                    _ => {}
                }
                selected
            }
        }
    }

    /// Subtract writes without filling gaps or forgetting unaffected bytes.
    /// `written` is sorted and joined, including all physical aliases.
    pub(crate) fn exclude(&mut self, written: &[(usize, usize)]) {
        if !self.iter().any(|&(a, b)| written.iter().any(|&(c, d)| a < d && c < b)) {
            return;
        }
        let mut kept = Self::Empty;
        for &(a, b) in self.iter() {
            let mut from = a;
            for &(c, d) in written {
                if c >= b { break; }
                if d <= from { continue; }
                kept.push(from, c.min(b), 0);
                from = from.max(d);
                if from >= b { break; }
            }
            kept.push(from, b, 0);
        }
        *self = kept;
    }

    /// gap=usize::MAX is the old min/max span; PAGE is a watched pending
    /// range; zero merges only overlaps/touching ranges (unwatched).
    pub(crate) fn push(&mut self, from: usize, to: usize, gap: usize) {
        if from >= to {
            return;
        }
        match self {
            Self::Empty => *self = Self::One((from, to)),
            Self::One((a, b)) if *a <= to.saturating_add(gap) && from <= b.saturating_add(gap) => {
                *a = (*a).min(from);
                *b = (*b).max(to);
            }
            Self::One(r) => {
                let mut rs = vec![*r, (from, to)];
                rs.sort_unstable();
                *self = Self::Many(rs);
            }
            Self::Many(rs) => {
                push_range(rs, gap, from, to);
                if rs.len() == 1 {
                    *self = Self::One(rs[0]);
                }
            }
        }
    }
}

/// The pending-range union from PR #2428. Input is sorted and already
/// coalesced with this gap, so a bridge absorbs every adjacent range.
fn push_range(ranges: &mut Vec<(usize, usize)>, gap: usize, address: usize, end: usize) {
    let (mut from, mut to) = (address, end);
    let mut i = 0;
    while i < ranges.len() {
        let (a, e) = ranges[i];
        if a <= to.saturating_add(gap) && from <= e.saturating_add(gap) {
            ranges.remove(i);
            from = from.min(a);
            to = to.max(e);
        } else {
            i += 1;
        }
    }
    ranges.push((from, to));
    ranges.sort_unstable();
}

pub(crate) fn gap(disjoint: bool, unwatched: bool) -> usize {
    if !disjoint {
        usize::MAX
    } else if unwatched {
        0
    } else {
        crate::watch::PAGE
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const PAGE: usize = crate::watch::PAGE;

    #[test]
    fn taking_overlapping_refreshes_preserves_disjoint_ranges_and_boundaries() {
        let mut ranges = Ranges::Many(vec![(10, 20), (30, 40), (50, 60), (70, 80)]);
        let selected = ranges.take_overlapping(&[(20, 30), (35, 36), (60, 71)]);
        assert_eq!(selected.as_slice(), [(30, 40), (70, 80)]);
        assert_eq!(ranges.as_slice(), [(10, 20), (50, 60)]);
        assert!(ranges.take_overlapping(&[(12, 12)]).is_empty());
        assert_eq!(ranges.take_overlapping(&[(0, 50)]).as_slice(), [(10, 20)]);
        assert_eq!(ranges, Ranges::One((50, 60)));
        assert_eq!(ranges.take_overlapping(&[(59, 61)]).as_slice(), [(50, 60)]);
        assert!(ranges.is_empty());
    }

    #[test]
    fn excluding_writes_splits_coverage_without_bridging_holes() {
        let mut ranges = Ranges::Many(vec![(10, 30), (40, 60), (80, 90)]);
        ranges.exclude(&[(0, 12), (18, 22), (28, 42), (50, 70)]);
        assert_eq!(ranges.as_slice(), [(12, 18), (22, 28), (42, 50), (80, 90)]);
        assert!(!ranges.covers(12, 28));
        ranges.exclude(&[(0, usize::MAX)]);
        assert!(ranges.is_empty());
    }

    #[test]
    fn distant_ranges_thresholds_bridges_and_duplicates() {
        let mut r = Ranges::default();
        for (a, b) in [(8 * PAGE, 9 * PAGE), (0, PAGE), (3 * PAGE + 1, 4 * PAGE)] {
            r.push(a, b, PAGE);
        }
        assert_eq!(
            r.as_slice(),
            [(0, PAGE), (3 * PAGE + 1, 4 * PAGE), (8 * PAGE, 9 * PAGE)]
        );
        r.push(2 * PAGE, 3 * PAGE, PAGE); // exactly PAGE joins
        assert_eq!(r.as_slice(), [(0, 4 * PAGE), (8 * PAGE, 9 * PAGE)]);
        assert!(!r.covers(4 * PAGE, 8 * PAGE));
        r.push(5 * PAGE, 7 * PAGE, PAGE);
        r.push(5 * PAGE, 7 * PAGE, PAGE);
        assert_eq!(r, Ranges::One((0, 9 * PAGE)));
        r.push(3, 3, PAGE);
        assert_eq!(r, Ranges::One((0, 9 * PAGE)));
    }

    #[test]
    fn unwatched_ranges_keep_every_gap_and_off_restores_span() {
        for (enabled, unwatched, expected) in [(true, true, 2), (true, false, 1), (false, true, 1)]
        {
            let mut r = Ranges::default();
            r.push(4, 8, gap(enabled, unwatched));
            r.push(12, 16, gap(enabled, unwatched));
            assert_eq!(r.as_slice().len(), expected);
            assert_eq!(r.covers(8, 12), expected == 1);
        }
    }

    #[test]
    fn saturated_end_and_unwatched_overlaps() {
        let mut r = Ranges::default();
        r.push(usize::MAX - 8, usize::MAX, PAGE);
        r.push(usize::MAX - PAGE, usize::MAX - 10, PAGE);
        assert_eq!(r.as_slice(), [(usize::MAX - PAGE, usize::MAX)]);
        let mut r = Ranges::default();
        r.push(10, 20, 0);
        r.push(15, 30, 0);
        r.push(30, 40, 0);
        assert_eq!(r.as_slice(), [(10, 40)]);
    }
}
