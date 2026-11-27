//! Exact refresh comparison from soldsawn f8f583c96 / e94621752 and
//! ka1qux 7189565b7 (Victor Corrêa). Copy: chunk comparison and job cutting.
//! Adapt: keep this tree's ranged/parts journal, dirty queue, precise dword
//! uploads, diagnostics and owned-batch pool. No state survives a refresh.
use super::*;

thread_local! {
    static COMPARED_ROOM: std::cell::Cell<(Vec<u8>, Vec<(usize, usize)>)> =
        const { std::cell::Cell::new((Vec::new(), Vec::new())) };
}
const CHUNK: usize = 4 << 10;
const WIDE_COMPARE: usize = 1 << 20;
const WIDE_COMPARE_JOB: usize = 256 << 10;
static COMPARED: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::REFRESH_COMPARE
        .on(*ENV
            .get_or_init(|| std::env::var_os("VICTORY_REFRESH_COMPARE").is_some_and(|v| v == "1")))
}
pub(crate) fn wide_compare() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::WIDE_COMPARE
        .on(*ENV.get_or_init(|| std::env::var_os("VICTORY_WIDE_COMPARE").is_some_and(|v| v == "1")))
}

/// Actual card sends include initial copies and other upload producers.
/// Counts are drained even on side A so flips do not carry old samples.
pub(crate) fn line(seconds: f64, sent: u64) {
    let [read, taken, runs] = [0, 1, 2].map(|i| COMPARED[i].swap(0, Ordering::Relaxed));
    if !on() && read == 0 {
        return;
    }
    let mb = 1e6 * seconds.max(f64::EPSILON);
    tracing::info!(
        "refresh compare per second: {:.2} MB compared, {:.2} MB changed, {:.2} MB skipped unchanged, {:.2} MB sent up (all card uploads), {:.0} changed runs; wide={}",
        read as f64 / mb,
        taken as f64 / mb,
        read.saturating_sub(taken) as f64 / mb,
        sent as f64 / mb,
        runs as f64 / seconds,
        wide_compare()
    );
}

#[derive(Default)]
struct Taken {
    runs: Vec<(usize, usize)>,
    unread: Vec<(usize, usize)>,
    compared: usize,
}
fn changed_chunks(now: &[u8], was: &[u8], chunk: usize, runs: &mut Vec<(usize, usize)>) {
    runs.clear();
    assert_eq!(now.len(), was.len());
    assert!(chunk > 0);
    let n = now.len();
    let mut at = 0;
    while at < n {
        let m = chunk.min(n - at);
        if now[at..at + m] != was[at..at + m] {
            match runs.last_mut() {
                Some(last) if last.0 + last.1 == at => last.1 += m,
                _ => runs.push((at, m)),
            }
        }
        at += m;
    }
}

fn compare_jobs(runs: &[(usize, usize)]) -> Vec<Vec<(usize, usize)>> {
    let mut jobs = Vec::new();
    let mut group: Vec<(usize, usize)> = Vec::new();
    let mut grouped = 0;
    for &(from, to) in runs {
        let mut at = from;
        while at < to {
            // To the page boundary that fills the piece, one page on at least.
            let stop = ((at + WIDE_COMPARE_JOB - grouped) / PAGE * PAGE)
                .max((at / PAGE + 1) * PAGE)
                .min(to);
            group.push((at, stop));
            grouped += stop - at;
            at = stop;
            if grouped >= WIDE_COMPARE_JOB {
                jobs.push(std::mem::take(&mut group));
                grouped = 0;
            }
        }
    }
    if !group.is_empty() {
        jobs.push(group);
    }
    jobs
}

