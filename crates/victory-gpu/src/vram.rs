//! Per-second effects of the opt-in memory ports, sampled by host::sweep.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) static COPY_LEVELS: AtomicU64 = AtomicU64::new(0);
pub(crate) static COPY_MISSING: AtomicU64 = AtomicU64::new(0);
pub(crate) static COPY_SHORT_SKIPPED: AtomicU64 = AtomicU64::new(0);

pub(crate) static RETRIES_PRESERVED: AtomicU64 = AtomicU64::new(0);

pub(crate) static POOL_SPARE_BYTES_AVOIDED: AtomicU64 = AtomicU64::new(0);

pub(crate) static PLACED_KEYED: AtomicU64 = AtomicU64::new(0);
pub(crate) static SHAPES_ADDED: AtomicU64 = AtomicU64::new(0);
pub(crate) static OWNERLESS_FREED: AtomicU64 = AtomicU64::new(0);

/// The three idle-cache ports share one opt-in policy. No cache contents
/// become invalid when it changes; a later use recreates released copies.
pub(crate) fn idle_memory() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::IDLE_MEMORY_PRESSURE.on(*ON.get_or_init(|| {
        std::env::var_os("VICTORY_IDLE_MEMORY_PRESSURE").is_some_and(|v| v == "1")
    }))
}

static PRESSURED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

// From Vice-Tay 00a21ef45's residency pressure signal (kripotker): enter
// at <=3 GiB physical or <=4 GiB commit; leave at >=5 / >=6 GiB.
fn next_pressure(was: bool, physical: u64, commit: u64) -> bool {
    const GIB: u64 = 1 << 30;
    if was { physical < 5 * GIB || commit < 6 * GIB }
    else { physical <= 3 * GIB || commit <= 4 * GIB }
}

pub(crate) fn refresh_pressure() {
    if !idle_memory() { return; }
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: a correctly sized output structure.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut status) } != 0 {
        PRESSURED.store(next_pressure(PRESSURED.load(Relaxed), status.ullAvailPhys, status.ullAvailPageFile), Relaxed);
    }
}

pub(crate) fn pressured() -> bool { PRESSURED.load(Relaxed) }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn pressure_requires_both_headrooms_to_recover() {
        const GIB: u64 = 1 << 30;
        assert!(next_pressure(false, 12 * GIB, 4 * GIB));
        assert!(next_pressure(false, 3 * GIB, 16 * GIB));
        assert!(next_pressure(true, 4 * GIB, 7 * GIB));
        assert!(next_pressure(true, 6 * GIB, 5 * GIB));
        assert!(!next_pressure(true, 5 * GIB, 6 * GIB));
        assert!(!next_pressure(false, 4 * GIB, 5 * GIB));
    }
}

pub(crate) static PRESSURE_SWEEPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static IDLE_TEXTURES_FREED: AtomicU64 = AtomicU64::new(0);
pub(crate) static IDLE_TEXTURE_BYTES_FREED: AtomicU64 = AtomicU64::new(0);
pub(crate) static SNAPSHOT_BYTES_FREED: AtomicU64 = AtomicU64::new(0);
pub(crate) static SWEEP_RESTARTS: AtomicU64 = AtomicU64::new(0);

pub(crate) static UNMAP_NOTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_SWEEPS: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_ALL: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_EXAMINED: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_FREED: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_BYTES: AtomicU64 = AtomicU64::new(0);
pub(crate) static UNMAP_US: AtomicU64 = AtomicU64::new(0);

pub(crate) fn report() {
    let values = [
        ("unmap_notes", &UNMAP_NOTES),
        ("unmap_sweeps", &UNMAP_SWEEPS),
        ("unmap_all", &UNMAP_ALL),
        ("unmap_examined", &UNMAP_EXAMINED),
        ("unmap_freed", &UNMAP_FREED),
        ("unmap_bytes", &UNMAP_BYTES),
        ("unmap_us", &UNMAP_US),

        ("pressure_sweeps", &PRESSURE_SWEEPS),
        ("idle_textures_freed", &IDLE_TEXTURES_FREED),
        ("idle_texture_bytes_freed", &IDLE_TEXTURE_BYTES_FREED),
        ("snapshot_bytes_freed", &SNAPSHOT_BYTES_FREED),
        ("sweep_restarts", &SWEEP_RESTARTS),

        ("placed_keys_normalized", &PLACED_KEYED),
        ("placed_shapes_added", &SHAPES_ADDED),
        ("ownerless_views_freed", &OWNERLESS_FREED),
        ("pool_spare_limit_bytes_avoided", &POOL_SPARE_BYTES_AVOIDED),
        ("retries_preserved", &RETRIES_PRESERVED),
        ("copy_levels", &COPY_LEVELS),
        ("copy_missing", &COPY_MISSING),
        ("copy_short_skipped", &COPY_SHORT_SKIPPED),
    ];
    let counts: Vec<_> = values.into_iter().filter_map(|(name, count)| {
        let n = count.swap(0, Relaxed);
        (n != 0).then(|| format!("{name}={n}"))
    }).collect();
    if !counts.is_empty() {
        tracing::info!("vram ports since last second: {}", counts.join(" "));
    }
}
