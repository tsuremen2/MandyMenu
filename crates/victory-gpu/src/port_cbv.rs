//! from avatarmanz 3920dc26b (renderer port 5), adapted for copied buffers.
//! `VICTORY_PORT_CBV=1` changes translation: tables use raw twins, known
//! root CBVs use raw SRVs. Portable heaps use primary raw CB slots (no
//! doubled heap, no reduced title capacity). Both switches are startup-only
//! and default OFF.
//! Normal host/card copies are refreshed through Shadow::refresh and kept
//! by the list. No per-CBV scratch fill is needed on that path.
//! `VICTORY_PORT_CBV_PLACE=1` additionally permits port 1 in-place sources,
//! only with `VICTORY_PORT_CONSTANTS=1`. Existing in-place allocation policy
//! is unchanged. Unsupported sources keep the old scratch-copy path.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(crate) fn on() -> bool {
    victory_shader::emit::constants_raw()
}

pub(crate) fn in_place_on() -> bool {
    static PLACE: OnceLock<bool> = OnceLock::new();
    on() && crate::port::on()
        && *PLACE
            .get_or_init(|| std::env::var("VICTORY_PORT_CBV_PLACE").is_ok_and(|v| v.trim() == "1"))
}

pub(crate) fn source_allowed(in_place: bool) -> bool {
    !in_place || in_place_on()
}

/// A shader's known root CBV, converted by Lower::constants_raw. Ambiguous
/// roots retain the old CBV translation, so the host need not guess a size.
pub(crate) fn root(used: &[victory_shader::UsedResource], slot: u8) -> bool {
    on() && used.iter().any(|u| {
        u.slot == slot
            && u.root == victory_shader::RootType::Descriptor
            && u.kind == victory_shader::ResourceType::Cbv
    })
}

// Recording/binding events since the last Meter line: avoided fills, raw CB
// bindings, scratch/legacy fallbacks, in-place views, bytes not filled, twins.
static STATS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn avoided(size: u64, placed: bool) {
    STATS[0].fetch_add(1, Relaxed);
    STATS[3].fetch_add(u64::from(placed), Relaxed);
    STATS[4].fetch_add(size, Relaxed);
}

pub(crate) fn bound(count: u64) {
    STATS[1].fetch_add(count, Relaxed);
}
pub(crate) fn fallback() {
    STATS[2].fetch_add(1, Relaxed);
}
pub(crate) fn twinned() {
    STATS[5].fetch_add(1, Relaxed);
}

pub(crate) fn raw_ok(gpu: u64) -> bool {
    gpu.is_multiple_of(16)
}

/// Valid bounded raw/CBV ranges, without narrowing a possibly >4-GiB room
/// before clamping it. The raw view covers the console CB's actual bytes.
pub(crate) fn ranges(base: u64, width: u64, gpu: u64, size: u32) -> Option<(u64, u32, u32)> {
    let offset = gpu.checked_sub(base).filter(|&o| o < width && raw_ok(o))?;
    let room = width - offset;
    let bytes = u64::from(size.min(64 << 10)).min(room) & !3;
    if bytes == 0 {
        return None;
    }
    let cbv = if gpu.is_multiple_of(256) {
        u64::from(size.min(64 << 10).next_multiple_of(256)).min(room & !255) as u32
    } else {
        0
    };
    Some((offset, bytes as u32, cbv))
}

pub(crate) fn log(frames: f64) {
    if !on() {
        return;
    }
    let s = STATS
        .each_ref()
        .map(|s| s.swap(0, Relaxed) as f64 / frames.max(1.0));
    tracing::info!(
        "renderer port 5 (VICTORY_PORT_CBV=1) per frame: CB fills avoided {:.0}, raw-byte CB reads bound {:.0}, fallback count {:.0}; \
         {:.1} KB not filled, {:.0} in-place views (VICTORY_PORT_CBV_PLACE={}), {:.0} title raw CB views; recording/binding events",
        s[0],
        s[1],
        s[2],
        s[4] / 1024.0,
        s[3],
        u8::from(in_place_on()),
        s[5]
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_views_need_sixteen_bytes_and_stay_inside_the_buffer() {
        assert_eq!(ranges(0x1000, 512, 0x1010, 64), Some((16, 64, 0)));
        assert_eq!(ranges(0x1000, 512, 0x1100, 64), Some((256, 64, 256)));
        assert_eq!(ranges(0x1000, 512, 0x11f0, 64), Some((496, 16, 0)));
        for gpu in [0xff0, 0x1004, 0x1008, 0x1200] {
            assert_eq!(ranges(0x1000, 512, gpu, 64), None);
        }
        assert_eq!(ranges(0x1000, 512, 0x1000, 0), None);
    }
    #[test]
    fn huge_buffers_do_not_wrap_the_cbv_size() {
        assert_eq!(ranges(0, 1 << 34, 0, u32::MAX), Some((0, 65536, 65536)));
        assert_eq!(ranges(0, 257, 0, 1024), Some((0, 256, 256)));
    }
}
