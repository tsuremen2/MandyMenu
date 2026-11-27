//! Provenance and the conservative fallback for private GPU-visible memory.
use std::{collections::BTreeMap, sync::Mutex};
use windows_sys::Win32::System::Memory::{
    MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, PAGE_READWRITE, VirtualQuery,
};

#[derive(Clone, Copy)]
struct Allocation {
    end: usize,
    source: &'static str,
    flags: u32,
}
static ALLOCATIONS: Mutex<BTreeMap<usize, Allocation>> = Mutex::new(BTreeMap::new());
static SAID: Mutex<BTreeMap<usize, ()>> = Mutex::new(BTreeMap::new());
static PRIVATE: Mutex<BTreeMap<usize, usize>> = Mutex::new(BTreeMap::new());
static ANY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called by HLE allocation paths, including with the switch off, so a
/// NOT_WATCHED diagnostic can identify the path without a stack guess.
pub fn title_allocation_source(at: usize, len: usize, source: &'static str, flags: u32) {
    if at != 0 && len != 0 {
        if flags & 0x20_0000 != 0 {
            crate::copyfix::add(crate::copyfix::Count::Reserved, len);
        }
        ALLOCATIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                at,
                Allocation {
                    end: at.saturating_add(len),
                    source,
                    flags,
                },
            );
    }
}

fn query(at: usize) -> Option<MEMORY_BASIC_INFORMATION> {
    // SAFETY: plain output structure and a valid output pointer.
    let mut info = unsafe { std::mem::zeroed() };
    (unsafe {
        VirtualQuery(
            at as *const _,
            &mut info,
            size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    } != 0)
        .then_some(info)
}

/// GPU-owned heaps bypass the HLE allocator. Give large ones a dedicated
/// write-watched reservation too; the owner keeps `base` for VirtualFree.
pub(crate) fn reserve(size: usize, alignment: usize) -> Option<(usize, usize)> {
    let _mapping = crate::watch::title_memory_guard_change();
    use windows_sys::Win32::System::Memory::{MEM_RESERVE, VirtualAlloc};
    let page = crate::watch::PAGE;
    let bytes = size
        .checked_add(alignment.checked_sub(1)?)?
        .checked_add(page - 1)?
        & !(page - 1);
    // SAFETY: a fresh committed reservation, initially zeroed by Windows.
    let base = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            bytes,
            MEM_RESERVE | MEM_COMMIT | 0x20_0000,
            PAGE_READWRITE,
        )
    } as usize;
    if base == 0 {
        return None;
    }
    let user = base.next_multiple_of(alignment);
    crate::watch::title_memory_allocated(base, bytes);
    title_allocation_source(
        base,
        bytes,
        "GPU resource::Memory::new/private reservation",
        0x20_0000,
    );
    Some((base, user))
}

/// Log once per allocation, then admit only a dedicated private allocation
/// whose entire extent is this copy (rounded to the OS page). Never make
/// arbitrary heap suballocations read-only: our own locks may share them.
pub(crate) fn diagnose_and_admit(start: usize, len: usize) -> bool {
    admit(start, len, crate::copyfix::watch_unwatched())
}

fn admit(start: usize, len: usize, enabled: bool) -> bool {
    let Some(info) = query(start) else {
        return false;
    };
    let base = info.AllocationBase as usize;
    let source = ALLOCATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .range(..=start)
        .next_back()
        .and_then(|(_, a)| (start < a.end).then_some(*a));
    if SAID
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(base, ())
        .is_none()
    {
        tracing::info!(
            "NOT_WATCHED allocation: copy {start:#x}+{len:#x}, AllocationBase={base:#x}, RegionSize={:#x}, Type={:#x}, State={:#x}, Protect={:#x}, AllocationProtect={:#x}, source={}, allocation_flags={:#x}",
            info.RegionSize,
            info.Type,
            info.State,
            info.Protect,
            info.AllocationProtect,
            source.map_or(
                "unobserved host allocation (plain Win32/heap/native caller)",
                |a| a.source
            ),
            source.map_or(0, |a| a.flags)
        );
    }
    if !enabled || source.is_some_and(|a| a.source.ends_with("/host heap")) {
        return false;
    }
    let Some(end) = start
        .checked_add(len)
        .and_then(|e| e.checked_add(4095))
        .map(|e| e & !4095)
    else {
        return false;
    };
    if start != base
        || start % crate::watch::PAGE != 0
        || len < crate::watch::PAGE
        || info.Type != MEM_PRIVATE
        || info.State != MEM_COMMIT
        || info.Protect != PAGE_READWRITE
        || info.AllocationProtect != PAGE_READWRITE
        || info.BaseAddress as usize + info.RegionSize != end
        || query(end).is_some_and(|next| next.AllocationBase as usize == base)
    {
        return false;
    }
    // The last partial 64 KiB block is admitted but protect_here leaves it
    // dirty if it cannot protect a whole block. It is never called clean.
    PRIVATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(start, end.div_ceil(crate::watch::PAGE) * crate::watch::PAGE);
    ANY.store(true, std::sync::atomic::Ordering::Release);
    tracing::info!(
        "VICTORY_WATCH_UNWATCHED: guarding dedicated private allocation {start:#x}+{len:#x}"
    );
    true
}

