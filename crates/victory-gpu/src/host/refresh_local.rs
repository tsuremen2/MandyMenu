//! Batch-local coverage retained across known title copies. Certificates are
//! taken before refresh work can read the bytes, including asynchronous work.
//! A journal/guard change can only cost reuse, never certify an older read.
use super::{ByCopy, RefreshRanges};
use crate::ahead::{self, Gens};
use std::sync::OnceLock;

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::REFRESH_LOCAL_INVALIDATE.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_REFRESH_LOCAL_INVALIDATE").is_some_and(|v| v == "1")
    }))
}

struct Observation {
    from: usize,
    to: usize,
    /// Indices into Local's packed generation storage, never a per-read Vec.
    gens: std::ops::Range<usize>,
    valid: bool,
    retained: bool,
    /// A would refresh a texture only once between successive title writes.
    counted: bool,
}

impl Observation {
    fn new(from: usize, to: usize, generations: &mut Vec<Gens>) -> Self {
        let mut read = Self {
            from, to, gens: 0..0, valid: false, retained: false, counted: false,
        };
        read.reset(from, to, generations);
        read
    }

    fn reset(&mut self, from: usize, to: usize, generations: &mut Vec<Gens>) {
        let count = blocks(from, to);
        if self.gens.len() < count {
            self.gens = generations.len()..generations.len() + count;
            generations.resize(self.gens.end, Gens::default());
        }
        for (i, generation) in generations[self.gens.clone()].iter_mut().take(count).enumerate() {
            *generation = ahead::gens(from / ahead::BLOCK + i);
        }
        self.from = from;
        self.to = to;
        self.valid = true;
        self.retained = false;
        self.counted = false;
    }

    fn current(&self, from: usize, to: usize, generations: &[Gens]) -> bool {
        if !self.valid || from >= to || from < self.from || to > self.to || crate::inplace::placing() {
            return false;
        }
        // Untracked/open/resting memory cannot extend its dedup lifetime.
        // Native memory keeps the existing once-per-submission observation.
        if !crate::watch::refresh_observed(from, to) {
            return false;
        }
        let first = from / ahead::BLOCK - self.from / ahead::BLOCK;
        let count = to.div_ceil(ahead::BLOCK) - from / ahead::BLOCK;
        generations[self.gens.clone()].get(first..first + count).is_some_and(|gens| {
            ahead::certify_range(from, to, gens).is_ok()
        })
    }
}

fn blocks(from: usize, to: usize) -> usize {
    if from >= to { 0 } else { to.div_ceil(ahead::BLOCK) - from / ahead::BLOCK }
}

pub(super) struct Local {
    pub(super) on: bool,
    pub(super) after_write: bool,
    copies: ByCopy<std::ops::Range<usize>>,
    observations: Vec<Observation>,
    generations: Vec<Gens>,
    textures: ByCopy<Observation>,
}

impl Default for Local {
    fn default() -> Self {
        Self {
            on: on(), after_write: false, copies: ByCopy::default(),
            observations: Vec::new(), generations: Vec::new(), textures: ByCopy::default(),
        }
    }
}

