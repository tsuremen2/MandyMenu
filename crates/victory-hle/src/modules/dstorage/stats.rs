//! Allocation-free request counters, with formatting only at reporting time.
//! Atomic snapshots are approximate at window boundaries: a concurrent record
//! may straddle two windows, but no writer waits for the reporting thread.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::{BCPACK, HRESULT, Job, Scheduler, ZLIB, source_path, text};

#[derive(Default)]
pub(super) struct Hist {
    buckets: [AtomicU64; 25],
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

impl Hist {
    pub fn record(&self, elapsed: Duration) {
        let us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        let bucket = us.checked_ilog2().unwrap_or(0).min(24) as usize;
        self.buckets[bucket].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    pub fn take(&self) -> Snapshot {
        let buckets = std::array::from_fn(|i| take(&self.buckets[i]));
        let count = take(&self.count);
        let sum = take(&self.sum_us);
        Snapshot {
            buckets,
            count,
            mean_ms: if count == 0 {
                0.0
            } else {
                sum as f64 / count as f64 / 1000.0
            },
            max_ms: take(&self.max_us) as f64 / 1000.0,
        }
    }
}

pub(super) struct Snapshot {
    buckets: [u64; 25],
    pub count: u64,
    pub mean_ms: f64,
    pub max_ms: f64,
}

impl Snapshot {
    pub fn p(&self, q: f64) -> f64 {
        if self.count == 0 {
            return 0.0;
        }
        let rank = ((self.count as f64 * q.clamp(0.0, 1.0)).ceil() as u64).max(1);
        let mut seen = 0;
        for (i, n) in self.buckets.iter().enumerate() {
            seen += n;
            if seen >= rank {
                return if i == 24 {
                    self.max_ms
                } else {
                    self.max_ms.min((1u64 << (i + 1)) as f64 / 1000.0)
                };
            }
        }
        self.max_ms
    }
}

fn take(value: &AtomicU64) -> u64 {
    value.swap(0, Ordering::Relaxed)
}

#[derive(Default)]
pub(super) struct Split {
    ns: AtomicU64,
    count: AtomicU64,
    bytes: AtomicU64,
}

impl Split {
    pub fn record(&self, elapsed: Duration, bytes: usize) {
        self.ns
            .fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn time<T>(&self, bytes: usize, work: impl FnOnce() -> T) -> T {
        let start = Instant::now();
        let result = work();
        self.record(start.elapsed(), bytes);
        result
    }

    fn take_ms(&self) -> f64 {
        take(&self.count);
        take(&self.bytes);
        take(&self.ns) as f64 / 1e6
    }
}

#[derive(Default)]
pub(super) struct Stats {
    pub wait: Hist,
    exec: Hist,
    total: Hist,
    pub status: Hist,
    pub read: Split,
    pub inflate: Split,
    pub bcpack: Split,
    pub copy: Split,
    pub dest_open: Split,
    pub dest_close: Split,
    pub finish: Split,
    started: AtomicU64,
    finished: AtomicU64,
    destination_bytes: AtomicU64,
    source_bytes: AtomicU64,
    exec_ns: AtomicU64,
    formats: [[AtomicU64; 2]; 4],
    pub busy_now: AtomicUsize,
    pub threads: AtomicUsize,
    slow: AtomicU64,
    slow_budget: AtomicU64,
    last_emit: AtomicU64,
}

pub(super) fn stats() -> &'static Stats {
    static STATS: OnceLock<Stats> = OnceLock::new();
    STATS.get_or_init(Stats::default)
}

pub(super) fn started(job: &Job) {
    let s = stats();
    s.started.fetch_add(1, Ordering::Relaxed);
    s.wait.record(job.started.duration_since(job.submitted));
}

/// The guard also restores the gauge on early error returns.
pub(super) struct Busy;

impl Busy {
    pub fn enter() -> Self {
        stats().busy_now.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        stats().busy_now.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(super) fn slow_ms() -> u64 {
    static SLOW: OnceLock<u64> = OnceLock::new();
    *SLOW.get_or_init(|| {
        std::env::var("VICTORY_DSTORAGE_SLOW_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(2000)
    })
}

/// Reserves at most sixteen reports per monotonic second, independently of tick.
fn slow_permitted(budget: &AtomicU64, second: u64) -> bool {
    budget
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            let used = if old >> 5 == second { old & 31 } else { 0 };
            (used < 16).then_some((second << 5) | (used + 1))
        })
        .is_ok()
}

/// Called with the scheduler locked, before publishing completion: the file
/// and request name still belong to a pending request and remain valid here.
pub(super) fn completed(
    job: &Job,
    begin: Instant,
    end: Instant,
    result: Result<(), HRESULT>,
) {
    let finished = Instant::now();
    let s = stats();
    let wait = job.started.duration_since(job.submitted);
    let exec = end.duration_since(begin);
    let total = finished.duration_since(job.submitted);
    s.exec.record(exec);
    s.total.record(total);
    s.exec_ns
        .fetch_add(exec.as_nanos() as u64, Ordering::Relaxed);
    s.finished.fetch_add(1, Ordering::Relaxed);
    let request = &job.request;
    s.destination_bytes
        .fetch_add(u64::from(request.destination_size), Ordering::Relaxed);
    s.source_bytes
        .fetch_add(u64::from(request.source_size), Ordering::Relaxed);
    let format = match (request.options & ZLIB != 0, request.options & BCPACK != 0) {
        (true, false) => 0,
        (false, true) => 1,
        (true, true) => 2,
        (false, false) => 3,
    };
    s.formats[format][0].fetch_add(1, Ordering::Relaxed);
    s.formats[format][1].fetch_add(u64::from(request.destination_size), Ordering::Relaxed);
    let threshold = slow_ms();
    if threshold == 0 || total <= Duration::from_millis(threshold) {
        return;
    }
    s.slow.fetch_add(1, Ordering::Relaxed);
    if !slow_permitted(&s.slow_budget, now_ms() / 1000) {
        return;
    }
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    tracing::info!(
        path = source_path(request),
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        options = format_args!("{:#x}", request.options),
        name = text(request.name),
        total_ms = format_args!("{:.1}", ms(total)),
        wait_ms = format_args!("{:.1}", ms(wait)),
        exec_ms = format_args!("{:.1}", ms(exec)),
        result = result.map_or_else(|hr| format!("{:#010x}", hr as u32), |()| "ok".into()),
        "dstorage: slow request"
    );
}

/// Milliseconds since this process first samples its monotonic reporting clock.
fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub(super) fn tick(scheduler: &Scheduler) {
    let s = stats();
    let now = now_ms();
    let last = s.last_emit.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 1000
        || s.last_emit
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let secs = (now - last) as f64 / 1000.0;
    let (pending, waiting, unsubmitted, statuses, staged_mb, staging_mb, oldest_ms, oldest) = {
        let lanes = scheduler.lock();
        let waiting: usize = lanes.lanes.values().map(|l| l.reads.len()).sum();
        let pending = waiting + lanes.lanes.values().map(|l| l.running.len()).sum::<usize>();
        let unsubmitted: usize = lanes.lanes.values().map(|l| l.unsubmitted.len()).sum();
        let statuses: usize = lanes.lanes.values().map(|l| l.statuses.len()).sum();
        let (age, oldest) = lanes
            .oldest_pending()
            .map_or((0.0, String::new()), |(at, r)| {
                let elapsed = at.elapsed();
                let detail = if slow_ms() != 0 && elapsed > Duration::from_millis(slow_ms()) {
                    format!("{}@{}+{}", source_path(r), r.offset, r.source_size)
                } else {
                    String::new()
                };
                (elapsed.as_secs_f64() * 1000.0, detail)
            });
        (
            pending,
            waiting,
            unsubmitted,
            statuses,
            lanes.staged as f64 / 1e6,
            lanes.staging as f64 / 1e6,
            age,
            oldest,
        )
    };
    let started = take(&s.started);
    let finished = take(&s.finished);
    let destination = take(&s.destination_bytes);
    let source = take(&s.source_bytes);
    let exec_ns = take(&s.exec_ns);
    let wait = s.wait.take();
    let exec = s.exec.take();
    let total = s.total.take();
    let status = s.status.take();
    let splits = [
        &s.read,
        &s.inflate,
        &s.bcpack,
        &s.copy,
        &s.dest_open,
        &s.dest_close,
        &s.finish,
    ]
    .map(Split::take_ms);
    let formats: [(u64, f64); 4] =
        std::array::from_fn(|i| (take(&s.formats[i][0]), take(&s.formats[i][1]) as f64 / 1e6));
    let slow = take(&s.slow);
    if started == 0 && finished == 0 && pending == 0 && unsubmitted == 0 && statuses == 0 {
        return;
    }
    tracing::info!(
        req_per_s = format_args!("{:.1}", finished as f64 / secs),
        mb_per_s = format_args!("{:.1}", destination as f64 / secs / 1e6),
        src_mb_per_s = format_args!("{:.1}", source as f64 / secs / 1e6),
        pending,
        waiting,
        unsubmitted,
        statuses,
        staged_mb = format_args!("{staged_mb:.1}"),
        staging_mb = format_args!("{staging_mb:.1}"),
        oldest_ms = format_args!("{oldest_ms:.1}"),
        oldest,
        wait_ms = format_args!("{:.1}/{:.1}/{:.1}", wait.p(0.5), wait.p(0.9), wait.p(0.99)),
        exec_ms = format_args!("{:.1}/{:.1}", exec.p(0.5), exec.p(0.99)),
        total_ms = format_args!(
            "{:.1}/{:.1}/{:.1}/{:.1}",
            total.p(0.5),
            total.p(0.9),
            total.p(0.99),
            total.max_ms
        ),
        total_mean_ms = format_args!("{:.1}", total.mean_ms),
        status_ms = format_args!("{:.1}/{:.1}", status.p(0.5), status.p(0.99)),
        split_ms = format_args!(
            "read={:.1},inflate={:.1},bcpack={:.1},copy={:.1},open={:.1},close={:.1},finish={:.1}",
            splits[0], splits[1], splits[2], splits[3], splits[4], splits[5], splits[6]
        ),
        formats = format_args!(
            "zlib={}/{:.1},bcpack={}/{:.1},zlib_bcpack={}/{:.1},raw={}/{:.1}",
            formats[0].0,
            formats[0].1,
            formats[1].0,
            formats[1].1,
            formats[2].0,
            formats[2].1,
            formats[3].0,
            formats[3].1
        ),
        busy_avg = format_args!("{:.1}", exec_ns as f64 / (secs * 1e9)),
        busy_now = s.busy_now.load(Ordering::Relaxed),
        threads = s.threads.load(Ordering::Relaxed),
        slow,
        fast = super::fast(),
        "dstorage stream: last {secs:.1} s"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantiles_use_bucket_upper_bounds_clamped_to_maximum() {
        let h = Hist::default();
        assert_eq!(h.take().p(0.99), 0.0);
        for us in [0, 1, 2, 3, 4, 7, 8, 15, 16, 31] {
            h.record(Duration::from_micros(us));
        }
        let s = h.take();
        assert_eq!(s.count, 10);
        assert_eq!(s.mean_ms, 0.0087);
        assert_eq!(s.p(0.0), 0.002);
        assert_eq!(s.p(0.5), 0.008);
        assert_eq!(s.p(0.9), 0.031);
        assert_eq!(s.p(0.99), 0.031);
        assert_eq!(s.p(1.0), s.max_ms);
        assert_eq!(h.take().count, 0);
        h.record(Duration::from_micros(1 << 25));
        assert_eq!(h.take().p(0.5), (1u64 << 25) as f64 / 1000.0);
    }

    #[test]
    fn outliers_have_an_independent_per_second_budget() {
        let budget = AtomicU64::new(0);
        for _ in 0..16 {
            assert!(slow_permitted(&budget, 3));
        }
        assert!(!slow_permitted(&budget, 3));
        assert!(slow_permitted(&budget, 4));
    }
}
