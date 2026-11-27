//! Diagnostics for the independently selectable copy-cost experiments.
use std::sync::OnceLock;

/// HLE resolver startup, before the title makes allocations.
pub fn configure() {
    let _ = (
        watch_unwatched(),
        guards_rwlock(),
        refused_memo(),
        refresh_ranges(),
    );
}

pub(crate) fn guards_rwlock() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    static SAID: std::sync::Once = std::sync::Once::new();
    let on = victory_core::flip::GUARDS_RWLOCK
        .on(*ENV
            .get_or_init(|| std::env::var_os("VICTORY_GUARDS_RWLOCK").is_some_and(|v| v == "1")));
    if on {
        SAID.call_once(|| tracing::info!("VICTORY_GUARDS_RWLOCK=1: guard checks share the lock"));
    }
    on
}

pub(crate) fn refused_memo() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    static SAID: std::sync::Once = std::sync::Once::new();
    let on = victory_core::flip::WATCH_REFUSED_MEMO.on(*ENV
        .get_or_init(|| std::env::var_os("VICTORY_WATCH_REFUSED_MEMO").is_some_and(|v| v == "1")));
    if on {
        SAID.call_once(|| {
            tracing::info!(
                "VICTORY_WATCH_REFUSED_MEMO=1: remember refused write-watch requests until remap"
            )
        });
    }
    on
}

pub(crate) fn refresh_ranges() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    static SAID: std::sync::Once = std::sync::Once::new();
    let on = victory_core::flip::REFRESH_RANGES
        .on(*ENV
            .get_or_init(|| std::env::var_os("VICTORY_REFRESH_RANGES").is_some_and(|v| v == "1")));
    if on {
        SAID.call_once(|| {
            tracing::info!(
                "VICTORY_REFRESH_RANGES=1: disjoint refreshes; no gaps for unwatched copies"
            )
        });
    }
    on
}

/// Reservations keep their write-watch flag for their entire lifetime.
pub fn watch_unwatched() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("VICTORY_WATCH_UNWATCHED").is_some_and(|v| v == "1");
        if on {
            tracing::info!("VICTORY_WATCH_UNWATCHED=1: native write-watch reservations and dedicated private guards (startup only)");
        }
        on
    })
}

#[derive(Clone, Copy)]
pub(crate) enum Count {
    Whole,
    Checked,
    Copied,
    PrivateBlocks,
    Reserved,
    GuardWaitNs,
    GuardReads,
    KernelAsks,
    Refused,
    RefusedSkipped,
    RefreshRanges,
    RefreshBytes,
    RefreshEnvelope,
    CardQueueDrained,
    CardScanVisits,
    RefreshLocalInvalidations,
    RefreshGlobalInvalidations,
    /// Scheduling/dedup requests skipped after a local write, not byte copies.
    RefreshAvoided,
}

#[cfg(feature = "diagnostics")]
static COUNTS: [std::sync::atomic::AtomicU64; 18] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 18];

pub(crate) fn add(count: Count, n: usize) {
    #[cfg(feature = "diagnostics")]
    COUNTS[count as usize].fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (count, n);
}

/// Read without resetting, for assertions in an isolated test process.
#[cfg(all(test, feature = "diagnostics"))]
pub(crate) fn refresh_counts() -> [u64; 3] {
    [Count::RefreshLocalInvalidations, Count::RefreshGlobalInvalidations, Count::RefreshAvoided]
        .map(|count| COUNTS[count as usize].load(std::sync::atomic::Ordering::Relaxed))
}

#[cfg(feature = "diagnostics")]
pub(crate) fn line(seconds: f64) {
    let seconds = seconds.max(0.001);
    let c = COUNTS
        .each_ref()
        .map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / seconds);
    tracing::info!(
        "copyfix per second: whole {:.2} MB, watched checked {:.2} MB, watched copied {:.2} MB, private blocks guarded {:.0}, native watched reservations {:.2} MB; WATCH_UNWATCHED={}",
        c[0] / 1e6,
        c[1] / 1e6,
        c[2] / 1e6,
        c[3],
        c[4] / 1e6,
        watch_unwatched()
    );
    tracing::info!(
        "copyfix per second: guard lock wait {:.2} ms, shared checks {:.0}; GUARDS_RWLOCK={}",
        c[5] / 1e6,
        c[6],
        guards_rwlock()
    );
    tracing::info!(
        "copyfix per second: kernel askings {:.0}, refused {:.0}, skipped {:.0}; WATCH_REFUSED_MEMO={}",
        c[7],
        c[8],
        c[9],
        refused_memo()
    );
    tracing::info!(
        "copyfix per second: refresh ranges {:.0}, scheduled checks {:.2} MB, min/max envelope {:.2} MB; REFRESH_RANGES={}",
        c[10],
        c[11] / 1e6,
        c[12] / 1e6,
        refresh_ranges()
    );
    tracing::info!(
        "copyfix per second: card queue entries drained {:.0}, scan would visit {:.0}; CARD_DIRTY_QUEUE={} (queue drains only)",
        c[13], c[14], crate::shadow::dirty_queue::on()
    );
    tracing::info!(
        "copyfix per second: refresh invalidations local {:.0}, global {:.0}, refresh requests avoided {:.0}; REFRESH_LOCAL_INVALIDATE={} (avoided after local writes)",
        c[15], c[16], c[17], crate::host::refresh_local::on()
    );
}
