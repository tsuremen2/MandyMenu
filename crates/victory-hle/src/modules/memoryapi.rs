//! The memory functions the title shares with PC that change memory
//! (`VirtualFree`, `VirtualProtect`, unmapping views): the host's, after the
//! GPU side lets go of title memory it holds in place there
//! (`victory_gpu::title_memory_change`). A GPU heap opened over memory
//! makes each of them fail on the host (`ERROR_INVALID_PARAMETER`) while it
//! lives; on the console the GPU reads title memory in place and these
//! always work. Plain VirtualAlloc reservations can acquire write-watch
//! under VICTORY_WATCH_UNWATCHED. Other functions are the host's directly.
//!
//! Cost while the GPU side holds nothing in place: one atomic load a call.
//!
//! Ported from Marvisak/VIctory#2921 (0xkn0wh3r3). Here `xmem` serves the
//! title's `VirtualFree` already (`title_virtual_free`, which tells the GPU
//! side what is freed): it goes through [`change`] there, and this module
//! serves the other six. Each says why it changes the memory
//! (`victory_gpu::TitleChange`, for the in-place churn line).

// Named as the imports; the title passes the pointers to the host as is.
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Memory::{
    self as mem, MEM_RELEASE, MEMORY_BASIC_INFORMATION, MEMORY_MAPPED_VIEW_ADDRESS,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessId};
use windows_sys::core::BOOL;

use victory_gpu::TitleChange;

use crate::{HleModule, hle_export};

/// The bytes from `at` to the end of the allocation holding it (0 if it is
/// not allocated).
fn rest_of_allocation(at: usize) -> usize {
    let mut info: MEMORY_BASIC_INFORMATION = unsafe_zeroed();
    let size = size_of::<MEMORY_BASIC_INFORMATION>();
    // SAFETY: a valid out pointer of `size` bytes.
    if unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size) } == 0
        || info.State == mem::MEM_FREE
    {
        return 0;
    }
    let base = info.AllocationBase;
    let mut end = info.BaseAddress as usize + info.RegionSize;
    loop {
        // SAFETY: as above.
        let n = unsafe { mem::VirtualQuery(end as *const c_void, &mut info, size) };
        if n == 0 || info.AllocationBase != base || info.State == mem::MEM_FREE {
            break;
        }
        end = info.BaseAddress as usize + info.RegionSize;
    }
    end - at
}

fn unsafe_zeroed() -> MEMORY_BASIC_INFORMATION {
    // SAFETY: plain data; zero is a valid value.
    unsafe { std::mem::zeroed() }
}

/// Whether `process` is this one (the pseudo handle or a handle to it).
fn this_process(process: HANDLE) -> bool {
    // SAFETY: plain process queries; an invalid handle gives 0.
    unsafe { process == GetCurrentProcess() || GetProcessId(process) == GetCurrentProcessId() }
}

/// Changes title memory at `[at, at + len)` with `change` (a host call,
/// nonzero when it worked) after the GPU side lets go of what it holds in
/// place there (`victory_gpu::title_memory_change`); `len` 0 means to the
/// end of the allocation (`VirtualFree`'s whole release or decommit, a
/// view's unmapping).
pub(crate) fn change(why: TitleChange, at: *const c_void, len: usize, change: impl FnMut() -> BOOL) -> BOOL {
    // Flush even without in-place heaps; hold through a syscall that may fail.
    let _lazy = victory_gpu::title_memory_access(at as usize, len);
    let _mapping = victory_gpu::title_memory_guard_change();
    let mut change = change;
    if _mapping.transactional() && !at.is_null() {
        // Return our write protection before the title establishes its own
        // protection (or unmaps/frees). A later fault must not undo that choice.
        victory_gpu::title_memory_freed(at as usize, len);
    }
    if !victory_gpu::title_memory_held() || at.is_null() {
        return change();
    }
    let at = at as usize;
    let len = if len == 0 {
        rest_of_allocation(at)
    } else {
        len
    };
    victory_gpu::title_memory_change_for(why, at, len, change)
}

/// The bytes `VirtualFree` changes: a release is of the whole allocation,
/// whatever the size.
pub(crate) fn freed(size: usize, kind: u32) -> usize {
    if kind & MEM_RELEASE != 0 { 0 } else { size }
}

