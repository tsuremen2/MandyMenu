//! Adapted from pepezin-ai VIctory-NVIDIA (foxhound) 19720fee0.
//! Keep only empty scratch storage between submissions. The span table has
//! both the legacy hazard envelope and this branch's disjoint asking ranges.

use super::*;
use std::sync::Arc;

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::BATCH_REUSE.on(*ENV.get_or_init(|| {
        std::env::var_os("VICTORY_BATCH_REUSE").is_some_and(|v| v == "1")
    }))
}

pub(super) struct Span<T> {
    pub copy: Arc<T>,
    pub from: usize,
    pub to: usize,
    pub ranges: RefreshRanges,
}

pub(super) struct Spans<T> {
    pub copies: Vec<Span<T>>,
    pub index: ByCopy<usize>,
    last: (usize, usize),
}

impl<T> Default for Spans<T> {
    fn default() -> Self {
        Self { copies: Vec::new(), index: ByCopy::default(), last: (0, 0) }
    }
}

impl<T> Spans<T> {
    pub(super) fn clear(&mut self) {
        self.copies.clear();
        self.index.clear();
        self.last = (0, 0);
    }

    pub(super) fn note(&mut self, copy: &Arc<T>, from: usize, len: usize, gap: usize) {
        let key = Arc::as_ptr(copy) as usize;
        let at = if self.last.0 == key && key != 0 {
            self.last.1
        } else {
            *self.index.entry(key).or_insert_with(|| {
                let at = self.copies.len();
                self.copies.push(Span {
                    copy: copy.clone(), from, to: from + len, ranges: RefreshRanges::default(),
                });
                at
            })
        };
        self.last = (key, at);
        let span = &mut self.copies[at];
        span.from = span.from.min(from);
        span.to = span.to.max(from + len);
        span.ranges.push(from, from.saturating_add(len), gap);
    }

    pub(super) fn get(&self, key: usize) -> Option<&Arc<T>> {
        Some(&self.copies.get(*self.index.get(&key)?)?.copy)
    }
}

thread_local! {
    static SPARE: std::cell::Cell<Option<Batch>> = const { std::cell::Cell::new(None) };
}

static COUNTS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

pub(super) fn line(seconds: f64) {
    let c = COUNTS.each_ref().map(|n| n.swap(0, Ordering::Relaxed));
    if c.iter().any(|&n| n != 0) {
        let s = seconds.max(f64::EPSILON);
        tracing::info!("submission batches per second (VICTORY_BATCH_REUSE): {:.1} reused, {:.1} new, {:.1} span walks, {:.1} copies", c[0] as f64 / s, c[1] as f64 / s, c[2] as f64 / s, c[3] as f64 / s);
    }
}

impl Batch {
    pub(super) fn reused() -> Self {
        if !on() { return Self::default(); }
        let spare = SPARE.take();
        COUNTS[usize::from(spare.is_none())].fetch_add(1, Ordering::Relaxed);
        let mut batch = spare.unwrap_or_default();
        batch.reuse = true;
        // Captured modes/certificates cannot survive a submission or flip.
        batch.local.on = refresh_local::on();
        batch
    }

    pub(super) fn give_back(mut self) {
        if !self.reuse { return; }
        // Batch::drop used to do this. A TLS spare must never retain pipe work.
        if self.pipe { self.pipe_wait(); }
        self.pipe = false;
        self.overlap = false;
        self.forward = None;
        self.local.clear();
        self.refreshes.clear();
        self.selected_refreshes.clear();
        self.selected_textures.clear();
        self.wait_copies.clear();
        self.index.clear();
        self.textures.clear();
        self.due.clear();
        self.placed.clear();
        self.fills.clear();
        self.ahead.clear();
        self.disjoint = None;
        self.front = false;
        self.spans.clear();
        self.forced_writes.clear();
        self.spans_ready = false;
        self.ranges.clear();
        self.touches.clear();
        SPARE.set(Some(self));
    }

    pub(super) fn copy_spans(&mut self, runs: &[&HostList]) {
        if self.spans_ready { return; }
        let disjoint = self.disjoint();
        for list in runs {
            self.note_spans(&list.deferred().copies, disjoint);
        }
        self.spans_ready = true;
        COUNTS[2].fetch_add(1, Ordering::Relaxed);
        COUNTS[3].fetch_add(self.spans.copies.len() as u64, Ordering::Relaxed);
    }

    fn note_spans(&mut self, steps: &[Step], disjoint: bool) {
        for step in steps {
            match step {
                Step::Refresh(copy, from, len) => {
                    self.spans.note(copy, *from, *len, crate::refresh_ranges::gap(disjoint, copy.unwatched()));
                }
                Step::GpuWrite(copy, from, len) => self.forced_writes.push((copy.clone(), *from, *len)),
                _ => {}
            }
        }
    }

