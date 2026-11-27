//! Adapted from kelvaroq 0045-watch-reservation. Query allocation boundaries
//! only for neighbours worth joining, and never keep them across submissions.
//! The caller holds Asking::hold_all until every reset page is journalled.

use super::{AHEAD_GAP, AHEAD_MAX, PAGE};

pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let env =
        *ON.get_or_init(|| std::env::var_os("VICTORY_WATCH_RESERVATION").is_some_and(|v| v == "1"));
    victory_core::flip::WATCH_RESERVATION.on(env)
}

#[derive(Clone, Copy)]
struct Reservation {
    first: usize,
    last: usize,
    private: bool,
}

impl Reservation {
    fn covers(self, first: usize, last: usize) -> bool {
        self.first <= first
            && first < last
            && last <= self.last
            && self.last - self.first <= AHEAD_MAX
    }
}

/// One query includes reserved holes, unlike walking VirtualQuery regions.
/// A boundary is only a batching hint: GetWriteWatch still decides whether
/// the memory is watched, including when a mapping changed after this query.
fn reservation(first: usize) -> Option<Reservation> {
    use windows_sys::Win32::System::Memory::{
        MemoryRegionInfo, QueryVirtualMemoryInformation, WIN32_MEMORY_REGION_INFORMATION,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut info = WIN32_MEMORY_REGION_INFORMATION::default();
    // SAFETY: the query takes an address as input and fills our structure.
    let ok = unsafe {
        QueryVirtualMemoryInformation(
            GetCurrentProcess(),
            (first.checked_mul(PAGE)?) as *const _,
            MemoryRegionInfo,
            (&raw mut info).cast(),
            size_of_val(&info),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return None;
    }
    let base = info.AllocationBase as usize;
    let end = base.checked_add(info.RegionSize)?;
    // Do not round a boundary outward and accidentally include a neighbour.
    if base % PAGE != 0 || end % PAGE != 0 || base >= end {
        return None;
    }
    Some(Reservation {
        first: base / PAGE,
        last: end / PAGE,
        // SAFETY: the successful query filled the flags; bit zero is Private.
        private: unsafe { info.Anonymous.Flags } & 1 != 0,
    })
}

/// Beyond the old eight MiB gap, join only substantial neighbours. Two
/// tiny copies far apart shouldn't walk a GiB of page tables.
fn can_join(first: usize, last: usize, (start, end): (usize, usize)) -> bool {
    last.max(end) - first <= AHEAD_MAX
        && start.saturating_sub(last) <= AHEAD_GAP.max((last - first).min(end - start))
}

#[derive(Default)]
struct Answer {
    asked: Vec<(usize, usize)>,
    written: Vec<(usize, u16)>,
}

/// Only a successful read-and-reset supplies an answer. Remember every
/// returned page, even in a gap, but reuse the answer only on requested
/// pieces. An unrelated refresh in the gap still asks for later writes.
fn collect(
    mut pieces: &[(usize, usize)],
    mut query: impl FnMut(usize) -> Option<Reservation>,
    mut kernel: impl FnMut(usize, usize) -> Option<Vec<(usize, u16)>>,
) -> Answer {
    let mut answer = Answer::default();
    let mut allocation: Option<Reservation> = None;
    let mut fallback = Vec::new();
    while let Some(&(first, end)) = pieces.first() {
        if allocation.is_none_or(|r| first < r.first || first >= r.last) {
            // An isolated piece already takes one call. No query, unless
            // it can join a neighbour; the original path handles it below.
            let neighbour = pieces
                .get(1)
                .is_some_and(|&next| can_join(first, end, next));
            allocation = if neighbour { query(first) } else { None };
        }
        let Some(r) = allocation.filter(|r| r.covers(first, end)) else {
            // Unknown, oversized or crossing an allocation. Do not drop a
            // later nested piece just because this larger request crosses.
            fallback.push((first, end));
            pieces = &pieces[1..];
            continue;
        };
        let mut last = end;
        let mut n = 1;
        while let Some(&next) = pieces.get(n) {
            if !r.covers(next.0, next.1) || !can_join(first, last, next) {
                break;
            }
            last = last.max(next.1);
            n += 1;
        }
        if r.private {
            if let Some(pages) = kernel(first, last) {
                answer.written.extend(pages);
                keep_requested(&mut answer.asked, &pieces[..n]);
            } else {
                // Refused/memoized or raced with a remap: retry the same
                // distance/split/single path as before, never certify it.
                fallback.extend_from_slice(&pieces[..n]);
            }
        }
        // Mapped memory is left to writes' existing guard/published path.
        pieces = &pieces[n..];
    }
    legacy(&fallback, &mut answer, &mut kernel);
    answer
}

/// Today's distance-based runs, recursive splits, then remaining singles.
/// Used only for the reservation experiment's fallback; its normal off path
/// in watch.rs is unchanged. A failed combined request proves nothing about
/// an individual piece (including with the refused-asking memo enabled).
fn legacy(
    pieces: &[(usize, usize)],
    answer: &mut Answer,
    kernel: &mut impl FnMut(usize, usize) -> Option<Vec<(usize, u16)>>,
) {
    fn run(
        pieces: &[(usize, usize)],
        answer: &mut Answer,
        kernel: &mut impl FnMut(usize, usize) -> Option<Vec<(usize, u16)>>,
    ) {
        if pieces.len() < 2 {
            return;
        }
        let first = pieces[0].0;
        let last = pieces.iter().map(|p| p.1).max().unwrap_or(first);
        if let Some(pages) = kernel(first, last) {
            answer.written.extend(pages);
            answer.asked.push((first, last));
        } else {
            let (a, b) = pieces.split_at(pieces.len() / 2);
            run(a, answer, kernel);
            run(b, answer, kernel);
        }
    }
    let mut i = 0;
    while i < pieces.len() {
        let (first, mut last) = pieces[i];
        let mut k = i + 1;
        while k < pieces.len()
            && pieces[k].0 <= last + AHEAD_GAP
            && last.max(pieces[k].1) - first <= AHEAD_MAX
        {
            last = last.max(pieces[k].1);
            k += 1;
        }
        run(&pieces[i..k], answer, kernel);
        i = k;
    }
    for &(first, last) in pieces {
        if !answer.asked.iter().any(|&(a, b)| a <= first && last <= b)
            && let Some(pages) = kernel(first, last)
        {
            answer.written.extend(pages);
            answer.asked.push((first, last));
        }
    }
}

/// Starts arrive in order. Touching requests can share an entry only when
/// this call covered them both; holes and reservation boundaries stay holes.
fn keep_requested(ahead: &mut Vec<(usize, usize)>, pieces: &[(usize, usize)]) {
    let mut same_call = false;
    for &(start, end) in pieces {
        if let Some((_, last)) = ahead.last_mut() {
            if end <= *last {
                continue;
            }
            if same_call && start <= *last {
                *last = end;
                continue;
            }
        }
        ahead.push((start, end));
        same_call = true;
    }
}

pub(super) fn ask_held(ranges: &[(usize, usize)]) {
    let mut pieces: Vec<_> = ranges
        .iter()
        .filter(|r| r.0 < r.1 && !super::published(r.0, r.1))
        .map(|&(start, end)| (start / PAGE, end.div_ceil(PAGE)))
        .collect();
    pieces.sort_unstable();
    let answer = collect(&pieces, reservation, super::kernel_written);
    super::note_hot(&answer.written);
    if super::port_journal() {
        let now = super::note_shared(&answer.written);
        let mut j = super::journal_mut();
        j.ahead_asked = now;
        j.ahead.set(answer.asked);
        j.kept = !ranges.is_empty();
        return;
    }
    let mut j = super::journal_mut();
    let now = super::next_asking();
    j.ahead_asked = now;
    for (page, parts) in answer.written {
        j.notes.note(page, parts, now);
    }
    j.ahead.set(answer.asked);
    // An all-view submission has also finished its speculative ahead pass.
    // Its refreshes still use the guards, never an unqueried journal answer.
    j.kept = !ranges.is_empty();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private(first: usize, last: usize) -> Option<Reservation> {
        Some(Reservation {
            first,
            last,
            private: true,
        })
    }

    fn covers(answer: &Answer, first: usize, last: usize) -> bool {
        answer.asked.iter().any(|&(a, b)| a <= first && last <= b)
    }

    #[test]
    fn reservation_joins_substantial_neighbours_but_keeps_gap_writes() {
        let pieces = [(0, 512), (768, 1280)]; // 32 MiB, 16 MiB gap, 32 MiB
        let mut calls = Vec::new();
        let mut queries = 0;
        let answer = collect(
            &pieces,
            |_| {
                queries += 1;
                private(0, 2048)
            },
            |a, b| {
                calls.push((a, b));
                Some(vec![(600, 0b10), (800, 0b100)])
            },
        );
        assert_eq!(queries, 1);
        assert_eq!(calls, [(0, 1280)]);
        assert_eq!(answer.asked, pieces);
        assert_eq!(answer.written, [(600, 0b10), (800, 0b100)]);
        assert!(!covers(&answer, 600, 601));
    }

    #[test]
    fn unknown_and_oversized_reservations_use_the_original_distance_path() {
        let pieces = [(1, 2), (3, 4), (1000, 1001)];
        for allocation in [None, private(0, AHEAD_MAX + 1)] {
            let mut calls = Vec::new();
            let answer = collect(
                &pieces,
                |_| allocation,
                |a, b| {
                    calls.push((a, b));
                    Some(Vec::new())
                },
            );
            assert_eq!(calls, [(1, 4), (1000, 1001)]);
            for &(first, last) in &pieces {
                assert!(covers(&answer, first, last));
            }
        }
    }

    #[test]
    fn crossing_and_refused_ranges_do_not_hide_watched_subsets() {
        let pieces = [(10, 14), (11, 12), (12, 13), (14, 15)];
        let answer = collect(
            &pieces,
            |_| private(10, 13),
            |a, b| (a >= 11 && b <= 13).then(|| vec![(11, 1)]),
        );
        assert!(!covers(&answer, 10, 14));
        assert!(!covers(&answer, 14, 15));
        assert!(covers(&answer, 11, 12));
        assert!(covers(&answer, 12, 13));
        assert_eq!(answer.written, [(11, 1)]);
    }

    #[test]
    fn failed_group_retries_singles_and_caches_only_successes() {
        let pieces = [(1, 2), (3, 4)];
        let mut calls = Vec::new();
        let answer = collect(
            &pieces,
            |_| private(0, 8),
            |a, b| {
                calls.push((a, b));
                ((a, b) == (3, 4)).then(|| vec![(3, 2)])
            },
        );
        assert_eq!(calls, [(1, 4), (1, 4), (1, 2), (3, 4)]);
        assert!(!covers(&answer, 1, 2));
        assert!(covers(&answer, 3, 4));
    }

    #[test]
    fn separate_reservations_and_tiny_distant_reads_stay_separate() {
        for pieces in [[(1, 2), (3, 4)], [(1, 2), (1000, 1001)]] {
            let mut calls = Vec::new();
            let answer = collect(
                &pieces,
                |first| private(first, first + 1),
                |a, b| {
                    calls.push((a, b));
                    Some(Vec::new())
                },
            );
            assert_eq!(calls, pieces);
            assert_eq!(answer.asked, pieces);
            assert!(!covers(&answer, pieces[0].0, pieces[1].1));
        }
    }

    #[test]
    fn mapped_views_are_left_to_guards_without_certifying_them() {
        let answer = collect(
            &[(1, 2), (3, 4)],
            |_| {
                Some(Reservation {
                    first: 0,
                    last: 8,
                    private: false,
                })
            },
            |_, _| panic!("mapped view cannot be write-watched"),
        );
        assert!(answer.asked.is_empty() && answer.written.is_empty());
    }

    #[test]
    fn coverage_merges_only_touching_pieces_from_the_same_successful_call() {
        let mut ahead = Vec::new();
        keep_requested(&mut ahead, &[(1, 3), (3, 6), (7, 10)]);
        keep_requested(&mut ahead, &[(8, 9), (9, 11)]);
        keep_requested(&mut ahead, &[(11, 12)]);
        assert_eq!(ahead, [(1, 6), (7, 10), (9, 11), (11, 12)]);
    }

    #[test]
    fn real_reservation_resets_gaps_and_observes_writes_in_the_next_submission() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: a fresh watched reservation, with three committed islands.
        let base = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                5 * PAGE,
                MEM_RESERVE | MEM_WRITE_WATCH,
                PAGE_READWRITE,
            )
        } as usize;
        assert_ne!(base, 0);
        struct Memory(usize);
        impl Drop for Memory {
            fn drop(&mut self) {
                // SAFETY: this test owns this reservation, with no users left.
                unsafe { VirtualFree(self.0 as *mut _, 0, MEM_RELEASE) };
            }
        }
        let _memory = Memory(base);
        for offset in [0, 2 * PAGE, 4 * PAGE] {
            // SAFETY: a kernel page inside the reservation owned by this test.
            assert_eq!(
                unsafe {
                    VirtualAlloc(
                        (base + offset) as *const _,
                        super::super::KERNEL_PAGE,
                        MEM_COMMIT,
                        PAGE_READWRITE,
                    )
                } as usize,
                base + offset
            );
        }
        let first = base / PAGE;
        let pieces = [(first, first + 1), (first + 4, first + 5)];
        let _held = super::super::Asking::hold_all();
        let r = reservation(first).expect("query of a private reservation");
        assert!(r.private && r.covers(first, first + 5));
        let mut j = super::super::Journal {
            notes: super::super::Notes::new(),
            ahead: super::super::Ahead::new(),
            ahead_asked: 0,
            kept: false,
        };
        for now in 1..=2 {
            // SAFETY: ordinary stores to committed islands between submissions.
            unsafe {
                (base as *mut u8).write_volatile(now as u8);
                ((base + 4 * PAGE) as *mut u8).write_volatile(now as u8);
                if now == 1 {
                    ((base + 2 * PAGE) as *mut u8).write_volatile(1);
                }
            }
            let answer = collect(&pieces, reservation, super::super::kernel_written);
            assert_eq!(answer.asked, pieces);
            assert!(!covers(&answer, first + 2, first + 3));
            for (page, parts) in answer.written {
                j.notes.note(page, parts, now);
            }
            assert_eq!(j.notes.range(first, first + 1)[0].1, now);
            assert_eq!(j.notes.range(first + 4, first + 5)[0].1, now);
            assert_eq!(j.notes.range(first + 2, first + 3)[0].1, 1, "the gap's reset was journalled");
            assert_eq!(j.notes.parts_since(first, now - 1), 1);
            assert_eq!(
                super::super::kernel_written(first, first + 5),
                Some(Vec::new())
            );
        }
    }
}