/// Plain title reservations previously forwarded directly to Windows.
/// MEM_WRITE_WATCH is legal only when reserving, not on a later commit.
pub extern "system" fn VirtualAlloc(at: *const c_void, size: usize, kind: u32, protect: u32) -> *mut c_void {
    allocate(at, size, kind, protect, victory_gpu::watch_unwatched())
}

pub(super) fn allocate(at: *const c_void, size: usize, kind: u32, protect: u32, watch: bool) -> *mut c_void {
    let _mapping = victory_gpu::title_memory_guard_change();
    const WRITE_WATCH: u32 = 0x20_0000;
    const PHYSICAL: u32 = 0x40_0000; // MEM_PHYSICAL is absent from windows-sys.
    let watched = watch
        && (kind & mem::MEM_RESERVE != 0 || at.is_null() && kind & mem::MEM_COMMIT != 0)
        && kind & (mem::MEM_LARGE_PAGES | PHYSICAL | mem::MEM_RESERVE_PLACEHOLDER) == 0;
    let flags = if watched { kind | mem::MEM_RESERVE | WRITE_WATCH } else { kind };
    // GPU askings round out to 64 KiB. Keep their last page inside this
    // reservation even for the title's non-page-sized buffers.
    let mut allocated = if watched {
        size.checked_add(65535).map_or(size, |n| n & !65535)
    } else { size };
    // SAFETY: the title's arguments, with the optional reservation flag.
    let mut result = unsafe { mem::VirtualAlloc(at, allocated, flags, protect) };
    let mut actual = flags;
    if result.is_null() && flags != kind {
        // Preserve the title's allocation contract if write-watch is refused.
        result = unsafe { mem::VirtualAlloc(at, size, kind, protect) };
        actual = kind;
        allocated = size;
    }
    if !result.is_null() {
        victory_gpu::title_memory_allocated(result as usize, allocated);
        if kind & mem::MEM_RESERVE != 0 || at.is_null() {
            victory_gpu::title_allocation_source(result as usize, allocated, "VirtualAlloc/HLE", actual);
        }
    }
    result
}

pub extern "system" fn VirtualFreeEx(
    process: HANDLE,
    at: *mut c_void,
    size: usize,
    kind: u32,
) -> BOOL {
    // SAFETY: the title's arguments.
    let free = || unsafe { mem::VirtualFreeEx(process, at, size, kind) };
    if this_process(process) {
        let _mapping = victory_gpu::title_memory_guard_change();
        victory_gpu::title_memory_freed(at as usize, freed(size, kind));
        change(TitleChange::Free, at, freed(size, kind), free)
    } else {
        free()
    }
}

pub extern "system" fn VirtualProtect(
    at: *const c_void,
    size: usize,
    protect: u32,
    old: *mut u32,
) -> BOOL {
    // SAFETY: the title's arguments.
    let set = || unsafe { mem::VirtualProtect(at, size, protect, old) };
    if size != 0 {
        change(TitleChange::Protect, at, size, set)
    } else {
        set()
    }
}

pub extern "system" fn VirtualProtectEx(
    process: HANDLE,
    at: *const c_void,
    size: usize,
    protect: u32,
    old: *mut u32,
) -> BOOL {
    // SAFETY: the title's arguments.
    let set = || unsafe { mem::VirtualProtectEx(process, at, size, protect, old) };
    if this_process(process) && size != 0 {
        change(TitleChange::Protect, at, size, set)
    } else {
        set()
    }
}

pub extern "system" fn UnmapViewOfFile(at: MEMORY_MAPPED_VIEW_ADDRESS) -> BOOL {
    // SAFETY: the title's argument.
    change(TitleChange::Unmap, at.Value, 0, || unsafe { mem::UnmapViewOfFile(at) })
}

pub extern "system" fn UnmapViewOfFileEx(at: MEMORY_MAPPED_VIEW_ADDRESS, flags: u32) -> BOOL {
    // SAFETY: the title's arguments.
    change(TitleChange::Unmap, at.Value, 0, || unsafe { mem::UnmapViewOfFileEx(at, flags) })
}

pub extern "system" fn UnmapViewOfFile2(
    process: HANDLE,
    at: MEMORY_MAPPED_VIEW_ADDRESS,
    flags: u32,
) -> BOOL {
    // SAFETY: the title's arguments.
    let unmap = || unsafe { mem::UnmapViewOfFile2(process, at, flags) };
    if this_process(process) {
        change(TitleChange::Unmap, at.Value, 0, unmap)
    } else {
        unmap()
    }
}