impl Local {
    /// Reserve once before capturing a front/ahead batch. `remember` then
    /// only fills packed storage; `current` never builds maps or vectors.
    pub(super) fn reserve<'a>(&mut self, ranges: impl Iterator<Item = &'a RefreshRanges>) {
        if !self.on { return; }
        let (mut copies, mut observations, mut generations) = (0, 0, 0);
        for ranges in ranges {
            copies += 1;
            observations += ranges.as_slice().len();
            generations += ranges.iter().map(|&(a, b)| blocks(a, b)).sum::<usize>();
        }
        self.copies.reserve(copies);
        self.observations.reserve(observations);
        self.generations.reserve(generations);
    }

    pub(super) fn remember(&mut self, key: usize, ranges: &RefreshRanges) {
        if self.on {
            let first = self.observations.len();
            for &(a, b) in ranges.iter() {
                self.observations.push(Observation::new(a, b, &mut self.generations));
            }
            self.copies.insert(key, first..self.observations.len());
        }
    }

    pub(super) fn current(&self, key: usize, from: usize, to: usize) -> bool {
        !self.on || !self.after_write || self.copies.get(&key).is_some_and(|ranges| {
            self.observations[ranges.clone()].iter().any(|r| r.current(from, to, &self.generations))
        })
    }

    /// Called only on B, with the same key as Batch::textures.
    pub(super) fn texture_due(&mut self, key: usize, memory: impl FnOnce() -> (usize, usize)) -> bool {
        if let Some(read) = self.textures.get_mut(&key)
            && read.valid && (!read.retained || read.current(read.from, read.to, &self.generations))
        {
            if read.retained && !read.counted {
                avoided();
                read.counted = true;
            }
            return false;
        }
        let (at, len) = memory();
        match self.textures.get_mut(&key) {
            Some(read) => read.reset(at, at.saturating_add(len), &mut self.generations),
            None => { self.textures.insert(key, Observation::new(at, at.saturating_add(len), &mut self.generations)); }
        }
        true
    }

    pub(super) fn invalidate(
        &mut self,
        written: &[(usize, usize)],
        ahead: &mut ByCopy<RefreshRanges>,
        textures: &mut std::collections::HashSet<usize, std::hash::BuildHasherDefault<super::AddressHash>>,
    ) {
        self.after_write = true;
        // Every shadow is considered, including overlapping/nested shadows.
        // Excluding bytes never joins across a gap in the original coverage.
        ahead.retain(|_, ranges| {
            ranges.exclude(written);
            !ranges.is_empty()
        });
        self.copies.retain(|key, _| ahead.contains_key(key));
        // Keep the slots of invalidated textures: the next request can
        // recapture its generations without allocating on every title write.
        for (key, read) in &mut self.textures {
            let keep = read.valid && !written.iter().any(|&(a, b)| a < read.to && read.from < b);
            if !keep { textures.remove(key); }
            read.valid = keep;
            read.retained = keep;
            read.counted = false;
        }
    }

    pub(super) fn clear(&mut self) {
        self.copies.clear();
        self.observations.clear();
        self.generations.clear();
        self.textures.clear();
        self.after_write = false;
    }
}

pub(super) fn avoided() {
    crate::copyfix::add(crate::copyfix::Count::RefreshAvoided, 1);
}

pub(super) fn overlaps(read: &[(usize, usize)], written: &[(usize, usize)]) -> bool {
    read.iter().any(|&(a, b)| a < b && written.iter().any(|&(c, d)| c < d && a < d && c < b))
}

pub(super) fn select_textures<T>(
    due: &mut Vec<T>, selected: &mut Vec<T>, written: &[(usize, usize)],
    memory: impl Fn(&T) -> (usize, usize),
) {
    for i in (0..due.len()).rev() {
        let (at, len) = memory(&due[i]);
        if overlaps(&[(at, at.saturating_add(len))], written) {
            selected.push(due.swap_remove(i));
        }
    }
}

// Per side sampled by Batch: nonempty refresh groups (buffers or textures,
// including front/ahead and single-copy flushes), buffer entries flushed
// before title writes, and texture entries flushed before title writes.
// Count scheduled work before nothing_new pruning, not copied bytes or
// repeated calls with no work. The existing FLUSHES line covers buffer work.
#[cfg(feature = "diagnostics")]
static FLUSH_COUNTS: [[std::sync::atomic::AtomicU64; 3]; 2] =
    [const { [const { std::sync::atomic::AtomicU64::new(0) }; 3] }; 2];