pub(crate) fn contains(start: usize, end: usize) -> bool {
    ANY.load(std::sync::atomic::Ordering::Acquire)
        && PRIVATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .range(..=start)
            .next_back()
            .is_some_and(|(_, &to)| end <= to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Memory::{MEM_RELEASE, MEM_RESERVE, VirtualAlloc, VirtualFree};

    #[test]
    fn gpu_owned_reservations_watch_rounded_ranges_and_preserve_alignment() {
        use windows_sys::Win32::System::Memory::GetWriteWatch;
        for align in [16, crate::watch::PAGE, 2 << 20] {
            let size = crate::watch::PAGE + 37;
            let (base, user) = reserve(size, align).unwrap();
            assert_eq!(user % align, 0);
            let first = user / crate::watch::PAGE * crate::watch::PAGE;
            let end = (user + size).div_ceil(crate::watch::PAGE) * crate::watch::PAGE;
            let mut pages = [std::ptr::null_mut(); 32];
            let mut n = pages.len();
            let mut granularity = 0;
            // SAFETY: our fresh zeroed reservation and valid output array.
            unsafe {
                assert_eq!((user as *const u8).read(), 0);
                assert_eq!(
                    GetWriteWatch(
                        1,
                        first as *const _,
                        end - first,
                        pages.as_mut_ptr(),
                        &mut n,
                        &mut granularity
                    ),
                    0
                );
                ((user + size - 1) as *mut u8).write_volatile(1);
                n = pages.len();
                assert_eq!(
                    GetWriteWatch(
                        1,
                        first as *const _,
                        end - first,
                        pages.as_mut_ptr(),
                        &mut n,
                        &mut granularity
                    ),
                    0
                );
            }
            assert_eq!(n, 1);
            assert_eq!(pages[0] as usize, (user + size - 1) & !4095);
            crate::watch::title_memory_freed(base, 0);
            // SAFETY: the reservation owned by this test.
            assert_ne!(unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) }, 0);
        }
    }

    #[test]
    fn dedicated_private_memory_tracks_writes_and_forgets_on_free() {
        let len = 3 * crate::watch::PAGE;
        // SAFETY: fresh dedicated test allocation.
        let p = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                len,
                MEM_RESERVE | MEM_COMMIT,
                PAGE_READWRITE,
            )
        } as usize;
        assert_ne!(p, 0);
        assert!(
            !admit(p, len - 4096, true),
            "a suballocation must not guard its neighbours"
        );
        assert!(!admit(p, len, false));
        assert!(admit(p, len, true));
        let (first, _) = crate::watch::writes(p, p + len, true).unwrap();
        let (_, clean) = crate::watch::writes(p, p + len, true).unwrap();
        assert!(clean.iter().all(|&(_, w)| w <= first));
        // SAFETY: our committed memory; exercises the write-fault handler.
        unsafe {
            ((p + crate::watch::PAGE + 9) as *mut u8).write_volatile(7);
        }
        let (_, dirty) = crate::watch::writes(p, p + len, true).unwrap();
        let changed: Vec<_> = dirty
            .into_iter()
            .filter(|&(_, w)| w > first)
            .map(|(p, _)| p)
            .collect();
        assert_eq!(changed, [p / crate::watch::PAGE + 1]);
        crate::watch::title_memory_freed(p, len);
        assert!(!contains(p, p + len));
        // SAFETY: our allocation, guards released above.
        assert_ne!(unsafe { VirtualFree(p as *mut _, 0, MEM_RELEASE) }, 0);
    }
}

pub(crate) fn forget(start: usize, len: usize) {
    let end = start.saturating_add(len);
    PRIVATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&a, b| *b <= start || end <= a);
    ALLOCATIONS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&a, b| b.end <= start || end <= a);
    SAID.lock()
        .unwrap_or_else(|e| e.into_inner())
        .retain(|&a, _| a < start || end <= a);
}
