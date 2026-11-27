//! One flat under-flight batch, completed before submission continues.
//!
//! Discovery does not read title bytes. Jobs keep the existing merging /
//! before locks from the first title read through reference and dirty-run
//! updates. Overlapping copies (including physical aliases) stay in order.
//! A conservative bound admits only batches that cannot exhaust the shared
//! copy budget, including temporary fused reservations. Otherwise the old
//! ordered path decides exactly which pages fit and which flights settle.

use super::*;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI64};
use std::time::Instant;

pub(crate) type Span = (Arc<Shadow>, usize, usize);

pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env =
        *ENV.get_or_init(|| std::env::var_os("VICTORY_UNDER_BATCH").is_some_and(|v| v == "1"));
    victory_core::flip::UNDER_BATCH.on(env)
}

pub(super) struct Part {
    pub(super) now: u64,
    pub(super) stale: Vec<usize>,
}

pub(super) struct Prepared {
    ranges: Vec<(usize, usize)>,
    pub(super) parts: Vec<Part>,
    copies: usize,
}

/// Includes the worst temporary reservation of the fused path, not only
/// the copies finally charged. Unaligned copy offsets / byte mode can
/// make every alternating byte a separate copy. Aligned word mode has at
/// most two byte edges plus runs longer than 256 bytes.
fn copy_bound(start: usize, lo: usize, n: usize, words: bool) -> usize {
    if words && start.is_multiple_of(4) {
        n / 260
            + if lo.is_multiple_of(4) && n.is_multiple_of(4) {
                1
            } else {
                3
            }
    } else {
        n.div_ceil(2)
    }
}

fn prepare(shadow: &Shadow, from: usize, to: usize) -> Option<Prepared> {
    if shadow.has_lazy_resync_under_writes(from, to.saturating_sub(from)) { return None; }
    let mut plan = Prepared {
        ranges: Vec::new(),
        parts: Vec::new(),
        copies: 0,
    };
    if shadow.no_pending() {
        return Some(plan);
    }
    let (start, end) = (shadow.start as usize, (shadow.start + shadow.len) as usize);
    let (from, to) = (from.max(start), to.min(end));
    if from >= to {
        return Some(plan);
    }
    let busy = shadow
        .pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .filter(|&&(a, e)| a < to && e > from)
        .map(|&(a, e)| (a.max(from), e.min(to)))
        .collect();
    plan.ranges = joined(busy);
    if plan.ranges.is_empty() {
        return Some(plan);
    }
    if shadow.watched.load(Ordering::Relaxed) == NOT_WATCHED {
        return None;
    }
    for &(a, e) in &plan.ranges {
        let t = Instant::now();
        let (now, written) = crate::watch::writes(a, e, true)?;
        let t = under_ns(0, t);
        let stale = {
            let copied = shadow.copied.lock().unwrap_or_else(|e| e.into_inner());
            stale_pages_in(start / PAGE, &copied, a, e, &written)
        };
        under_ns(1, t);
        if shadow.card.is_some() {
            for &page in &stale {
                let (lo, hi) = ((page * PAGE).max(a), ((page + 1) * PAGE).min(e));
                plan.copies = plan.copies.saturating_add(copy_bound(
                    start,
                    lo,
                    hi - lo,
                    crate::host::words_under(),
                ));
            }
        }
        plan.parts.push(Part { now, stale });
    }
    Some(plan)
}

fn root(parents: &mut [usize], mut i: usize) -> usize {
    while parents[i] != i {
        parents[i] = parents[parents[i]];
        i = parents[i];
    }
    i
}

fn join(parents: &mut [usize], a: usize, b: usize) {
    let (a, b) = (root(parents, a), root(parents, b));
    parents[b] = a;
}

/// Connected overlaps form one job, with entries in original traversal
/// order. Touching intervals need no serialization. `ranges` are canonical
/// physical addresses for scheduling only: they never become upload or
/// landing-exclusion ranges.
fn groups(ids: &[u64], mut ranges: Vec<(usize, usize, usize)>) -> Vec<Vec<usize>> {
    let mut parents: Vec<usize> = (0..ids.len()).collect();
    let mut copies = HashMap::new();
    for (i, &id) in ids.iter().enumerate() {
        if let Some(&earlier) = copies.get(&id) {
            join(&mut parents, earlier, i);
        } else {
            copies.insert(id, i);
        }
    }
    ranges.sort_unstable();
    let mut previous = None;
    for (a, b, i) in ranges {
        match previous {
            Some((end, earlier)) if a < end => {
                join(&mut parents, earlier, i);
                previous = Some((end.max(b), earlier));
            }
            _ => previous = Some((b, i)),
        }
    }
    let mut places = HashMap::new();
    let mut jobs: Vec<Vec<usize>> = Vec::new();
    for i in 0..ids.len() {
        let r = root(&mut parents, i);
        let place = *places.entry(r).or_insert_with(|| {
            jobs.push(Vec::new());
            jobs.len() - 1
        });
        jobs[place].push(i);
    }
    jobs
}