pub(super) fn flushed(local: bool, copies: usize, textures: usize, early: bool) {
    #[cfg(feature = "diagnostics")]
    if copies != 0 || textures != 0 {
        use std::sync::atomic::Ordering::Relaxed;
        let counts = &FLUSH_COUNTS[usize::from(local)];
        counts[0].fetch_add(1, Relaxed);
        if early {
            counts[1].fetch_add(copies as u64, Relaxed);
            counts[2].fetch_add(textures as u64, Relaxed);
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = (local, copies, textures, early);
}

#[cfg(feature = "diagnostics")]
pub(super) fn flush_line(frames: f64) {
    use std::sync::atomic::Ordering::Relaxed;
    let [a, b] = FLUSH_COUNTS.each_ref().map(|side| {
        side.each_ref().map(|count| count.swap(0, Relaxed) as f64 / frames.max(1.0))
    });
    tracing::info!(
        "refresh batching per frame: A flushes {:.1}, early buffers {:.1}, early textures {:.1}; B flushes {:.1}, early buffers {:.1}, early textures {:.1}; REFRESH_LOCAL_INVALIDATE (nonempty groups; early = before title writes)",
        a[0], a[1], a[2], b[0], b[1], b[2]
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::Batch;
    use std::sync::Arc;

    #[cfg(feature = "diagnostics")]
    fn flush_counts(local: bool) -> [u64; 3] {
        FLUSH_COUNTS[usize::from(local)].each_ref()
            .map(|c| c.load(std::sync::atomic::Ordering::Relaxed))
    }

    #[test]
    fn pending_textures_select_both_direct_and_aliased_bytes() {
        let mut due = vec![(10, 10), (40, 10), (70, 10), (100, 0)];
        let mut selected = Vec::new();
        #[cfg(feature = "diagnostics")]
        let allocations = crate::copystat::test_allocations();
        select_textures(&mut due, &mut selected, &[(20, 40), (80, 100)], |&span| span);
        assert!(selected.is_empty());
        assert_eq!(due.len(), 4);
        #[cfg(feature = "diagnostics")]
        assert_eq!(crate::copystat::test_allocations(), allocations);
        select_textures(&mut due, &mut selected, &[(15, 16), (75, 76)], |&span| span);
        selected.sort_unstable();
        assert_eq!(selected, [(10, 10), (70, 10)]);
        due.sort_unstable();
        assert_eq!(due, [(40, 10), (100, 0)]);
    }

    #[test]
    fn batch_samples_local_invalidation_once() {
        use victory_core::flip::{REFRESH_LOCAL_INVALIDATE as flip, Side};
        let _restore = crate::flip::tests::Restore::new(vec![&flip]);
        flip.set(Side::A);
        let a = Batch::default();
        flip.set(Side::B);
        let b = Batch::default();
        assert!(!a.local.on);
        assert!(b.local.on);
        flip.set(Side::A);
        assert!(b.local.on);
    }

    #[test]
    fn aliases_invalidate_overlapping_shadows_and_textures_but_keep_unrelated_coverage() {
        // Isolate the global journal/guards from parallel GPU tests. No device
        // or game data; the section and test copies live until process exit.
        const NAME: &str = "host::refresh_local::tests::aliases_invalidate_overlapping_shadows_and_textures_but_keep_unrelated_coverage";
        if std::env::var_os("VICTORY_REFRESH_LOCAL_TEST").is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", NAME, "--nocapture"])
                .env("VICTORY_REFRESH_LOCAL_TEST", "1")
                .env("VICTORY_REFRESH_LOCAL_INVALIDATE", "1")
                .env("VICTORY_IN_PLACE", "0")
                .env("VICTORY_INPLACE", "0")
                .env("VICTORY_STRETCH", "0")
                .env("VICTORY_PORT_CONSTANTS", "0")
                .env("VICTORY_ASK_ONCE", "1")
                .env("VICTORY_LIGHT_REFRESH", "1")
                .env("VICTORY_VIEW_GUARD", "1")
                .output().unwrap();
            assert!(output.status.success(), "{}\n{}",
                String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        }
        use windows_sys::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, FILE_MAP_WRITE, PAGE_READWRITE};
        let p = crate::watch::PAGE;
        // SAFETY: fresh pagefile section and views, retained for this process.
        let (a, b) = unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, (2 * p) as u32, std::ptr::null());
            assert!(!section.is_null());
            crate::title_memory_section(section as usize, (2 * p) as u64, true);
            let view = || {
                let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, 2 * p).Value as usize;
                assert_ne!(at, 0);
                crate::title_memory_remapped(at, 2 * p);
                crate::title_memory_view(at, 2 * p, section as usize, 0);
                at
            };
            (view(), view())
        };
        let make = |at: usize, len: usize| {
            let data = Box::leak(vec![0u8; len].into_boxed_slice()).as_mut_ptr();
            let shadow = crate::shadow::Shadow::unbacked(at as u64, data, len as u64, false);
            shadow.update(at, len);
            (shadow, data)
        };
        let (one, data) = make(b, p);
        let (nested, _) = make(b + 8, 64);
        let (other, _) = make(b + p, p);
        let key = |s: &Arc<crate::shadow::Shadow>| Arc::as_ptr(s) as usize;
        let mut batch = Batch::default();
        assert!(batch.local.on);
        for (shadow, range) in [(&one, (b, b + p)), (&nested, (b + 8, b + 72)), (&other, (b + p, b + 2 * p))] {
            let ranges = RefreshRanges::One(range);
            batch.local.remember(key(shadow), &ranges);
            batch.ahead.insert(key(shadow), ranges);
        }
        let (texture, unrelated) = (Arc::new(1u8), Arc::new(2u8));
        assert!(batch.texture_due(&texture, || (b + 16, 16)));
        assert!(batch.texture_due(&unrelated, || (b + p, 16)));
        #[cfg(feature = "diagnostics")]
        let counts = crate::copyfix::refresh_counts();
        batch.title_written_at(a + 16, 16);
        assert!(!batch.ahead[&key(&one)].covers(b + 16, b + 32));
        assert!(!batch.ahead[&key(&nested)].covers(b + 16, b + 32));
        assert!(batch.ahead[&key(&one)].covers(b + 32, b + p));
        assert!(batch.ahead[&key(&other)].covers(b + p, b + 2 * p));
        let bytes = [9u8; 16];
        super::super::copy_mapped((a + 16) as *mut u8, bytes.as_ptr(), bytes.len(), true);
        crate::watch::wrote(a + 16, 16);
        batch.add(&one, b + 16, 16);
        batch.add(&nested, b + 16, 16);
        batch.add(&other, b + p, 16);
        assert_eq!(batch.refreshes.len(), 2, "unrelated range stays covered after the actual copy");
        assert!(batch.texture_due(&texture, || (b + 16, 16)));
        assert!(!batch.texture_due(&unrelated, || (b + p, 16)));
        assert!(!batch.texture_due(&unrelated, || panic!("a retained texture already has its span")));
        #[cfg(feature = "diagnostics")]
        assert_eq!(crate::copyfix::refresh_counts(), [counts[0] + 1, counts[1], counts[2] + 2],
            "one local invalidation avoids one buffer request and one texture refresh");
        // Another alias write must flush pending reads before its new bytes.
        batch.overlap = true;
        batch.title_written_at(a + 16, 16);
        // SAFETY: retained CPU copy, filled by the preceding flush.
        assert_eq!(unsafe { std::slice::from_raw_parts(data.add(16), 16) }, bytes);
        assert!(batch.refreshes.is_empty());
        // The upload pipe's virtual claims do not name a. B must still wait
        // for its read through b before a copy through a may overwrite it.
        let pipe_data = Box::leak(vec![0u8; p].into_boxed_slice()).as_mut_ptr();
        let piped = crate::shadow::Shadow::unbacked(b as u64, pipe_data, p as u64, false);
        batch.pipe = true;
        crate::upload_pipe::front(vec![(piped, RefreshRanges::One((b + 16, b + 32)))], true);
        batch.title_written_at(a + 16, 16);
        // SAFETY: the pipe has completed its refresh of this retained copy.
        assert_eq!(unsafe { std::slice::from_raw_parts(pipe_data.add(16), 16) }, bytes);
        // A reported external write invalidates the retained certificate.
        crate::ahead::written(b + p, 16);
        batch.add(&other, b + p, 16);
        assert_eq!(batch.refreshes.len(), 1);
        assert!(batch.texture_due(&unrelated, || (b + p, 16)));
        batch.title_written(); // Step::Run still forgets everything.
        assert!(batch.ahead.is_empty() && batch.textures.is_empty());
        assert!(batch.local.copies.is_empty() && batch.local.textures.is_empty());
        #[cfg(feature = "diagnostics")]
        assert_eq!(crate::copyfix::refresh_counts()[1], counts[1] + 1);

        // Real pending copies, no GPU: A drains all, B drains both aliased
        // overlapping shadows but keeps another copy and another range of
        // the same shadow pending. Exercise both pipe-overlap settings.
        let (spanning, _) = make(b, 2 * p);
        for local in [false, true] {
            for overlap in [false, true] {
                let mut pending = Batch::default();
                pending.local.on = local;
                pending.overlap = overlap;
                pending.disjoint = Some(true);
                pending.add(&one, b + 16, 16);
                pending.add(&spanning, b + 16, 16);
                // Set the disjoint range explicitly: watched pending ranges
                // normally merge gaps of up to a page.
                pending.refreshes[1].1 = RefreshRanges::Many(vec![(b + 16, b + 32), (b + p, b + p + 16)]);
                pending.add(&other, b + p, 16);
                pending.add(&nested, b + 16, 16);
                #[cfg(feature = "diagnostics")]
                let before = flush_counts(local);
                pending.title_written_at(a + 16, 16);
                assert_eq!(pending.refreshes.len(), if local { 2 } else { 0 });
                assert_eq!(pending.index.len(), pending.refreshes.len());
                for (i, (shadow, _)) in pending.refreshes.iter().enumerate() {
                    assert_eq!(pending.index[&key(shadow)], i);
                }
                #[cfg(feature = "diagnostics")]
                assert_eq!(flush_counts(local), [before[0] + 1, before[1] + if local { 3 } else { 4 }, before[2]]);
                if local {
                    assert_eq!(pending.refreshes[pending.index[&key(&spanning)]].1.as_slice(), [(b + p, b + p + 16)]);
                    // Re-adding a surviving copy must use its repaired index.
                    pending.add(&other, b + p + 8, 8);
                    assert_eq!(pending.refreshes.len(), 2);
                    #[cfg(feature = "diagnostics")]
                    let before = flush_counts(true);
                    // Boundary-only contact and zero-byte writes flush none.
                    pending.title_written_at(b + p + 16, 1);
                    pending.title_written_at(b + p + 8, 0);
                    assert_eq!(pending.refreshes.len(), 2);
                    #[cfg(feature = "diagnostics")]
                    assert_eq!(flush_counts(true), before);
                    #[cfg(feature = "diagnostics")]
                    let allocations = crate::copystat::test_allocations();
                    // Unmapped/unaliased destination, disjoint from all work.
                    for _ in 0..128 { pending.title_written_at(0x6e30_0000_0000, 16); }
                    #[cfg(feature = "diagnostics")]
                    assert_eq!(crate::copystat::test_allocations(), allocations);
                }
                pending.title_written();
                assert!(pending.refreshes.is_empty() && pending.index.is_empty());
            }
        }

        // A held claim makes the wait deterministic: an alias's pages and
        // a selected copy must finish, an unrelated pending copy need not.
        for (pages, copies, should_wait) in [
            (vec![(b + 16, b + 32)], vec![], true),
            (vec![], vec![key(&one)], true),
            (vec![(b + p, b + 2 * p)], vec![key(&other)], false),
        ] {
            let held = crate::upload_pipe::hold_for_test(&pages, &copies);
            let mut pending = Batch::default();
            pending.local.on = true;
            pending.pipe = true;
            pending.overlap = true;
            pending.add(&one, b + 16, 16);
            pending.add(&other, b + p, 16);
            let (sent, received) = std::sync::mpsc::channel();
            let worker = std::thread::spawn(move || {
                pending.title_written_at(a + 16, 16);
                sent.send(pending.refreshes.len()).unwrap();
            });
            let early = received.recv_timeout(std::time::Duration::from_millis(if should_wait { 30 } else { 3_000 }));
            // Always release and join before asserting, even on failure.
            drop(held);
            worker.join().unwrap();
            if should_wait {
                assert!(matches!(early, Err(std::sync::mpsc::RecvTimeoutError::Timeout)));
                assert_eq!(received.recv().unwrap(), 1);
            } else {
                assert_eq!(early.unwrap(), 1, "unrelated work must stay pending without waiting for its pipe claim");
            }
        }

        // A guard opening invalidates every view before bytes are written,
        // even before another asking publishes the write in the journal.
        other.update(b + p, p);
        let mut generations = Vec::new();
        let guarded = Observation::new(b + p, b + 2 * p, &mut generations);
        assert!(guarded.current(b + p, b + 2 * p, &generations));
        crate::watch::opened_for_writing(a + p);
        assert!(!guarded.current(b + p, b + 2 * p, &generations));
        other.update(b + p, p);
        let remapped = Observation::new(b + p, b + 2 * p, &mut generations);
        assert!(remapped.current(b + p, b + 2 * p, &generations));
        crate::title_memory_remapped(b + p, p);
        assert!(!remapped.current(b + p, b + 2 * p, &generations));

        // Native write-watch observations remain batch-local too. A reported
        // copy in another allocation does not invalidate this observation.
        use windows_sys::Win32::System::Memory::{VirtualAlloc, MEM_COMMIT, MEM_RESERVE};
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: fresh watched allocation retained until process exit.
        let native = unsafe {
            VirtualAlloc(std::ptr::null(), p, MEM_COMMIT | MEM_RESERVE | MEM_WRITE_WATCH, PAGE_READWRITE)
        } as usize;
        assert_ne!(native, 0);
        let (native_copy, _) = make(native, p);
        crate::watch::ask_once(&[(native, native + p)]);
        let mut native_batch = Batch::default();
        let ranges = RefreshRanges::One((native, native + p));
        native_batch.local.remember(key(&native_copy), &ranges);
        native_batch.ahead.insert(key(&native_copy), ranges);
        native_batch.title_written_at(a + 16, 16);
        crate::watch::wrote(a + 16, 16);
        native_batch.add(&native_copy, native, 16);
        assert!(native_batch.refreshes.is_empty());
        crate::watch::ask_once_end();
        native_batch.add(&native_copy, native, 16);
        assert_eq!(native_batch.refreshes.len(), 1, "an ended observation cannot certify reuse");

        // Reserve once, then snapshot many single/multi-range copies without
        // per-copy/per-block allocations. Repeated requests and texture
        // invalidations reuse these slots, including multi-block textures.
        crate::watch::ask_once(&[(native, native + p)]);
        let mut packed = Batch::default();
        packed.local.on = true;
        let ranges = RefreshRanges::Many(vec![(native, native + 16), (native + 32, native + 48)]);
        packed.local.reserve(std::iter::repeat_n(&ranges, 128));
        #[cfg(feature = "diagnostics")]
        let allocations = crate::copystat::test_allocations();
        for i in 0..128 { packed.local.remember(i, &ranges); }
        #[cfg(feature = "diagnostics")]
        assert_eq!(crate::copystat::test_allocations(), allocations);
        packed.local.after_write = true;
        packed.ahead.insert(key(&native_copy), RefreshRanges::One((native, native + p)));
        packed.local.reserve(std::iter::once(&RefreshRanges::One((native, native + p))));
        packed.local.remember(key(&native_copy), &RefreshRanges::One((native, native + p)));
        let texture = Arc::new(3u8);
        assert!(packed.texture_due(&texture, || (native, 2 * p)));
        assert!(packed.local.current(key(&native_copy), native, native + 16));
        #[cfg(feature = "diagnostics")]
        let allocations = crate::copystat::test_allocations();
        for _ in 0..128 {
            packed.add(&native_copy, native, 16);
            // Texture only: retain the buffer's separate observation.
            packed.local.invalidate(&[(native + p, native + 2 * p)], &mut packed.ahead, &mut packed.textures);
            assert!(packed.texture_due(&texture, || (native, 2 * p)));
            assert!(!packed.texture_due(&texture, || panic!("already captured")));
            assert!(!packed.local.current(key(&native_copy), native + 16, native + p + 1));
        }
        #[cfg(feature = "diagnostics")]
        assert_eq!(crate::copystat::test_allocations(), allocations);
        assert!(packed.refreshes.is_empty());
        crate::watch::ask_once_end();
    }

    #[test]
    fn unobserved_memory_is_not_certified_by_unchanged_generations() {
        let mut generations = Vec::new();
        let read = Observation::new(0x6e30_0000_0000, 0x6e30_0000_0010, &mut generations);
        assert!(!read.current(read.from, read.to, &generations));
    }

    #[test]
    fn side_a_forgets_unrelated_coverage_and_does_not_query_texture_memory() {
        let mut batch = Batch::default();
        batch.local.on = false;
        batch.ahead.insert(1, RefreshRanges::One((100, 200)));
        let texture = Arc::new(0u8);
        assert!(batch.texture_due(&texture, || panic!("A does not need texture spans")));
        batch.title_written_at(300, 16);
        assert!(batch.ahead.is_empty() && batch.textures.is_empty());
        assert!(batch.texture_due(&texture, || panic!("A does not need texture spans")));
    }
}