pub(crate) fn module() -> HleModule {
    victory_gpu::configure_copyfix();
    HleModule {
        name: "memoryapi",
        dlls: &["api-ms-win-core-memory-*", "kernel32.dll", "kernelbase.dll"],
        // (`VirtualFree` is `xmem`'s.)
        exports: vec![
            hle_export!(VirtualAlloc),
            hle_export!(VirtualFreeEx),
            hle_export!(VirtualProtect),
            hle_export!(VirtualProtectEx),
            hle_export!(UnmapViewOfFile),
            hle_export!(UnmapViewOfFileEx),
            hle_export!(UnmapViewOfFile2),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_reservations_can_watch_later_commits() {
        for reserve_only in [false, true] {
            let kind = mem::MEM_RESERVE | if reserve_only { 0 } else { mem::MEM_COMMIT };
            let at = allocate(std::ptr::null(), 2 * 65536 + 37, kind, mem::PAGE_READWRITE, true);
            assert!(!at.is_null());
            if reserve_only {
                assert_eq!(allocate(at, 3 * 65536, mem::MEM_COMMIT, mem::PAGE_READWRITE, true), at);
            }
            let mut pages = [std::ptr::null_mut(); 48];
            let mut n = pages.len();
            let mut granularity = 0;
            // SAFETY: our allocation and correctly sized output buffer.
            unsafe {
                assert_eq!(mem::GetWriteWatch(1, at, 3 * 65536, pages.as_mut_ptr(), &mut n, &mut granularity), 0);
                at.cast::<u8>().add(65536 + 9).write_volatile(7);
                n = pages.len();
                assert_eq!(mem::GetWriteWatch(1, at, 3 * 65536, pages.as_mut_ptr(), &mut n, &mut granularity), 0);
                assert_eq!(n, 1);
                assert_eq!(pages[0] as usize, at as usize + 65536);
                assert_eq!(super::super::xmem::title_virtual_free(at, 0, mem::MEM_RELEASE), 1);
            }
        }
    }

    #[test]
    fn the_rest_of_an_allocation_spans_its_regions() {
        const PAGE: usize = 4096;
        // SAFETY: plain allocation; the middle page gets other protection,
        // so the allocation is three regions.
        let at = unsafe {
            let at = mem::VirtualAlloc(
                std::ptr::null(),
                3 * PAGE,
                mem::MEM_RESERVE | mem::MEM_COMMIT,
                mem::PAGE_READWRITE,
            ) as usize;
            assert_ne!(at, 0);
            let mut old = 0;
            assert_ne!(
                mem::VirtualProtect(
                    (at + PAGE) as *const c_void,
                    PAGE,
                    mem::PAGE_READONLY,
                    &mut old
                ),
                0
            );
            at
        };
        assert_eq!(rest_of_allocation(at), 3 * PAGE);
        assert_eq!(rest_of_allocation(at + PAGE + 16), 2 * PAGE - 16);
        // The wrappers do what the host's functions do.
        let mut old = 0;
        assert_ne!(
            VirtualProtect(
                (at + PAGE) as *const c_void,
                PAGE,
                mem::PAGE_READWRITE,
                &mut old
            ),
            0
        );
        assert_eq!(old, mem::PAGE_READONLY);
        assert_ne!(super::super::xmem::title_virtual_free(at as *mut c_void, 0, MEM_RELEASE), 0);
        assert_eq!(rest_of_allocation(at), 0, "freed");
    }

    #[test]
    fn the_title_s_memory_functions_are_served_here_and_the_rest_by_the_host() {
        let r = crate::HleResolver::default();
        let name = |n: &str| victory_pe::ImportSymbol::Name {
            hint: 0,
            name: n.into(),
        };
        for dll in [
            "api-ms-win-core-memory-l1-1-0.dll",
            "kernel32.dll",
            "kernelbase.dll",
        ] {
            assert_eq!(
                r.classify(dll, &name("VirtualFree")),
                Some(victory_loader::Provenance::Hle)
            );
        }
        assert_eq!(
            r.classify("api-ms-win-core-memory-l1-1-0.dll", &name("VirtualAlloc")),
            Some(victory_loader::Provenance::Hle)
        );
    }
}