fn jobs(spans: &[Span], plans: &[Prepared]) -> Vec<Vec<usize>> {
    let mut canonical = HashMap::new();
    let mut ranges = Vec::new();
    for (i, plan) in plans.iter().enumerate() {
        for (&(a, e), part) in plan.ranges.iter().zip(&plan.parts) {
            for &page in &part.stale {
                let (lo, hi) = ((page * PAGE).max(a), ((page + 1) * PAGE).min(e));
                let block = lo / crate::land::BLOCK * crate::land::BLOCK;
                // pages_of includes every alias, even above MANY_VIEWS.
                let base = *canonical.entry(block).or_insert_with(|| {
                    crate::inplace::pages_of(block)
                        .into_iter()
                        .min()
                        .unwrap_or(block)
                });
                ranges.push((base + lo - block, base + hi - block, i));
            }
        }
    }
    let ids: Vec<u64> = spans.iter().map(|s| s.0.id()).collect();
    let mut jobs = groups(&ids, ranges);
    jobs.retain(|group| {
        group
            .iter()
            .any(|&i| plans[i].parts.iter().any(|p| !p.stale.is_empty()))
    });
    jobs
}

// Attempts, jobs, wall ns (discovery through join), job ns, serial fallbacks.
static STATS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(crate) fn merge(mut spans: Vec<Span>, runs_left: &mut usize) -> Vec<Span> {
    if spans.is_empty() {
        return spans;
    }
    let began = Instant::now();
    let _changing = crate::nothing_new::changing();
    // Disjoint busy ranges let discovery happen before any of them updates
    // copied. Preserve the old overlapping-range traversal with LIGHT=0.
    let plans = crate::watch::light()
        .then(|| {
            spans
                .iter()
                .map(|(s, a, e)| prepare(s, *a, *e))
                .collect::<Option<Vec<_>>>()
        })
        .flatten();
    let plans = plans.filter(|plans| {
        plans.iter().fold(0usize, |n, p| n.saturating_add(p.copies)) <= *runs_left
            && *runs_left <= i64::MAX as usize
    });
    STATS[0].fetch_add(1, Ordering::Relaxed);
    if let Some(plans) = plans {
        let jobs = jobs(&spans, &plans);
        let left = AtomicI64::new(*runs_left as i64);
        let stale: Vec<AtomicBool> = spans.iter().map(|_| AtomicBool::new(false)).collect();
        crate::land::each_under(jobs.len(), &|job| {
            let began = Instant::now();
            for &i in &jobs[job] {
                let plan = &plans[i];
                let settle = spans[i].0.merge_under_ranges::<true>(
                    &plan.ranges,
                    &mut 0,
                    Some((plan, &left)),
                );
                stale[i].store(settle, Ordering::Relaxed);
            }
            STATS[3].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
        });
        let left = left.into_inner();
        debug_assert!(left >= 0, "admitted under batch exhausted its bound");
        *runs_left = left.max(0) as usize;
        STATS[1].fetch_add(jobs.len() as u64, Ordering::Relaxed);
        // All jobs and their borrows are done before moving any Arc. The
        // result keeps serial traversal order for the existing settle path.
        spans = spans
            .into_iter()
            .zip(stale)
            .filter_map(|(span, stale)| stale.into_inner().then_some(span))
            .collect();
    } else {
        STATS[4].fetch_add(1, Ordering::Relaxed);
        spans.retain(|(s, a, e)| s.merge_under_writes(*a, *e - *a, runs_left));
    }
    STATS[2].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
    spans
}

pub(crate) fn log(frames: f64) {
    let s = STATS
        .each_ref()
        .map(|s| s.swap(0, Ordering::Relaxed) as f64 / frames);
    if s[0] > 0.0 {
        tracing::info!(
            "under batch per frame (VICTORY_UNDER_BATCH): {:.1} jobs, {:.1} batches, {:.2} wall ms, {:.2} ms on workers (including submit), {:.1} serial fallbacks",
            s[1],
            s[0] - s[4],
            s[2] / 1e6,
            s[3] / 1e6,
            s[4],
        );
    }
}

#[cfg(test)]
#[path = "shadow_under_tests.rs"]
mod tests;
