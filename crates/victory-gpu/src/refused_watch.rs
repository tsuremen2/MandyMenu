//! ZJOU 6bcd1ca4, adapted to the concurrent asking/journal design.
//! A failed request can straddle allocations, including a watched one.
//! Cache exact requests only; a failure does not prove its subsets fail.
use std::{collections::BTreeSet, sync::Mutex};

struct Memo {
    ranges: BTreeSet<(usize, usize)>,
    generation: u64,
    changing: bool,
}

impl Memo {
    const fn new() -> Self {
        Self {
            ranges: BTreeSet::new(),
            generation: 0,
            changing: false,
        }
    }

    fn contains(&self, first: usize, last: usize) -> bool {
        !self.changing && self.ranges.contains(&(first, last))
    }

    fn remember(&mut self, first: usize, last: usize, generation: u64) {
        if first < last && generation == self.generation && !self.changing {
            self.ranges.insert((first, last));
        }
    }

    fn forget(&mut self, first: usize, last: usize) {
        self.generation = self.generation.wrapping_add(1);
        self.ranges.retain(|&(a, b)| b <= first || last <= a);
    }
}

static MEMO: Mutex<Memo> = Mutex::new(Memo::new());
static USED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// None means skip the kernel; Some carries the generation of this query.
pub(crate) fn asking(first: usize, last: usize) -> Option<u64> {
    if !USED.load(std::sync::atomic::Ordering::Relaxed) {
        USED.store(true, std::sync::atomic::Ordering::Relaxed);
    }
    let memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    if memo.contains(first, last) {
        crate::copyfix::add(crate::copyfix::Count::RefusedSkipped, 1);
        None
    } else {
        Some(memo.generation)
    }
}

pub(crate) fn refused(first: usize, last: usize, generation: u64) {
    MEMO.lock()
        .unwrap_or_else(|e| e.into_inner())
        .remember(first, last, generation);
}

pub(crate) fn forget(at: usize, len: usize) {
    if len != 0 && USED.load(std::sync::atomic::Ordering::Relaxed) {
        MEMO.lock().unwrap_or_else(|e| e.into_inner()).forget(
            at / crate::watch::PAGE,
            at.saturating_add(len).div_ceil(crate::watch::PAGE),
        );
    }
}

/// Bracket remaps too: an in-flight refused syscall must not reinsert an
/// old result after invalidation. Flips need no work; invalidation is always on.
pub(crate) fn mapping(changing: bool) {
    let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
    memo.forget(0, usize::MAX);
    memo.changing = changing;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_refusals_do_not_poison_watched_subsets_or_bridges() {
        let mut m = Memo::new();
        m.remember(10, 20, 0);
        m.remember(20, 30, 0);
        assert!(m.contains(10, 20));
        assert!(!m.contains(11, 19));
        assert!(!m.contains(10, 30));
        m.remember(10, 20, 0);
        assert_eq!(m.ranges.len(), 2);
    }

    #[test]
    fn every_overlap_is_invalidated_even_if_its_start_precedes_the_remap() {
        let mut m = Memo::new();
        for r in [(2, 8), (8, 12), (10, 20), (18, 25), (25, 30)] {
            m.remember(r.0, r.1, 0);
        }
        m.forget(11, 19);
        assert_eq!(
            m.ranges.iter().copied().collect::<Vec<_>>(),
            [(2, 8), (25, 30)]
        );
        m.remember(8, 12, 0); // syscall started before the remap
        assert!(!m.contains(8, 12));
        m.remember(8, 12, m.generation);
        assert!(m.contains(8, 12));
    }

    #[test]
    fn changes_reject_in_flight_results_and_new_mapping_can_be_asked() {
        let mut m = Memo::new();
        m.remember(1, 4, 0);
        m.forget(0, usize::MAX);
        m.changing = true;
        m.remember(1, 4, m.generation);
        assert!(!m.contains(1, 4));
        m.forget(0, usize::MAX);
        m.changing = false;
        assert!(!m.contains(1, 4));
        m.remember(1, 4, m.generation);
        assert!(m.contains(1, 4));
    }
}
