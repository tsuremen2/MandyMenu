//! Independently switchable correctness ports; no shader translation changes.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

macro_rules! switch {
    ($function:ident, $id:ident, $name:literal) => {
        pub(crate) fn $function() -> bool {
            static ON: OnceLock<bool> = OnceLock::new();
            victory_core::flip::$id.on(*ON.get_or_init(|| std::env::var_os($name).is_some_and(|v| v == "1")))
        }
    };
}

switch!(texture_readback_pending, TEXTURE_READBACK_PENDING, "VICTORY_TEXTURE_READBACK_PENDING");
switch!(pipeline_panic_finish, PIPELINE_PANIC_FINISH, "VICTORY_PIPELINE_PANIC_FINISH");
switch!(texture_flip_record, TEXTURE_FLIP_RECORD, "VICTORY_TEXTURE_FLIP_RECORD");
switch!(bake_detect_wide, BAKE_DETECT_WIDE, "VICTORY_BAKE_DETECT_WIDE");

/// Startup-only: pending open-list flips must be tracked from their creation.
pub(crate) fn bake_flush() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_FLUSH").is_some_and(|v| v == "1"))
}

switch!(descriptor_heap_id, DESCRIPTOR_HEAP_ID, "VICTORY_DESCRIPTOR_HEAP_ID");

pub(crate) struct Counter(AtomicU64);

impl Counter {
    const fn new() -> Self { Self(AtomicU64::new(0)) }
    pub(crate) fn add(&self, n: u64) { self.0.fetch_add(n, Ordering::Relaxed); }
    fn line(&self, name: &str, seconds: f64) {
        let n = self.0.swap(0, Ordering::Relaxed);
        if n != 0 {
            tracing::info!(counter = name, count = n, per_second = n as f64 / seconds, "correctness fixes");
        }
    }
}

pub(crate) static READBACK_PENDING: Counter = Counter::new();
pub(crate) static PIPELINE_PANICS: Counter = Counter::new();
pub(crate) static UPLOAD_KEYS: Counter = Counter::new();
pub(crate) static STALE_UPLOAD: Counter = Counter::new();
pub(crate) static BAKE_WIDE: Counter = Counter::new();
pub(crate) static BAKE_DRAINS: Counter = Counter::new();
pub(crate) static BAKE_PROMOTED: Counter = Counter::new();
pub(crate) static BAKE_PUBLISHED: Counter = Counter::new();
pub(crate) static BAKE_SYNC: Counter = Counter::new();
pub(crate) static FENCE_HOLDS: Counter = Counter::new();
pub(crate) static STALE_RELEASE: Counter = Counter::new();

pub(crate) fn line(seconds: f64) {
    BAKE_WIDE.line("additional_bake_draws_detected", seconds);
    BAKE_DRAINS.line("bake_ahead_jobs_waited", seconds);
    BAKE_PROMOTED.line("bake_pending_slots_promoted", seconds);
    BAKE_PUBLISHED.line("bake_uploaded_slots_published", seconds);
    BAKE_SYNC.line("bake_synchronous_upload_lists", seconds);
    UPLOAD_KEYS.line("texture_upload_record_keys_captured", seconds);
    STALE_UPLOAD.line("replacement_texture_records_rejected", seconds);
    PIPELINE_PANICS.line("pipeline_panics_finished", seconds);
    READBACK_PENDING.line("explicit_texture_readback_ranges_retained", seconds);
    FENCE_HOLDS.line("queued_fence_references_retained", seconds);
    STALE_RELEASE.line("descriptor_stale_releases_blocked", seconds);
}

/// From Vice-Tay 3fe48113d (cwWwWwW), with an off path for comparison.
fn identity_matches(heap: u64, allocated: u64) -> bool { heap == allocated }

pub(crate) fn release_matches(enabled: bool, heap: u64, allocated: u64) -> bool {
    !enabled || identity_matches(heap, allocated)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reused_heap_addresses_cannot_release_another_heaps_slots() {
        assert!(release_matches(false, 2, 1));
        assert!(!release_matches(true, 2, 1));
        assert!(release_matches(true, 2, 2));
    }
}