/// Reads each page once and copies only differing chunks into staging.
///
/// # Safety
/// `held` must be exclusively accessible for `to - at` bytes until return.
unsafe fn take_changed(at: usize, to: usize, held: *mut u8, out: &mut Taken) {
    let (mut title, mut steps) = COMPARED_ROOM.take();
    title.resize(PAGE, 0);
    let first = at;
    let mut at = at;
    while at < to {
        let n = (PAGE - at % PAGE).min(to - at);
        let page = &mut title[..n];
        if crate::host::read_into(at as *const u8, page) {
            // SAFETY: the caller's.
            let held = unsafe { std::slice::from_raw_parts_mut(held.add(at - first), n) };
            crate::port::ring_traffic(crate::port::Traffic::ComparedCpu, at as u64, n as u64);
            changed_chunks(page, held, CHUNK, &mut steps);
            for &(r, m) in &steps {
                held[r..r + m].copy_from_slice(&page[r..r + m]);
                match out.runs.last_mut() {
                    Some(last) if last.0 + last.1 == at + r => last.1 += m,
                    _ => out.runs.push((at + r, m)),
                }
            }
            out.compared += n;
        } else {
            out.unread.push((at, n));
        }
        at += n;
    }
    COMPARED_ROOM.set((title, steps));
}
impl Shadow {
    pub(super) fn take_compared(&self, runs: Vec<(usize, usize, bool)>) -> usize {
        let mut compared = Vec::new();
        let mut bytes = 0;
        for (from, to, known) in runs {
            if known {
                compared.push((from, to));
            } else {
                bytes += self.take(from, to, false);
            }
        }
        bytes + self.copy_changed(&compared)
    }
    fn copy_changed(&self, runs: &[(usize, usize)]) -> usize {
        let _changing = crate::nothing_new::changing();
        let (start, end) = (self.start as usize, (self.start + self.len) as usize);
        let runs: Vec<(usize, usize)> = runs
            .iter()
            .map(|&(a, b)| (a.max(start), b.min(end)))
            .filter(|&(a, b)| a < b)
            .collect();
        let total: usize = runs.iter().map(|&(a, b)| b - a).sum();
        let found: Vec<Taken> = if wide_compare() && total >= WIDE_COMPARE {
            let data = self.data as usize;
            let results: Arc<Mutex<Vec<Taken>>> = Arc::default();
            let jobs: Vec<Job> = compare_jobs(&runs)
                .into_iter()
                .map(|stretches| {
                    let results = results.clone();
                    Box::new(move || {
                        let mut out = Taken::default();
                        for (a, b) in stretches {
                            // SAFETY: inside the mapping, a stretch no other
                            // piece of work has, outside the ranges shaders
                            // are writing (`update`); the caller holds the
                            // copy's pages and waits for this.
                            unsafe {
                                take_changed(a, b, (data + (a - start)) as *mut u8, &mut out)
                            };
                        }
                        results.lock().unwrap_or_else(|e| e.into_inner()).push(out);
                    }) as Job
                })
                .collect();
            // Our owned batch lets the caller finish any unclaimed jobs even
            // when every helper is busy. Never help unrelated, locking work.
            wide_own_batch(jobs);
            std::mem::take(&mut *results.lock().unwrap_or_else(|e| e.into_inner()))
        } else {
            let mut out = Taken::default();
            for &(a, b) in &runs {
                // SAFETY: inside the mapping (cut to the buffer above) and
                // outside the ranges shaders are writing (`update`), where
                // only the refreshing thread writes the copy.
                unsafe { take_changed(a, b, self.data.add(a - start), &mut out) };
            }
            vec![out]
        };
        let (mut bytes, mut taken) = (0, 0);
        for out in &found {
            for &(at, n) in &out.runs {
                // After the bytes are in, as `copy` tells of them.
                self.changed(at - start, at - start + n);
                self.card_changed(at - start, at - start + n);
                taken += n;
            }
            for &(at, n) in &out.unread {
                // Not all of it is mapped: as `copy` takes it.
                bytes += self.copy(at, at + n);
            }
            COMPARED[0].fetch_add(out.compared as u64, Ordering::Relaxed);
            COMPARED[2].fetch_add(out.runs.len() as u64, Ordering::Relaxed);
        }
        COMPARED[1].fetch_add(taken as u64, Ordering::Relaxed);
        bytes + taken
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refreshes_keep_exact_bytes_and_publish_card_dirty_ranges() {
        use victory_core::flip::{Side, WIDE_COMPARE as SWITCH};
        let _restore = crate::flip::tests::Restore::new(vec![&SWITCH]);
        let mut title = vec![0x55u8; 2 * WIDE_COMPARE + 37];
        let mut held = title.clone();
        let from = title.as_ptr() as usize;
        let shadow = Shadow::unbacked(from as u64, held.as_mut_ptr(), held.len() as u64, true);
        for side in [Side::A, Side::B] {
            SWITCH.set(side);
            for at in [0, CHUNK - 1, PAGE, WIDE_COMPARE + 9, title.len() - 1] {
                title[at] ^= 0x41;
            }
            let taken = shadow.take_compared(vec![(from, from + title.len(), true)]);
            assert_eq!(held, title);
            assert!(taken > 0 && taken <= 5 * CHUNK);
            let card = shadow.card.as_ref().unwrap();
            let dirty = std::mem::take(&mut *card.dirty.lock().unwrap());
            assert_eq!(dirty.iter().map(|&(a, b)| b - a).sum::<usize>(), taken);
            assert!(card.touched.load(Ordering::Acquire));
            assert_eq!(
                shadow.take_compared(vec![(from, from + title.len(), true)]),
                0
            );
            assert!(card.dirty.lock().unwrap().is_empty());
        }
        // A first copy is taken whole even if its initial zeros happen to match.
        title.fill(0);
        held.fill(0);
        assert_eq!(
            shadow.take_compared(vec![(from, from + title.len(), false)]),
            title.len()
        );
        assert_eq!(held, title);
        assert!(
            !shadow
                .card
                .as_ref()
                .unwrap()
                .dirty
                .lock()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn changed_chunks_are_the_whole_steps_that_differ() {
        let was: Vec<u8> = (0..70u32).map(|i| (i * 13 + 5) as u8).collect();
        let mut runs = vec![(9, 9)];
        for (changes, steps) in [
            (vec![], vec![]),
            (vec![0], vec![(0, 16)]),
            (vec![15, 16], vec![(0, 32)]),
            (vec![3, 40], vec![(0, 16), (32, 16)]),
            (vec![69], vec![(64, 6)]),
            (vec![50, 69], vec![(48, 22)]),
        ] {
            let mut now = was.clone();
            for &at in &changes {
                now[at] ^= 0x41;
            }
            changed_chunks(&now, &was, 16, &mut runs);
            assert_eq!(runs, steps, "{changes:?}");
            let mut put = was.clone();
            for &(at, n) in &runs {
                put[at..at + n].copy_from_slice(&now[at..at + n]);
            }
            assert_eq!(put, now, "{changes:?}");
        }
    }

    #[test]
    fn compare_jobs_cut_the_runs_at_page_boundaries() {
        let runs = [
            (3 * PAGE + 100, 3 * PAGE + 100 + 700_000),
            (40 * PAGE, 40 * PAGE + 10),
            (50 * PAGE, 58 * PAGE),
            (90 * PAGE + 5, 90 * PAGE + 9),
        ];
        let jobs = compare_jobs(&runs);
        let mut joined: Vec<(usize, usize)> = Vec::new();
        for &(a, b) in jobs.iter().flatten() {
            assert!(a < b);
            match joined.last_mut() {
                Some(last) if last.1 == a => {
                    assert_eq!(a % PAGE, 0, "a run is cut at a page boundary");
                    last.1 = b;
                }
                _ => joined.push((a, b)),
            }
        }
        assert_eq!(joined, runs);
        let sizes: Vec<usize> = jobs
            .iter()
            .map(|job| job.iter().map(|&(a, b)| b - a).sum())
            .collect();
        assert!(sizes.len() > 2, "{sizes:?}");
        for &size in &sizes[..sizes.len() - 1] {
            assert!(
                (WIDE_COMPARE_JOB..WIDE_COMPARE_JOB + PAGE).contains(&size),
                "{sizes:?}"
            );
        }
    }

    #[test]
    fn take_changed_takes_the_steps_that_differ() {
        let len = 3 * PAGE + 1000;
        let title: Vec<u8> = (0..len).map(|i| (i * 31 + 7) as u8).collect();
        let mut held = title.clone();
        // One byte alone, two next to each other, the last one.
        for at in [5000, PAGE - 1, PAGE, len - 1] {
            held[at] ^= 0x41;
        }
        let from = title.as_ptr() as usize;
        let mut out = Taken::default();
        // SAFETY: `held` is this test's own, `len` bytes.
        unsafe { take_changed(from, from + len, held.as_mut_ptr(), &mut out) };
        assert_eq!(held, title);
        assert!(out.unread.is_empty());
        assert_eq!(out.compared, len);
        assert!((1..=3).contains(&out.runs.len()), "{:?}", out.runs);
        let mut end = from;
        for (i, &(at, n)) in out.runs.iter().enumerate() {
            assert!(n > 0 && at + n <= from + len);
            assert!(if i == 0 { at >= end } else { at > end }, "{:?}", out.runs);
            end = at + n;
        }
        let taken: usize = out.runs.iter().map(|&(_, n)| n).sum();
        assert!(taken <= 4 * CHUNK, "{taken}");
    }
}