    pub(super) fn refresh_front_reused(&mut self, runs: &[&HostList], parts: &[usize], mut planning: crate::timeline::Span) {
        self.copy_spans(runs);
        let mut due = Vec::new();
        for (n, list) in runs.iter().enumerate() {
            if parts.contains(&n) { self.touches.push(Touch::Part); }
            for step in &list.deferred().copies {
                match step {
                    Step::Refresh(s, at, len) => self.touches.push(Touch::Refresh(Arc::as_ptr(s) as usize, *at, *at + *len)),
                    Step::GpuWrite(s, ..) => self.touches.push(Touch::Write(Arc::as_ptr(s) as usize)),
                    Step::Texture(staging) if wide_textures() => {
                        if self.texture_due(staging, || staging.memory()) { due.push(staging.clone()); }
                    }
                    _ => {}
                }
            }
        }
        planning.next("refreshes in front: the spans");
        let disjoint = self.disjoint();
        let spans = front_ranges(self.touches.drain(..), |key| {
            crate::refresh_ranges::gap(disjoint, self.spans.get(key).is_none_or(|s| s.unwatched()))
        }).into_iter().filter_map(|(key, ranges)| Some((self.spans.get(key)?.clone(), ranges))).collect();
        self.refresh_spans(spans, due, planning);
    }

    pub(super) fn stale_under_flights(&self, under_batch: bool) -> Vec<(Arc<crate::shadow::Shadow>, usize, usize)> {
        let scanning = std::time::Instant::now();
        let spans = self.spans.copies.iter().filter(|s| s.copy.writes_pending())
            .map(|s| (s.copy.clone(), s.from, s.to)).collect();
        // Keep this branch's UAV-only lazy-copyback hazards, including retry
        // checks after a flight lands. They are not ordinary refresh spans.
        let forced = if crate::shadow::lazy_copyback() {
            self.forced_writes.iter()
                .filter(|(s, at, len)| s.writes_pending() && s.has_lazy_resync_under_writes(*at, *len))
                .map(|(s, at, len)| (s.clone(), *at, *at + *len)).collect()
        } else { Vec::new() };
        stale_of(spans, forced, under_batch, scanning)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shared_spans_match_separate_envelopes_and_disjoint_asking() {
        let copies: Vec<_> = (0..9).map(Arc::new).collect();
        let mut seed = 0x9182_7374u64;
        for gap in [0, 16, 4096, usize::MAX] {
            let mut spans = Spans::default();
            let mut expected: ByCopy<(usize, usize, RefreshRanges)> = ByCopy::default();
            let mut order = Vec::new();
            for _ in 0..3000 {
                seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17;
                let copy = &copies[seed as usize % copies.len()];
                let from = (seed >> 8) as usize % 65536;
                let len = (seed >> 24) as usize % 2048;
                let key = Arc::as_ptr(copy) as usize;
                spans.note(copy, from, len, gap);
                let e = expected.entry(key).or_insert_with(|| {
                    order.push(key);
                    (from, from + len, RefreshRanges::default())
                });
                e.0 = e.0.min(from);
                e.1 = e.1.max(from + len);
                e.2.push(from, from + len, gap);
            }
            for (s, key) in spans.copies.iter().zip(order) {
                assert_eq!(Arc::as_ptr(&s.copy) as usize, key);
                let e = &expected[&key];
                assert_eq!((s.from, s.to, &s.ranges), (e.0, e.1, &e.2));
                assert!(Arc::ptr_eq(spans.get(key).unwrap(), &s.copy));
            }
            spans.clear();
            assert!(spans.copies.is_empty() && spans.index.is_empty());
            assert!(copies.iter().all(|c| Arc::strong_count(c) == 1));
        }
    }

    #[test]
    fn reused_batches_forget_coverage_and_resample_after_flips() {
        use victory_core::flip::{BATCH_REUSE, REFRESH_LOCAL_INVALIDATE, Side};
        let _restore = crate::flip::tests::Restore::new(vec![&BATCH_REUSE, &REFRESH_LOCAL_INVALIDATE]);
        BATCH_REUSE.set(Side::B);
        REFRESH_LOCAL_INVALIDATE.set(Side::B);
        let mut batch = Batch::reused();
        let texture = Arc::new(4u32);
        assert!(batch.local.on);
        assert!(batch.texture_due(&texture, || (0, 0)));
        batch.ahead.insert(7, RefreshRanges::One((10, 20)));
        batch.ranges.extend([(10, 20), (30, 40)]);
        let capacity = batch.ranges.capacity();
        batch.front = true;
        batch.disjoint = Some(true);
        batch.give_back();
        BATCH_REUSE.set(Side::A);
        let off = Batch::reused();
        assert!(!off.reuse);
        drop(off);
        BATCH_REUSE.set(Side::B);
        REFRESH_LOCAL_INVALIDATE.set(Side::A);
        let mut batch = Batch::reused();
        assert!(!batch.local.on && !batch.local.after_write && !batch.front);
        assert!(batch.ahead.is_empty() && batch.ranges.is_empty());
        assert!(batch.disjoint.is_none() && batch.forward.is_none());
        assert_eq!(batch.ranges.capacity(), capacity);
        assert!(batch.texture_due(&texture, || (0, 0)));
        batch.give_back();
    }
}
