//! Title memory as the card's own memory: a host heap opened on memory
//! the title already has, and a buffer placed in it, so that shaders read
//! and write the title's bytes themselves and no host copy stands between
//! (the console's one memory). This file holds the two openings Direct3D
//! has, a probe that says what this PC's driver makes of them
//! (`VICTORY_INPLACE_PROBE`), and a census of which title memory could be
//! opened.
//!
//! What the Direct3D runtime and the kernel answer, measured on this PC
//! with the software adapter (the rules are theirs, not the adapter's;
//! what the card's driver adds is what the probe is for):
//!
//! - `OpenExistingHeapFromAddress` takes the base address of a whole
//!   `VirtualAlloc` allocation and nothing inside it; every page must be
//!   committed and have one protection. Opening locks every page into the
//!   PC's memory at once (256 MiB never touched: 70 ms and 256 MB of
//!   working set).
//! - `OpenExistingHeapFromAddress1` (`ID3D12Device13`) takes any committed
//!   part of an allocation, with the same rule for its pages; parts may
//!   overlap, and the whole may be opened beside them. It also takes a
//!   committed view of a section.
//! - `OpenExistingHeapFromFileMapping` takes a section made with
//!   `SEC_COMMIT` and refuses one made with `SEC_RESERVE` (how `xmem`
//!   makes the title's page pool today). The heap is the section, not a
//!   view of it: views may be unmapped, mapped elsewhere or made
//!   read-only, and the section's handle closed, with the heap alive.
//!   Opening it locks nothing (256 MiB: 0.2 ms, no working set).
//! - The heap is a custom heap in the PC's memory (write-back pages, pool
//!   L0), shared and cross-adapter shared, 64 KiB aligned. A buffer in it
//!   must have `ALLOW_CROSS_ADAPTER`; unordered access beside it is taken.
//!   A texture must be row-major with one level. Tile mappings into such
//!   a heap are refused and REMOVE THE DEVICE: never call them.
//! - While a heap opened from an address stands, the title cannot
//!   decommit, release or protect the pages in it (`VirtualFree` and
//!   `VirtualProtect` fail with error 87), nor unmap a view in it. Pages
//!   outside the opened part are free to change.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};

use windows::Win32::Foundation::HANDLE;
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, s};
use windows_sys::Win32::System::Memory as mem;

/// The unit heaps and placed buffers are cut on, and the console's page.
const K64: usize = 64 << 10;
/// The host's write watching (not in windows-sys' memory module).
const MEM_WRITE_WATCH: u32 = 0x20_0000;

/// `VICTORY_INPLACE_PROBE`: 0 (unset) nothing; 1 the probe on memory of
/// its own at the first sweep, and the census 30 and 150 seconds later;
/// 2 also opens one part of the title's own memory for a moment at the
/// first census.
///
/// How to run it (the shared-memory design's P0, on the card that plays):
///
/// - In the game: `VICTORY_INPLACE_PROBE=1` (any build; `=2` adds one
///   part of the title's own memory). The lines start with `in place
///   probe:` at the first sweep (a second or so after the first frame) and
///   `in place census` 30 s and 150 s later. `VICTORY_INPLACE_PROBE_MB`
///   (64) sizes the cost measurement. Read: what `Address1` accepts on
///   private memory, on a view of a committed section and on our own view
///   of a reserved section with committed pages (what `VICTORY_STRETCH`
///   opens), the cost per 64 KiB open, and the error each of
///   `VirtualProtect`, `VirtualFree` and `UnmapViewOfFile` gives while a
///   heap stands (87 is `ERROR_INVALID_PARAMETER`).
/// - Without the game, on the card, for a second (only when nothing else
///   uses the card): `cargo test -p victory-gpu --lib -- --ignored
///   inplace::tests::card_probe --nocapture`. The same lines, on the first
///   hardware adapter; nothing of a title is touched. The software adapter
///   runs the same probe in the ordinary tests
///   (`warp_probe_opens_title_like_memory_and_the_gpu_sees_its_bytes`).
///   Both need `ID3D12Device13`, which Windows 10's inbox runtime lacks
///   (the test binary does not opt into the Agility SDK as `victory` does):
///   there they say so and stop, and the game run is the probe.
pub(crate) fn probe_level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_INPLACE_PROBE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// `VICTORY_INPLACE`: 0 (unset) off. 1: a window of title memory outside
/// buffers that lies in private memory committed whole is not copied: a
/// part of the title's allocation is opened as a host heap and the window
/// is a buffer placed over it ([`place_for`]). 2: title buffers too,
/// except the big ones in the card's memory.
///
/// What stage 1 covers is private memory (`XMemVirtualAlloc`'s). View
/// memory (the page pool) is turned down here: its section is made
/// reserved, which the host refuses, and what a view shows changes when
/// the title maps pages.
///
/// What it assumes, for 2: nothing reads title memory that a submission
/// not yet run writes through such a buffer. With every submission waited
/// for (the default) that holds. With `VICTORY_LATE_WAIT` / `VICTORY_RELAY`
/// the ranges such buffers' shaders write are flight writes (`crate::host`'s
/// `Sent::placed`, next 594fc06d): what reads them on the CPU (a buffer
/// copy, a fill, a texture, another copy's refresh, a value wait) waits for
/// the flight's landing, and what we write over memory a flight reads or
/// writes in place waits too (`placed_blocked_by`); a later flight that
/// reads them in place runs behind the writer on the queue.
///
/// While a window is in place the title cannot decommit, free or protect
/// its pages (the call fails with error 87; the probe shows it): the
/// title's `VirtualFree`, `VirtualProtect` and unmapping, and the runtime's
/// unmapping, let it go first (`crate::pinned`, Marvisak/VIctory#2921). A
/// list or slot that still holds it keeps its pages locked until it lets
/// go: the call is tried again for 100 ms, and then fails (counted on the
/// churn line).
pub(crate) fn level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| std::env::var("VICTORY_INPLACE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(0))
}

/// `VICTORY_IN_PLACE` (Marvisak/VIctory#2112, desplmfao; off when unset):
/// `1` puts windows outside buffers and title buffers in place, `verify`
/// does too and mirrors them as before, to compare at landing
/// ([`verify`]).
///
/// What #2112 is on this fork: the windows and the title buffers (below
/// the card's size, `shadow::cards`) in private memory committed whole,
/// opened by their own 64 KiB pages (`Address1`, base's [`place_part`]; the
/// PR's whole-allocation heaps, their cache and the residency check are for
/// hosts without `Address1`, and its stale-heap check for allocations freed
/// unseen is moot here: a heap on the pages refuses their freeing, which
/// goes through `crate::pinned`); title buffers under
/// `VICTORY_IN_PLACE_MIN_KB` stay copies; lists keep the copies they use
/// (`HostList::keep_placed`); what shaders wrote in place is told to the
/// other copies of the bytes when the list has run ([`landed`]). Beyond
/// the PR: writes in place are flight writes with late wait (`crate::host`,
/// `Sent::placed`), the copies are held in `crate::pinned`, and view memory
/// stays with `VICTORY_STRETCH`.
///
/// `VICTORY_INPLACE` 1 and 2 keep their meaning; with both set, the wider
/// of the two decides.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum InPlace {
    Off,
    On,
    Verify,
}

pub(crate) fn in_place() -> InPlace {
    static MODE: std::sync::OnceLock<InPlace> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_IN_PLACE").as_deref().map(str::trim) {
        Ok("1") => InPlace::On,
        Ok("verify") => InPlace::Verify,
        _ => InPlace::Off,
    })
}

/// Whether `VICTORY_IN_PLACE=verify`: what is put in place (by any of the
/// switches) is also mirrored as before, and compared at landing
/// ([`verify_landed`]).
pub(crate) fn verify() -> bool {
    in_place() == InPlace::Verify
}

/// Since the per-second line, with [`verify`]: ranges read in place and
/// compared with their mirror, their bytes, those that differed, of them
/// explained (the title wrote there after the mirror took it, or shaders'
/// writes landed there since) and not, and ranges not compared because the
/// list itself wrote them in place.
pub(crate) static VERIFIED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// With [`verify`], once lists ran (a flight, or a submission waited for):
/// every range their commands read in place (`reads`, the copy and the
/// range, each once) is compared with the copy's mirror. A difference not
/// explained by a write of the title's since the mirror took it, or by
/// shaders' writes landed there, is a byte the card read in place that a
/// copy would not have given it: said (the first 32, then at powers of
/// two). What the lists wrote in place themselves (`writes`, as (from, to),
/// in order and joined) is left out.
pub(crate) fn verify_landed(reads: &[(std::sync::Arc<crate::shadow::Shadow>, usize, usize)], writes: &[(usize, usize)]) {
    let started = std::time::Instant::now();
    let written = |from: usize, to: usize| {
        let i = writes.partition_point(|w| w.1 <= from);
        writes.get(i).is_some_and(|w| w.0 < to)
    };
    for (shadow, at, len) in reads {
        let (at, len) = (*at, *len);
        if written(at, at.saturating_add(len.max(1))) {
            VERIFIED[5].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        VERIFIED[0].fetch_add(1, Ordering::Relaxed);
        VERIFIED[1].fetch_add(len as u64, Ordering::Relaxed);
        let Some((first, bytes)) = shadow.mirror_differs(at, len) else {
            continue;
        };
        VERIFIED[2].fetch_add(1, Ordering::Relaxed);
        let titles = crate::watch::written_unasked(at, len) == Some(true);
        let landed = crate::watch::landed_lately(at, len, 2);
        if titles || landed {
            VERIFIED[3].fetch_add(1, Ordering::Relaxed);
            continue;
        }
        let n = VERIFIED[4].fetch_add(1, Ordering::Relaxed) + 1;
        if n <= 32 || n.is_power_of_two() {
            let (start, span) = shadow.span();
            tracing::warn!(
                n,
                read = format_args!("{at:#x}+{len:#x}"),
                first = format_args!("{first:#x}"),
                bytes,
                copy = format_args!("{start:#x}+{span:#x}"),
                "in place (verify): the card read bytes in place that its mirror does not hold, and no write explains it"
            );
        }
    }
    LANDING_US[1].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Whether [`in_place`] is on (`1` or `verify`).
pub(crate) fn in_place_on() -> bool {
    in_place() != InPlace::Off
}

/// The smallest title buffer [`in_place`] takes (`VICTORY_IN_PLACE_MIN_KB`,
/// 0 here). #2112 keeps 1 MiB: there a small, often-touched buffer in place
/// cost the card 19-67 ms against 1-6 ms for its copy (sirrus98, RTX 4090,
/// fxceless/victory-fork#772), a copy in the card's memory against the PC's.
/// Here every copy of a buffer that small is in the PC's memory already
/// (`Host::shared_buffer`, pool L0; only those of `shadow::cards`' size go to
/// the card, and they are never put in place), so in place reads the same
/// memory over the same bus. Windows are taken whatever their size.
fn in_place_min() -> u64 {
    static MIN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MIN.get_or_init(|| std::env::var("VICTORY_IN_PLACE_MIN_KB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(0) << 10)
}

/// Whether [`in_place`] puts a window (`window`) or a title buffer of `len`
/// bytes in place.
fn in_place_takes(window: bool, len: u64) -> bool {
    in_place_on() && (window || len >= in_place_min())
}

/// The most title memory in place at once, in bytes
/// (`VICTORY_INPLACE_MB`, 4096): opening locks the pages into the PC's
/// memory, also those the title never touched.
fn most() -> u64 {
    static MOST: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *MOST.get_or_init(|| std::env::var("VICTORY_INPLACE_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()).unwrap_or(4096) << 20)
}

/// In place now: windows and their bytes, title buffers and their bytes;
/// then, since the start: asks turned down because the memory is a view
/// or not private memory committed whole, because the host refused,
/// because of [`most`]; and what was let go because its memory changed.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];

/// A buffer placed over title memory, and its heap.
pub(crate) struct Placed {
    pub(crate) buffer: ID3D12Resource,
    pub(crate) heap: ID3D12Heap,
    /// The host GPU address of the title memory's first byte.
    pub(crate) gpu: u64,
    /// Bytes from the buffer's first byte to the title memory's first.
    pub(crate) bias: u64,
    /// Opened through a view of ours ([`through_another_view`]), not on the
    /// title's own pages.
    pub(crate) through_view: bool,
}

/// Opens the 64 KiB pages that hold title memory `[start, start + len)`
/// as a heap of their own and places one buffer over all of them. `Err`
/// with nothing if the memory is not private memory committed whole
/// (nothing was asked of the host), with the host's error if it refused.
pub(crate) fn place_part(device: &ID3D12Device, start: u64, len: u64) -> Result<Placed, Option<windows::core::Error>> {
    let at = start & !(K64 as u64 - 1);
    let bytes = (start + len.max(1)).next_multiple_of(K64 as u64) - at;
    if !private_whole(at as usize, bytes as usize) {
        return Err(None);
    }
    let heap = open(device, From::Part(at as usize, bytes as usize)).map_err(Some)?;
    let buffer = place(device, &heap, 0, bytes).map_err(Some)?;
    // SAFETY: a live buffer.
    let gpu = unsafe { buffer.GetGPUVirtualAddress() } + (start - at);
    Ok(Placed { buffer, heap, gpu, bias: start - at, through_view: false })
}

/// Title memory `[start, start + len)` in place, for a window outside
/// buffers or a title buffer, if [`level`] asks for it and the memory can
/// be opened; `None` leaves the caller to make a copy, as before.
pub(crate) fn place_for(start: u64, len: u64, window: bool) -> Option<Placed> {
    let started = std::time::Instant::now();
    let placed = place_now(start, len, window)?;
    noted_place(start, len, window, started.elapsed().as_micros() as u64);
    Some(placed)
}

/// [`place_for`], untimed.
fn place_now(start: u64, len: u64, window: bool) -> Option<Placed> {
    // View memory that is one long stretch of its section: through a view
    // of ours (`VICTORY_STRETCH`, whatever `level` says).
    if window && let Some(placed) = through_another_view(start, len) {
        return Some(placed);
    }
    if level() < if window { 1 } else { 2 } && !in_place_takes(window, len) {
        return None;
    }
    // View memory: known from the runtime without asking Windows.
    if cover(start as usize, len as usize) != Cover::None {
        STATS[4].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if STATS[1].load(Ordering::Relaxed) + STATS[3].load(Ordering::Relaxed) + len > most() {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let host = crate::host::host()?;
    match place_part(&host.device, start, len) {
        Ok(placed) => {
            let at = if window { 0 } else { 2 };
            STATS[at].fetch_add(1, Ordering::Relaxed);
            STATS[at + 1].fetch_add(len, Ordering::Relaxed);
            Some(placed)
        }
        Err(None) => {
            STATS[4].fetch_add(1, Ordering::Relaxed);
            None
        }
        Err(Some(e)) => {
            if STATS[5].fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(start = format_args!("{start:#x}"), len, error = %e, "title memory not opened in place: a copy instead");
            }
            None
        }
    }
}

/// After lists ran (a flight, or a submission waited for): their shaders
/// may have written `writes` (from, to; in order and joined, so that what
/// several lists declare is told once) of title memory in place, which no
/// write watch or guard saw. Other copies of those bytes (a title buffer
/// inside a window with a copy of its own, a texture, the same pages at
/// another address) are told, as a copy-back tells them
/// (Marvisak/VIctory#2112's `landed`, desplmfao; here through the journal,
/// `crate::watch::landed_in_place`).
pub(crate) fn landed(writes: &[(usize, usize)]) {
    let started = std::time::Instant::now();
    for &(at, end) in writes {
        let len = end.saturating_sub(at);
        crate::watch::landed_in_place(at, len);
        TOLD[0].fetch_add(1, Ordering::Relaxed);
        TOLD[1].fetch_add(len as u64, Ordering::Relaxed);
    }
    LANDING_US[0].fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
}

/// Since the per-second line: asks of copies in place that were no refresh
/// (`HostList::keep_placed`) and their bytes; ranges written in place with
/// no snapshot, compare or copy-back (`HostList::defer_placed_write`) and
/// their bytes.
pub(crate) static ASKS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Since the per-second line, while anything is in place, what the copies
/// cost that are not: refreshes (`Shadow::update`), snapshots
/// (`Shadow::writing`) and compares with copy-back (`Shadow::copy_back_with`),
/// each as (count or bytes, nanoseconds).
static COST: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Times one piece of a copy's work for [`COST`] (0 a refresh, counted once;
/// 1 a snapshot and 2 a compare and copy-back, by bytes), while anything is
/// in place: one in 16 of a thread's pieces, a clock read at each end (the
/// line wants what one costs on average, and a frame has some 20,000
/// refreshes).
pub(crate) struct Cost(usize, u64, Option<std::time::Instant>);

impl Cost {
    pub(crate) fn of(kind: usize, amount: usize) -> Cost {
        thread_local! {
            static NTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
        }
        let timed = any_in_place() && NTH.with(|n| {
            let k = n.get().wrapping_add(1);
            n.set(k);
            k % 16 == 0
        });
        Cost(kind, amount as u64, timed.then(std::time::Instant::now))
    }
}

impl Drop for Cost {
    fn drop(&mut self) {
        if let Some(started) = self.2 {
            COST[2 * self.0].fetch_add(self.1, Ordering::Relaxed);
            COST[2 * self.0 + 1].fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
    }
}

/// The per-second in-place line, with the frame-rate line, while any of
/// `VICTORY_IN_PLACE`, `VICTORY_INPLACE` or `VICTORY_STRETCH` is on: what is
/// held now, by kind, and what of it the card's commands used per frame
/// (the GPU's side of in place: all of that crosses the bus whenever
/// shaders touch it); what was placed, placed again and let go; what the
/// line thread did not do for it, with an estimate of the time that saved
/// (the asks at what a refresh of a copy cost in the same second, the bytes
/// written at what snapshots cost per byte; the compares and copy-backs,
/// done where the flights land, at their cost per byte); the submissions
/// that waited for flights in place, by the step that waited; and what
/// landing cost the thread that lands flights.
pub(crate) fn line() {
    if !placing() {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    static LAST_FRAME: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.swap(now, Ordering::Relaxed);
    let secs = if last == 0 { 1.0 } else { now.saturating_sub(last).max(1) as f64 / 1e3 };
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(LAST_FRAME.swap(frame, Ordering::Relaxed)).max(1) as f64;
    let per = |n: u64| n as f64 / secs;
    let mb = |n: u64| n as f64 / secs / 1048576.0;
    let turns = TURNS.each_ref().map(|t| t.swap(0, Ordering::Relaxed));
    let asks = ASKS.each_ref().map(|a| a.swap(0, Ordering::Relaxed));
    let cost = COST.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let told = TOLD.each_ref().map(|t| t.swap(0, Ordering::Relaxed));
    let waited = WAITED.each_ref().map(|w| w.swap(0, Ordering::Relaxed));
    let hazards = HAZARDS.swap(0, Ordering::Relaxed);
    let verified = VERIFIED.each_ref().map(|v| v.swap(0, Ordering::Relaxed));
    let used = USED.each_ref().map(|u| u.each_ref().map(|v| v.swap(0, Ordering::Relaxed)));
    let landing = LANDING_US.each_ref().map(|l| l.swap(0, Ordering::Relaxed));
    // Nanoseconds a refresh, a snapshot byte, a compared byte cost.
    let each = |i: usize| if cost[2 * i] == 0 { 0.0 } else { cost[2 * i + 1] as f64 / cost[2 * i] as f64 };
    let refresh_ms = per(asks[0]) * each(0) / 1e6;
    let snapshot_ms = per(asks[3]) * each(1) / 1e6;
    let back_ms = per(asks[3]) * each(2) / 1e6;
    let s = STATS.each_ref().map(|s| s.load(Ordering::Relaxed));
    let through = HELD_THROUGH.each_ref().map(|h| h.load(Ordering::Relaxed));
    let left = LEFT_TO_CARD.each_ref().map(|l| l.load(Ordering::Relaxed));
    let verify = if verify() {
        format!(
            "; verify: {:.1} ranges read in place compared ({:.1} MB), {:.1} differed from their mirror, {:.1} explained by a write,              {:.1} NOT EXPLAINED, {:.1} left out (written in place by the same flight)",
            per(verified[0]),
            mb(verified[1]),
            per(verified[2]),
            per(verified[3]),
            per(verified[4]),
            per(verified[5])
        )
    } else {
        String::new()
    };
    let used_of = |k: usize| format!("{:.1} ({:.1} MB)", used[k][0] as f64 / frames, used[k][1] as f64 / frames / 1048576.0);
    let reads: u64 = waited[..WAIT_WRITE].iter().sum();
    tracing::info!(
        "title memory in place (VICTORY_IN_PLACE={:?}, VICTORY_INPLACE={}, VICTORY_STRETCH={}), per second: held {} windows {} MB          ({} on the title's own pages {} MB, {} through views of ours {} MB), {} title buffers {} MB; used by the card's commands          per frame, read or written over the bus: windows on the title's pages {}, through views of ours {}, title buffers {};          left to the card by base's rule since the start: {} copies {} MB; {:.1} placed ({:.1} MB), {:.1} of them re-placed          ({:.1} MB), {:.1} let go ({:.1} MB); the line thread skipped {:.0} refreshes asking {:.1} MB and {:.0} snapshots of          {:.1} MB written in place, about {:.1} ms (refreshes {:.1} ms at {:.1} us each, snapshots {:.1} ms at {:.2} ms/MB);          compares and copy-backs skipped where flights land, about {:.1} ms; {:.1} ranges told to the other copies ({:.1} MB),          landing: telling {:.1} ms, verify {:.1} ms; {:.2} submissions waited for flights in place (reads of ours {:.2}:          refreshes of other copies {:.2}, fills {:.2}, textures {:.2}, copy sources {:.2}, work of ours {:.2}; writes of ours          {:.2}); {:.2} title copies done on the CPU over memory used in place earlier in their submission{verify}",
        in_place(),
        level(),
        u8::from(stretch_on()),
        s[0],
        s[1] >> 20,
        s[0].saturating_sub(through[0]),
        s[1].saturating_sub(through[1]) >> 20,
        through[0],
        through[1] >> 20,
        s[2],
        s[3] >> 20,
        used_of(0),
        used_of(1),
        used_of(2),
        left[0],
        left[1] >> 20,
        per(turns[0] + turns[1]),
        mb(turns[3] + turns[4]),
        per(turns[1]),
        mb(turns[4]),
        per(turns[2]),
        mb(turns[5]),
        per(asks[0]),
        mb(asks[1]),
        per(asks[2]),
        mb(asks[3]),
        refresh_ms + snapshot_ms,
        refresh_ms,
        each(0) / 1e3,
        snapshot_ms,
        each(1) * 1048576.0 / 1e6,
        back_ms,
        per(told[0]),
        mb(told[1]),
        per(landing[0]) / 1e3,
        per(landing[1]) / 1e3,
        per(reads + waited[WAIT_WRITE]),
        per(reads),
        per(waited[WAIT_REFRESH]),
        per(waited[WAIT_FILL]),
        per(waited[WAIT_TEXTURE]),
        per(waited[WAIT_COPY_SOURCE]),
        per(waited[WAIT_OURS]),
        per(waited[WAIT_WRITE]),
        per(hazards),
    );
}

/// Whether anything was ever put in place (the submission's in-place
/// checks are skipped until then).
pub(crate) fn any_in_place() -> bool {
    TURNS_EVER.load(Ordering::Relaxed)
}

/// Set at the first place.
static TURNS_EVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Since the per-second line: title buffer copies done on the CPU over title
/// memory used in place earlier in the same submission (`crate::host`'s
/// `placed_hazards`): the commands before them see the copy's bytes.
pub(crate) static HAZARDS: AtomicU64 = AtomicU64::new(0);

/// Since the per-second line: submissions that waited for flights reading
/// or writing title memory in place (`crate::host`'s `placed_blocked_by`),
/// by the step that waited (the `WAIT_` places): a read of ours (a refresh
/// of another copy, a fill of upload memory, a texture, a buffer copy's
/// source, work of ours that reads), or a write of ours.
pub(crate) static WAITED: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// [`WAITED`]'s places: a refresh of another copy of the bytes.
pub(crate) const WAIT_REFRESH: usize = 0;
/// A fill of the list's upload memory.
pub(crate) const WAIT_FILL: usize = 1;
/// A texture's staging brought up to date.
pub(crate) const WAIT_TEXTURE: usize = 2;
/// A title buffer copy's source (or one done at its place in a list).
pub(crate) const WAIT_COPY_SOURCE: usize = 3;
/// Work of ours that reads title memory.
pub(crate) const WAIT_OURS: usize = 4;
/// A write of ours over what a flight reads or writes in place.
pub(crate) const WAIT_WRITE: usize = 5;

/// Held now, of [`STATS`]' windows: those opened through a view of ours
/// ([`through_another_view`]), and their bytes.
static HELD_THROUGH: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the start, while anything may be put in place ([`placing`]): new
/// copies base gives a side in the card's memory, or two sides, which stay
/// copies (`crate::shadow`'s placement rule), and their bytes.
pub(crate) static LEFT_TO_CARD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether any of `VICTORY_IN_PLACE`, `VICTORY_INPLACE`, `VICTORY_STRETCH`
/// or `VICTORY_PORT_CONSTANTS`
/// may put title memory in place.
pub(crate) fn placing() -> bool {
    in_place_on() || level() > 0 || stretch_on() || crate::port::on()
}

/// Since the per-second line: what is in place that the card's commands
/// used (read, or wrote) in a frame, each counted once a frame, by kind
/// (windows on the title's own pages, windows through a view of ours,
/// title buffers): how many, and their bytes. All of it crosses the bus
/// whenever shaders touch it (a copy in the card's memory would not).
static USED: [[AtomicU64; 2]; 3] = [const { [const { AtomicU64::new(0) }; 2] }; 3];

/// A copy in place of `bytes` (`window`, `through` a view of ours) is used
/// by the card's commands in this frame, for the first time
/// (`Shadow::used_in_place`).
pub(crate) fn used_by_shaders(window: bool, through: bool, bytes: u64) {
    let kind = match (window, through) {
        (true, false) => 0,
        (true, true) => 1,
        (false, _) => 2,
    };
    USED[kind][0].fetch_add(1, Ordering::Relaxed);
    USED[kind][1].fetch_add(bytes, Ordering::Relaxed);
}

/// Since the per-second line, on the thread that lands flights: the
/// microseconds spent telling other copies what shaders wrote in place
/// ([`landed`]), and comparing with the mirrors ([`verify_landed`]).
pub(crate) static LANDING_US: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Since the per-second line: ranges written in place and told to the
/// other copies ([`landed`]), and their bytes.
pub(crate) static TOLD: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Counts `len` bytes put in place without [`place_for`] (tests), as it
/// counts them; and whether it is a re-place.
#[cfg(test)]
pub(crate) fn counted_in(start: u64, len: u64, window: bool) -> bool {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_add(1, Ordering::Relaxed);
    STATS[at + 1].fetch_add(len, Ordering::Relaxed);
    noted_place(start, len, window, 0)
}

/// Whether `[start, start + len)` was let go lately and not placed again.
#[cfg(test)]
pub(crate) fn let_go_lately(start: u64, len: u64, window: bool) -> bool {
    RECENT.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|r| r.contains_key(&(start, len, window)))
}

/// Something placed elsewhere (`crate::port`) in the same form: counted as
/// [`place_for`] counts, so that [`gone`] takes it off again. Ported regions
/// use a view of ours, and participate in the base's waits and churn census.
pub(crate) fn counted(start: u64, bytes: u64, window: bool) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_add(1, Ordering::Relaxed);
    STATS[at + 1].fetch_add(bytes, Ordering::Relaxed);
    if window {
        HELD_THROUGH[0].fetch_add(1, Ordering::Relaxed);
        HELD_THROUGH[1].fetch_add(bytes, Ordering::Relaxed);
    }
    noted_place(start, bytes, window, 0);
}

/// What [`place_for`] gave is gone (`through`: a window opened through a
/// view of ours).
pub(crate) fn gone(window: bool, through: bool, bytes: u64) {
    let at = if window { 0 } else { 2 };
    STATS[at].fetch_sub(1, Ordering::Relaxed);
    STATS[at + 1].fetch_sub(bytes, Ordering::Relaxed);
    if window && through {
        HELD_THROUGH[0].fetch_sub(1, Ordering::Relaxed);
        HELD_THROUGH[1].fetch_sub(bytes, Ordering::Relaxed);
    }
}

// Churn (the shared-memory design's P0): what was in place and was let go,
// why, and whether the same range came back. The places, re-places and
// releases are counted always (the per-second line); the rest only in a
// diagnostics build, said with `VICTORY_INPLACE_CHURN=1`.

/// Why what was in place was let go.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Why {
    /// The runtime maps or unmaps physical pages there (`xmem`).
    Remap = 0,
    /// The title frees or decommits the memory (`VirtualFree`,
    /// `XMemFreeDefault`).
    Free = 1,
    /// The title changes its protection (`VirtualProtect`).
    Protect = 2,
    /// The title unmaps a view of its own (`UnmapViewOfFile`).
    Unmap = 3,
    /// The title released the buffer object.
    Released = 4,
    /// Nothing asked for the window for a while (`shadow::let_go_idle`).
    Idle = 5,
}

#[cfg(feature = "diagnostics")]
const WHYS: [&str; 6] = ["remapped", "freed", "protected", "unmapped by the title", "buffer released", "idle"];

thread_local! {
    /// Why this thread is letting go of title memory now ([`changing_for`]).
    static CHANGING: std::cell::Cell<Why> = const { std::cell::Cell::new(Why::Remap) };
}

/// Runs `f`, in which what is let go is let go for `why` (the runtime's
/// call sites say why they change title memory; a remap otherwise).
pub(crate) fn changing_for<T>(why: Why, f: impl FnOnce() -> T) -> T {
    let before = CHANGING.with(|c| c.replace(why));
    let out = f();
    CHANGING.with(|c| c.set(before));
    out
}

/// Why this thread lets go of title memory now.
pub(crate) fn changing() -> Why {
    CHANGING.with(std::cell::Cell::get)
}

/// A range let go comes back if it is placed again within this.
const CAME_BACK_MS: u64 = 10_000;

/// Ranges let go lately: (start, bytes, window) and when (`now_ms`).
static RECENT: std::sync::Mutex<Option<std::collections::HashMap<(u64, u64, bool), u64>>> = std::sync::Mutex::new(None);

/// Since the last per-second line: places, re-places (a range let go
/// within [`CAME_BACK_MS`] placed again), releases, and their bytes.
pub(crate) static TURNS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Churn by why (the [`Why`] places), window or title buffer: count, bytes.
#[cfg(feature = "diagnostics")]
static CHURN: [[[AtomicU64; 2]; 2]; 6] = [const { [const { [const { AtomicU64::new(0) }; 2] }; 2] }; 6];

/// Came back: how many, the sum and the most of milliseconds between the
/// release and the re-place, how many within 100 ms.
#[cfg(feature = "diagnostics")]
static BACK: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// Opening and placing, for first places and re-places: how many, the sum
/// and the most of microseconds.
#[cfg(feature = "diagnostics")]
static OPENS: [[AtomicU64; 3]; 2] = [const { [const { AtomicU64::new(0) }; 3] }; 2];

/// What was in place over `[start, start + len)` (a window, or a title
/// buffer) is let go for `why`.
pub(crate) fn released(start: u64, len: u64, window: bool, why: Why) {
    TURNS[2].fetch_add(1, Ordering::Relaxed);
    TURNS[5].fetch_add(len, Ordering::Relaxed);
    let now = crate::host::now_ms();
    {
        let mut recent = RECENT.lock().unwrap_or_else(|e| e.into_inner());
        let recent = recent.get_or_insert_with(Default::default);
        if recent.len() >= 4096 {
            recent.retain(|_, &mut when| now.saturating_sub(when) <= CAME_BACK_MS);
        }
        recent.insert((start, len, window), now);
    }
    #[cfg(feature = "diagnostics")]
    {
        let c = &CHURN[why as usize][usize::from(!window)];
        c[0].fetch_add(1, Ordering::Relaxed);
        c[1].fetch_add(len, Ordering::Relaxed);
    }
    let _ = why;
}

/// [`place_for`] put `[start, start + len)` in place, in `us` microseconds
/// of opening and placing. Whether it is a re-place.
fn noted_place(start: u64, len: u64, window: bool, us: u64) -> bool {
    let now = crate::host::now_ms();
    let when = RECENT.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|r| r.remove(&(start, len, window)));
    let since = when.map(|when| now.saturating_sub(when)).filter(|&ms| ms <= CAME_BACK_MS);
    let again = since.is_some();
    TURNS_EVER.store(true, Ordering::Relaxed);
    TURNS[usize::from(again)].fetch_add(1, Ordering::Relaxed);
    TURNS[3 + usize::from(again)].fetch_add(len, Ordering::Relaxed);
    #[cfg(feature = "diagnostics")]
    {
        let o = &OPENS[usize::from(again)];
        o[0].fetch_add(1, Ordering::Relaxed);
        o[1].fetch_add(us, Ordering::Relaxed);
        o[2].fetch_max(us, Ordering::Relaxed);
        if let Some(ms) = since {
            BACK[0].fetch_add(1, Ordering::Relaxed);
            BACK[1].fetch_add(ms, Ordering::Relaxed);
            BACK[2].fetch_max(ms, Ordering::Relaxed);
            BACK[3].fetch_add(u64::from(ms <= 100), Ordering::Relaxed);
        }
    }
    let _ = us;
    again
}

/// Whether `VICTORY_INPLACE_CHURN=1` (diagnostics builds only).
#[cfg(feature = "diagnostics")]
pub(crate) fn churn_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_INPLACE_CHURN").is_some_and(|v| v == "1"))
}

/// Title calls on memory held in place, through `crate::pinned`: refused
/// still after what held them was let go, unlocked late (tried again), the
/// most milliseconds a late one took (in microseconds).
#[cfg(feature = "diagnostics")]
pub(crate) static CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// The churn line (`VICTORY_INPLACE_CHURN=1`, diagnostics), with the
/// frame-rate line: since the line before, per second.
#[cfg(feature = "diagnostics")]
pub(crate) fn churn_line() {
    if !churn_on() {
        return;
    }
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.swap(now, Ordering::Relaxed);
    let secs = if last == 0 { 1.0 } else { (now.saturating_sub(last).max(1)) as f64 / 1e3 };
    let mut let_go = Vec::new();
    for (why, name) in WHYS.iter().enumerate() {
        let [w, b] = &CHURN[why];
        let (wn, wb, bn, bb) = (w[0].swap(0, Ordering::Relaxed), w[1].swap(0, Ordering::Relaxed), b[0].swap(0, Ordering::Relaxed), b[1].swap(0, Ordering::Relaxed));
        if wn + bn > 0 {
            let_go.push(format!(
                "{name} {:.1} windows {:.1} MB, {:.1} title buffers {:.1} MB",
                wn as f64 / secs,
                wb as f64 / secs / 1048576.0,
                bn as f64 / secs,
                bb as f64 / secs / 1048576.0
            ));
        }
    }
    let back = BACK.each_ref().map(|b| b.swap(0, Ordering::Relaxed));
    let opens = OPENS.each_ref().map(|o| o.each_ref().map(|v| v.swap(0, Ordering::Relaxed)));
    let calls = CALLS.each_ref().map(|c| c.swap(0, Ordering::Relaxed));
    let mean = |sum: u64, n: u64| if n == 0 { 0.0 } else { sum as f64 / n as f64 };
    tracing::info!(
        "in place churn (VICTORY_INPLACE_CHURN), per second over {secs:.1} s: let go: {}; came back {:.1} (placed again {:.0} ms after on average, \
         {} ms the longest, {:.1} within 100 ms); first places {:.1} ({:.2} ms each to open and place, {:.2} ms the longest), \
         re-places {:.1} ({:.2} ms each, {:.2} ms the longest); title calls on memory held in place: {} refused after letting go, \
         {} unlocked late ({:.2} ms the longest)",
        if let_go.is_empty() { "nothing".to_owned() } else { let_go.join(", ") },
        back[0] as f64 / secs,
        mean(back[1], back[0]),
        back[2],
        back[3] as f64 / secs,
        opens[0][0] as f64 / secs,
        mean(opens[0][1], opens[0][0]) / 1e3,
        opens[0][2] as f64 / 1e3,
        opens[1][0] as f64 / secs,
        mean(opens[1][1], opens[1][0]) / 1e3,
        opens[1][2] as f64 / 1e3,
        calls[0],
        calls[1],
        calls[2] as f64 / 1e3,
    );
}

/// `VICTORY_STRETCH=1` (off here; on by default in Belobug's line, where
/// `VICTORY_STRETCH=0` turns it off): a window of title memory the title
/// shows page by page, all of it one long stretch of a section, is used in
/// place through a view of ours ([`through_another_view`]). Whatever
/// [`level`] says.
///
/// Shaders write such a window straight into the title's pages: as for
/// [`level`] 2, the ranges are flight writes with late wait, and told to
/// the other copies of the bytes once the list has run ([`landed`]).
pub(crate) fn stretch_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STRETCH").is_some_and(|v| v == "1"))
}

/// Stretches shorter than this are copied: each window is a host heap.
const STRETCH_LEAST: usize = 4 << 20;

/// How far around a window its stretch is looked for: within the 1 GiB
/// that holds it (Belobug's `WINDOW_REACH`).
const STRETCH_REACH: usize = 1 << 30;

/// Since the start: windows put in place through a view of ours and their
/// bytes; then windows turned down as their stretch is short, as the host
/// refused the heap, and as their views changed while it was opened.
pub(crate) static STRETCHED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A window on title memory the title shows page by page: Grand Theft Auto
/// VI maps its streaming heaps one 64 KiB view at a time, every view its
/// own allocation, which the host cannot open as one heap, though the pages
/// follow one another in their section (1,200 views for 75 MiB, one stretch
/// of one section: run mem1, 2026-11-25). The stretch is mapped once more,
/// whole, at an address of ours, and the host heap is opened there: the
/// same pages, so nothing is copied, and the title's own views stay as they
/// are. When the title maps other pages there, the window goes as any other
/// ([`title_memory_freeing`]).
///
/// Ported from Belobug/VIctory-Belobug-AMD 0434b3ac (beloooo). Here the
/// view of ours is the one [`beside`] keeps of the whole section (mapped
/// once, shared with the landings, unmapped when the section goes), and the
/// window is the one asked for (`crate::shadow`'s grid), not the stretch.
fn through_another_view(start: u64, len: u64) -> Option<Placed> {
    if !stretch_on() {
        return None;
    }
    let at = start as usize & !(K64 - 1);
    let end = usize::try_from((start + len.max(1)).next_multiple_of(K64 as u64)).ok()?;
    let bytes = end - at;
    let (first, stop, section, offset) = stretch(at, end, STRETCH_REACH)?;
    if stop - first < STRETCH_LEAST {
        STRETCHED[2].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    if STATS[1].load(Ordering::Relaxed) + STATS[3].load(Ordering::Relaxed) + len > most() {
        STATS[6].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    let shown = Cover::Run(section, offset + (at - first) as u64);
    let ours = beside(at, bytes)?;
    let host = crate::host::host()?;
    let placed = open(&host.device, From::Part(ours, bytes)).and_then(|heap| {
        let buffer = place(&host.device, &heap, 0, bytes as u64)?;
        let bias = start - at as u64;
        // SAFETY: a live buffer.
        let gpu = unsafe { buffer.GetGPUVirtualAddress() } + bias;
        Ok(Placed { buffer, heap, gpu, bias, through_view: true })
    });
    let placed = match placed {
        Ok(placed) => placed,
        Err(error) => {
            if STRETCHED[3].fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::warn!(%error, start = format_args!("{at:#x}"), len = bytes, "a stretch of title memory refused by the host GPU");
            }
            return None;
        }
    };
    // Counted in place before the views are looked at again: a change of
    // them from here on finds it so and lets the window go once the caller
    // has it in its table (`title_memory_freeing`, under the same lock).
    STATS[0].fetch_add(1, Ordering::Relaxed);
    STATS[1].fetch_add(len, Ordering::Relaxed);
    if cover(at, bytes) != shown {
        gone(true, false, len);
        STRETCHED[4].fetch_add(1, Ordering::Relaxed);
        return None;
    }
    STRETCHED[1].fetch_add(len, Ordering::Relaxed);
    HELD_THROUGH[0].fetch_add(1, Ordering::Relaxed);
    HELD_THROUGH[1].fetch_add(len, Ordering::Relaxed);
    let count = STRETCHED[0].fetch_add(1, Ordering::Relaxed) + 1;
    if count <= 32 || count.is_power_of_two() {
        tracing::info!(count, start = format_args!("{start:#x}"), len, "title memory in place through a view of ours");
    }
    Some(placed)
}

/// The per-second line of [`through_another_view`], while it is on.
pub(crate) fn stretch_line() {
    if !stretch_on() {
        return;
    }
    let s = STRETCHED.each_ref().map(|s| s.load(Ordering::Relaxed));
    tracing::info!(
        "title memory in place through views of ours (VICTORY_STRETCH): {} windows {} MB in place now (with VICTORY_INPLACE's); \
         since the start {} windows {} MB put in place, turned down {} in stretches under 4 MiB, {} refused by the host, \
         {} whose views changed while opened",
        STATS[0].load(Ordering::Relaxed),
        STATS[1].load(Ordering::Relaxed) >> 20,
        s[0],
        s[1] >> 20,
        s[2],
        s[3],
        s[4]
    );
}

/// The longest stretch of views around `[at, end)` that follow one another
/// in the address space and in one section alike, within `reach` bytes of
/// `at` rounded down to it: its start, its end, the section and the offset
/// in it. `None` if the range is not in one such stretch.
/// (Belobug/VIctory-Belobug-AMD 0434b3ac, `watch::stretch`.)
pub(crate) fn stretch(at: usize, end: usize, reach: usize) -> Option<(usize, usize, usize, u64)> {
    let v = views();
    let views = &v.views;
    let (&first, &(n, section, offset)) = views.range(..=at).next_back()?;
    if first + n <= at {
        return None;
    }
    let (low, high) = (at - at % reach, (at - at % reach).checked_add(reach)?);
    if end > high {
        return None;
    }
    // Up from the view holding `at`.
    let (mut stop, mut next) = (first + n, offset + n as u64);
    for (&a, &(n, s, o)) in views.range(first + 1..high) {
        if a != stop || s != section || o != next {
            break;
        }
        (stop, next) = (a + n, o + n as u64);
    }
    if stop < end {
        return None;
    }
    // And down from it.
    let (mut start, mut from) = (first, offset);
    for (&a, &(n, s, o)) in views.range(low..first).rev() {
        if a + n != start || s != section || o + n as u64 != from {
            break;
        }
        (start, from) = (a, o);
    }
    let start_in = start.max(low);
    Some((start_in, stop.min(high), section, from + (start_in - start) as u64))
}

/// Diagnostics: how `[at, at + len)` is made of views of physical pages:
/// the views, their sections, the longest view, and the runs of views that
/// follow one another in their section too (one run: the range is one
/// stretch of a section). (Belobug/VIctory-Belobug-AMD 0434b3ac.)
#[cfg(feature = "diagnostics")]
pub(crate) fn layout(at: usize, len: usize) -> (usize, usize, usize, usize) {
    let v = views();
    let views = &v.views;
    let end = at.saturating_add(len);
    let first = views
        .range(..=at)
        .next_back()
        .filter(|(a, (n, _, _))| *a + n > at)
        .map(|(a, _)| *a)
        .unwrap_or(at);
    let (mut count, mut longest, mut runs) = (0, 0, 0);
    let mut sections = std::collections::BTreeSet::new();
    let mut before: Option<(usize, usize, u64)> = None;
    for (&a, &(n, section, offset)) in views.range(first..end) {
        count += 1;
        longest = longest.max(n);
        sections.insert(section);
        let follows = before.is_some_and(|(pa, ps, po)| pa == a && ps == section && po == offset);
        if !follows {
            runs += 1;
        }
        before = Some((a + n, section, offset + n as u64));
    }
    (count, sections.len(), longest, runs)
}

/// Title memory `[at, at + len)` is about to show something else, or the
/// title is about to decommit, free or protect it: what is in place there
/// is let go (the tables forget it; its heap goes when the last list and
/// slot that hold it do). Called for memory the runtime maps anew; for
/// the runtime to call before the title's own `VirtualFree` once it takes
/// that call over.
pub fn title_memory_freeing(at: usize, len: usize) {
    // Renderer port 1's regions there: no longer what the title shows.
    crate::port::forget(at, len);
    if STATS[0].load(Ordering::Relaxed) + STATS[2].load(Ordering::Relaxed) == 0 {
        return;
    }
    let gone = crate::shadow::in_place_let_go(at as u64, len as u64, changing());
    STATS[7].fetch_add(gone, Ordering::Relaxed);
}

/// The line of what is in place, every ten seconds while [`level`] is on.
fn say() {
    static LAST: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms();
    let last = LAST.load(Ordering::Relaxed);
    if now < last + 10_000 || LAST.compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed).is_err() {
        return;
    }
    let s: Vec<u64> = STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect();
    tracing::info!(
        "title memory in place: {} windows {} MB, {} title buffers {} MB (no copy, no refresh, no copy-back); turned down: {} view memory or not private memory committed whole, \
         {} refused by the host, {} over VICTORY_INPLACE_MB; {} let go because their memory changed",
        s[0],
        s[1] >> 20,
        s[2],
        s[3] >> 20,
        s[4],
        s[5],
        s[6],
        s[7]
    );
}

/// What a heap is opened on.
pub(crate) enum From {
    /// A whole `VirtualAlloc` allocation, by its base address.
    Region(usize),
    /// A committed part of one: address and bytes.
    Part(usize, usize),
    /// A section made with `SEC_COMMIT`, by its handle.
    Section(usize),
}

/// Opens a heap on memory the process has.
pub(crate) fn open(device: &ID3D12Device, from: From) -> windows::core::Result<ID3D12Heap> {
    // SAFETY: the calls take an address or a handle and check both
    // themselves; a refusal is an error code.
    unsafe {
        match from {
            From::Region(at) => device.cast::<ID3D12Device3>()?.OpenExistingHeapFromAddress(at as *const c_void),
            From::Part(at, bytes) => device.cast::<ID3D12Device13>()?.OpenExistingHeapFromAddress1(at as *const c_void, bytes),
            From::Section(handle) => device.cast::<ID3D12Device3>()?.OpenExistingHeapFromFileMapping(HANDLE(handle as *mut c_void)),
        }
    }
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(1),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
        ..Default::default()
    }
}

/// A buffer of `size` bytes at `offset` (a multiple of 64 KiB) of an
/// opened heap, which shaders may read and write, in the common state.
pub(crate) fn place(device: &ID3D12Device, heap: &ID3D12Heap, offset: u64, size: u64) -> windows::core::Result<ID3D12Resource> {
    let mut placed: Option<ID3D12Resource> = None;
    // The heap is cross-adapter shared, so the buffer must say so too.
    let flags = D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS;
    // SAFETY: plain creation in a live heap.
    unsafe { device.CreatePlacedResource(heap, offset, &buffer_desc(size, flags), D3D12_RESOURCE_STATE_COMMON, None, &mut placed)? };
    placed.ok_or_else(windows::core::Error::empty)
}

// The title's views of its physical pages, as the runtime maps them: the
// census needs them to say which view memory is one run of a section (one
// placed buffer could show it) and which is scattered pages.

struct Views {
    /// By address: bytes, the section's handle, the offset in it.
    views: BTreeMap<usize, (usize, usize, u64)>,
    /// By section and byte offset of a 64 KiB page: the address of that
    /// page in every view that shows it. A write through one view of a
    /// page is a write of the bytes every other view shows
    /// (`crate::watch` guards them all).
    pages: BTreeMap<(usize, u64), Vec<usize>>,
    /// Of those, how many are shown more than once.
    pages_twice: usize,
    /// Sections by handle: bytes, and whether made committed.
    sections: Vec<(usize, u64, bool)>,
    /// Our own view of a whole section, by its handle (0: the host gave
    /// none), made when first asked for ([`beside`]) and kept.
    whole: Vec<(usize, usize)>,
}

/// Read by many threads at once (write faults, landings), changed when the
/// runtime maps or unmaps.
static VIEWS: std::sync::RwLock<Views> = std::sync::RwLock::new(Views {
    views: BTreeMap::new(),
    pages: BTreeMap::new(),
    pages_twice: 0,
    sections: Vec::new(),
    whole: Vec::new(),
});

fn views() -> std::sync::RwLockReadGuard<'static, Views> {
    VIEWS.read().unwrap_or_else(|e| e.into_inner())
}

fn views_mut() -> std::sync::RwLockWriteGuard<'static, Views> {
    VIEWS.write().unwrap_or_else(|e| e.into_inner())
}

/// The addresses inside `(start, end)` where a title view begins or ends,
/// in order: a change of protection cannot cross from one view to the next
/// (`crate::watch` cuts its runs of blocks there).
pub(crate) fn view_edges(start: usize, end: usize) -> Vec<usize> {
    let v = views();
    let mut edges = Vec::new();
    let before = v.views.range(..=start).next_back();
    for (&base, &(bytes, _, _)) in before.into_iter().chain(v.views.range(start.saturating_add(1)..end)) {
        for edge in [base, base.saturating_add(bytes)] {
            if start < edge && edge < end {
                edges.push(edge);
            }
        }
    }
    edges.sort_unstable();
    edges.dedup();
    edges
}

/// The runtime made a section of `bytes` for physical pages; `committed`
/// if with `SEC_COMMIT` (only such a section can be opened as a heap).
pub fn title_memory_section(section: usize, bytes: u64, committed: bool) {
    let mut v = views_mut();
    v.sections.retain(|s| s.0 != section);
    // A handle's number given out again: the view was of the section that
    // had it before (it stays mapped: someone may be writing through it).
    v.whole.retain(|w| w.0 != section);
    v.sections.push((section, bytes, committed));
}

/// The runtime lets go of a section, and of its handle: no view the title
/// sees is of it any more, and [`beside`]'s view goes.
pub fn title_memory_section_gone(section: usize) {
    let whole = {
        let mut v = views_mut();
        let at = v.whole.iter().position(|w| w.0 == section);
        at.map(|i| v.whole.swap_remove(i).1)
    };
    if let Some(base) = whole.filter(|&base| base != 0) {
        // SAFETY: a view of ours. Who writes through it found the section
        // in a view the title saw and holds off its unmapping
        // (`crate::watch::title_memory_reading`), which came before this.
        unsafe { mem::UnmapViewOfFile(mem::MEMORY_MAPPED_VIEW_ADDRESS { Value: base as *mut c_void }) };
    }
}

/// The runtime mapped `[at, at + len)` as a view of `section` from
/// `offset` on. Call after [`crate::title_memory_remapped`] of the range.
pub fn title_memory_view(at: usize, len: usize, section: usize, offset: u64) {
    let _mapping = crate::watch::title_memory_guard_change();
    {
        let _guards = crate::watch::guard_views();
        let mut v = views_mut();
        v.views.insert(at, (len, section, offset));
        for k in 0..len.div_ceil(K64) {
            let shown = v.pages.entry((section, offset + (k * K64) as u64)).or_default();
            shown.push(at + k * K64);
            let twice = shown.len() == 2;
            v.pages_twice += usize::from(twice);
        }
    }
    // This view is writable from now on: a guard over the same bytes at
    // another view must look at them again, and the pages are noted written
    // there (`crate::watch`).
    crate::watch::views_mapped(section, offset, len);
}

/// What `[at, at + len)` showed is gone ([`crate::title_memory_remapped`]):
/// the views that touch it are forgotten (the runtime tells again those it
/// maps anew).
pub(crate) fn views_gone(at: usize, len: usize) {
    let _guards = crate::watch::guard_views();
    let mut v = views_mut();
    if v.views.is_empty() {
        return;
    }
    let end = at.saturating_add(len);
    let first = v.views.range(..=at).next_back().filter(|(base, view)| *base + view.0 > at).map(|(base, _)| *base);
    let gone: Vec<usize> = first.into_iter().chain(v.views.range(at.saturating_add(1)..end).map(|(base, _)| *base)).collect();
    for base in gone {
        let Some((bytes, section, offset)) = v.views.remove(&base) else {
            continue;
        };
        for k in 0..bytes.div_ceil(K64) {
            let key = (section, offset + (k * K64) as u64);
            if let Some(pages) = v.pages.get_mut(&key) {
                let page = base + k * K64;
                let before = pages.len();
                pages.retain(|&shown| shown != page);
                let after = pages.len();
                if after == 0 {
                    v.pages.remove(&key);
                }
                v.pages_twice = v.pages_twice.saturating_sub(usize::from(before >= 2 && after < 2));
            }
        }
    }
}

/// The 64 KiB pages of `[start, end)` that the title shows at other
/// addresses too, in address order, each with those; not the ones it shows
/// in very many views (`crate::watch::MANY_VIEWS`).
pub(crate) fn shown_elsewhere(start: usize, end: usize) -> Vec<(usize, Vec<usize>)> {
    let v = views();
    let mut out = Vec::new();
    if start >= end || v.pages_twice == 0 {
        return out;
    }
    let first = v.views.range(..=start).next_back().filter(|(base, view)| *base + view.0 > start).map(|(base, _)| *base);
    for (&base, &(bytes, section, offset)) in v.views.range(first.unwrap_or(start)..end) {
        let from = start.max(base) & !(K64 - 1);
        for page in (from..end.min(base + bytes)).step_by(K64) {
            let Some(shown) = v.pages.get(&(section, offset + (page - base) as u64)) else {
                continue;
            };
            if (2..=crate::watch::MANY_VIEWS).contains(&shown.len()) {
                out.push((page, shown.iter().copied().filter(|&at| at != page).collect()));
            }
        }
    }
    out
}

/// The address of the 64 KiB page shown at `page` in every title view that
/// shows it, `page`'s own address included; empty if `page` is not a view.
pub(crate) fn pages_of(page: usize) -> Vec<usize> {
    let v = views();
    let Some((&base, &(bytes, section, offset))) = v.views.range(..=page).next_back() else {
        return Vec::new();
    };
    let within = page.wrapping_sub(base);
    if within >= bytes || !within.is_multiple_of(K64) {
        return Vec::new();
    }
    v.pages.get(&(section, offset + within as u64)).cloned().unwrap_or_default()
}

/// Bytes changed by a title copy, at its destination and every mapped view
/// of the same section offsets. Unlike guard enumeration, this must include
/// pages with more than MANY_VIEWS aliases. Hold one mapping read lock for
/// the entire expansion, and clip partial first/last pages exactly.
pub(crate) fn write_aliases(at: usize, len: usize) -> crate::refresh_ranges::Ranges {
    write_aliases_in(&views(), at, len)
}

fn write_aliases_in(v: &Views, at: usize, len: usize) -> crate::refresh_ranges::Ranges {
    use crate::refresh_ranges::Ranges;
    let end = at.saturating_add(len);
    if at >= end { return Ranges::Empty; }
    // The usual write has no aliases: keep its range inline, and avoid
    // walking every page when the mapping table has no shared pages.
    let mut ranges = Ranges::One((at, end));
    if v.pages_twice == 0 { return ranges; }
    let first = v.views.range(..=at).next_back();
    for (&base, &(bytes, section, offset)) in first.into_iter().chain(v.views.range(at.saturating_add(1)..end)) {
        let (from, to) = (at.max(base), end.min(base.saturating_add(bytes)));
        if from >= to { continue; }
        let mut page = base + (from - base) / K64 * K64;
        while page < to {
            let lo = from.max(page) - page;
            let hi = to.min(page.saturating_add(K64)) - page;
            if let Some(shown) = v.pages.get(&(section, offset + (page - base) as u64)) {
                for &alias in shown {
                    if alias != page {
                        ranges.push(alias.saturating_add(lo), alias.saturating_add(hi), 0);
                    }
                }
            }
            let Some(next) = page.checked_add(K64) else { break };
            page = next;
        }
    }
    ranges
}

/// The title views that show any of the physical bytes `[offset, offset +
/// len)` of `section`, as `(address, bytes)` ranges in address order; not
/// those of a page shown in very many views (`MANY_VIEWS`).
pub(crate) fn views_of_section(section: usize, offset: u64, len: usize) -> Vec<(usize, usize)> {
    if len == 0 {
        return Vec::new();
    }
    let v = views();
    let end = offset.saturating_add(len as u64);
    let mut pages: Vec<usize> = Vec::new();
    let mut at = offset - offset % K64 as u64;
    while at < end {
        if let Some(shown) = v.pages.get(&(section, at))
            && shown.len() <= crate::watch::MANY_VIEWS
        {
            pages.extend(shown.iter().copied());
        }
        match at.checked_add(K64 as u64) {
            Some(next) => at = next,
            None => break,
        }
    }
    pages.sort_unstable();
    pages.dedup();
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(pages.len());
    for page in pages {
        match runs.last_mut() {
            Some((first, bytes)) if *first + *bytes == page => *bytes += K64,
            _ => runs.push((page, K64)),
        }
    }
    runs
}

/// How many bytes of `[at, at + len)` views of physical pages show; `None`
/// if no view touches it (nothing is mapped there, or memory of another
/// kind). The runtime's own record of what it mapped: no question to the
/// host.
pub(crate) fn shown_bytes(at: usize, len: usize) -> Option<u64> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v.views.range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let (mut there, mut any) = (0u64, false);
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from < to {
            there += (to - from) as u64;
            any = true;
        }
    }
    any.then_some(there)
}

/// What of `[at, at + len)` views of physical pages show, in order, pieces
/// that touch as one: (address, bytes). Empty: nothing, or memory of another
/// kind.
pub(crate) fn shown_runs(at: usize, len: usize) -> Vec<(usize, usize)> {
    let end = at.saturating_add(len);
    let v = views();
    let first = v.views.range(..=at).next_back();
    let rest = v.views.range(at.saturating_add(1)..end.max(at.saturating_add(1)));
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (&base, view) in first.into_iter().chain(rest) {
        let (from, to) = (base.max(at), base.saturating_add(view.0).min(end));
        if from >= to {
            continue;
        }
        match runs.last_mut() {
            Some((run, bytes)) if *run + *bytes == from => *bytes += to - from,
            _ => runs.push((from, to - from)),
        }
    }
    runs
}

/// How the views cover `[at, at + len)`.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(crate) enum Cover {
    /// No view holds its first byte.
    None,
    /// Views hold a part of it only.
    Holes,
    /// Views hold all of it, from more than one place.
    Scattered,
    /// All of it is one run of one section: the section and the offset of
    /// `at` in it.
    Run(usize, u64),
}

fn cover_in(views: &BTreeMap<usize, (usize, usize, u64)>, at: usize, len: usize) -> Cover {
    let end = at + len.max(1);
    let Some((&base, &(bytes, section, offset))) = views.range(..=at).next_back().filter(|(base, view)| *base + view.0 > at) else {
        return Cover::None;
    };
    let first = (section, offset + (at - base) as u64);
    let (mut reached, mut one) = (base + bytes, true);
    while reached < end {
        let Some(&(bytes, s, o)) = views.get(&reached) else {
            return Cover::Holes;
        };
        one &= s == first.0 && o == first.1 + (reached - at) as u64;
        reached += bytes;
    }
    if one { Cover::Run(first.0, first.1) } else { Cover::Scattered }
}

/// [`Cover`] of `[at, at + len)` by the title's views as they are now.
pub(crate) fn cover(at: usize, len: usize) -> Cover {
    cover_in(&views().views, at, len)
}

/// The whole stretch of views around `[at, at + len)` that follow one
/// another in memory and in one section alike, if the range is one run of a
/// section ([`Cover::Run`]): its first address, its bytes, the section and
/// the offset of its first byte in it.
pub(crate) fn stretch_for_port(at: usize, len: usize) -> Option<(usize, usize, usize, u64)> {
    let v = views();
    stretch_in(&v.views, at, len)
}

fn stretch_in(views: &BTreeMap<usize, (usize, usize, u64)>, at: usize, len: usize) -> Option<(usize, usize, usize, u64)> {
    let Cover::Run(section, offset) = cover_in(views, at, len) else {
        return None;
    };
    // Every view of the stretch has the same address less section offset.
    let delta = at as i128 - offset as i128;
    let follows = |a: usize, s: usize, o: u64| s == section && a as i128 - o as i128 == delta;
    let (&first, &(n, _, _)) = views.range(..=at).next_back()?;
    let mut start = first;
    for (&a, &(n, s, o)) in views.range(..first).rev() {
        if a + n != start || !follows(a, s, o) {
            break;
        }
        start = a;
    }
    let mut stop = first + n;
    for (&a, &(n, s, o)) in views.range(first + 1..) {
        if a != stop || !follows(a, s, o) {
            break;
        }
        stop = a + n;
    }
    Some((start, stop - start, section, (start as i128 - delta) as u64))
}

/// Another address of the title memory `[at, at + len)`, if it is a view of
/// the title's pages, all of it one run of a section: in a view of ours of
/// the whole section, which is never guarded (`crate::watch`) nor changed.
///
/// The section's pages are reserved and the runtime commits each before it
/// shows it, which holds for every view of the section. The caller holds
/// `crate::watch::title_memory_reading`: until it lets go the title sees
/// the same pages at `at`.
pub(crate) fn beside(at: usize, len: usize) -> Option<usize> {
    let known = {
        let v = views();
        let Cover::Run(section, offset) = cover_in(&v.views, at, len) else {
            return None;
        };
        v.whole.iter().find(|w| w.0 == section).map(|w| (w.1, offset))
    };
    if let Some((base, offset)) = known {
        return (base != 0).then(|| base + offset as usize);
    }
    let mut v = views_mut();
    let Cover::Run(section, offset) = cover_in(&v.views, at, len) else {
        return None;
    };
    let base = match v.whole.iter().find(|w| w.0 == section) {
        Some(w) => w.1,
        None => {
            let &(_, bytes, _) = v.sections.iter().find(|s| s.0 == section)?;
            // SAFETY: the whole of a section the runtime made; a view the
            // title sees is of it, so its handle is open.
            let base = unsafe { mem::MapViewOfFile(section as _, mem::FILE_MAP_WRITE, 0, 0, bytes as usize) }.Value as usize;
            if base == 0 {
                tracing::warn!(error = %std::io::Error::last_os_error(), "no view of the title's pages beside its own");
            }
            v.whole.push((section, base));
            base
        }
    };
    (base != 0).then(|| base + offset as usize)
}

/// Our own address of the 64 KiB page the title sees at `page` ([`beside`]),
/// and every address the title sees it at (0: no more); `None` if the page is
/// in no view of a section, or in very many. While the caller holds
/// `crate::watch::title_memory_reading`.
pub(crate) fn beside_page(page: usize) -> Option<(usize, [usize; 8])> {
    for asked in [false, true] {
        {
            let v = views();
            let (&base, &(bytes, section, offset)) = v.views.range(..=page).next_back()?;
            let within = page.wrapping_sub(base);
            if within >= bytes || !within.is_multiple_of(K64) {
                return None;
            }
            let offset = offset + within as u64;
            if let Some(whole) = v.whole.iter().find(|w| w.0 == section) {
                let mut shown = [0; 8];
                let all = v.pages.get(&(section, offset))?;
                shown.get_mut(..all.len())?.copy_from_slice(all);
                return (whole.1 != 0).then(|| (whole.1 + offset as usize, shown));
            }
        }
        if asked || beside(page, K64).is_none() {
            return None;
        }
    }
    None
}

/// Whether `[at, at + len)` is private memory, all committed and
/// read-write: what [`From::Part`] takes. One question to Windows (it
/// walks the page tables to the end of the pages that share the first
/// one's state: a millisecond in the title's big blocks, so ask when a
/// copy is made, not when it is used).
pub(crate) fn private_whole(at: usize, len: usize) -> bool {
    // SAFETY: plain data filled in by the query.
    let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
    n != 0
        && info.State == mem::MEM_COMMIT
        && info.Type == mem::MEM_PRIVATE
        && info.Protect == mem::PAGE_READWRITE
        && (info.BaseAddress as usize).saturating_add(info.RegionSize) >= at.saturating_add(len)
}

fn hr<T>(result: &windows::core::Result<T>) -> String {
    match result {
        Ok(_) => "ok".to_owned(),
        Err(e) => format!("REFUSED {:#010x} ({})", e.code().0, e.message().trim()),
    }
}

/// A queue, a list and a fence of the probe's own on `device`: nothing of
/// the host's submissions is touched.
pub(crate) struct Rig {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    fence: ID3D12Fence,
    done: u64,
    event: HANDLE,
}

impl Drop for Rig {
    fn drop(&mut self) {
        // SAFETY: our event.
        unsafe {
            let _ = windows::Win32::Foundation::CloseHandle(self.event);
        }
    }
}

impl Rig {
    pub(crate) fn new(device: &ID3D12Device) -> windows::core::Result<Rig> {
        // SAFETY: plain creation of objects of our own.
        unsafe {
            let queue: ID3D12CommandQueue =
                device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })?;
            let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
            let list: ID3D12GraphicsCommandList = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
            list.Close()?;
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
            let event = CreateEventW(None, false, false, None)?;
            Ok(Rig { device: device.clone(), queue, allocator, list, fence, done: 0, event })
        }
    }

    /// Records with `record`, runs it and waits (ten seconds at most).
    fn run(&mut self, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> windows::core::Result<()> {
        // SAFETY: our own list and queue, one run at a time.
        unsafe {
            self.allocator.Reset()?;
            self.list.Reset(&self.allocator, None)?;
            record(&self.list);
            self.list.Close()?;
            self.queue.ExecuteCommandLists(&[Some(self.list.cast()?)]);
            self.done += 1;
            self.queue.Signal(&self.fence, self.done)?;
            self.fence.SetEventOnCompletion(self.done, self.event)?;
            if WaitForSingleObject(self.event, 10_000).0 != 0 {
                return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL));
            }
            self.device.GetDeviceRemovedReason()
        }
    }

    fn committed(&self, kind: D3D12_HEAP_TYPE, size: u64, state: D3D12_RESOURCE_STATES) -> windows::core::Result<ID3D12Resource> {
        let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
        let mut buffer: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe {
            self.device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(size, D3D12_RESOURCE_FLAG_NONE), state, None, &mut buffer)?
        };
        buffer.ok_or_else(windows::core::Error::empty)
    }

    /// What the GPU reads of `size` bytes of `resource` from `offset`.
    pub(crate) fn fetch(&mut self, resource: &ID3D12Resource, offset: u64, size: usize) -> windows::core::Result<Vec<u8>> {
        let back = self.committed(D3D12_HEAP_TYPE_READBACK, size as u64, D3D12_RESOURCE_STATE_COPY_DEST)?;
        // SAFETY: two live buffers, the range inside both.
        self.run(|list| unsafe { list.CopyBufferRegion(&back, 0, resource, offset, size as u64) })?;
        let mut data = std::ptr::null_mut();
        // SAFETY: the mapping holds `size` bytes until unmapped.
        unsafe {
            back.Map(0, None, Some(&mut data))?;
            let bytes = std::slice::from_raw_parts(data.cast::<u8>(), size).to_vec();
            back.Unmap(0, None);
            Ok(bytes)
        }
    }

    /// The GPU writes `bytes` at `offset` of `resource` (a copy).
    pub(crate) fn store(&mut self, resource: &ID3D12Resource, offset: u64, bytes: &[u8]) -> windows::core::Result<()> {
        let up = self.committed(D3D12_HEAP_TYPE_UPLOAD, bytes.len() as u64, D3D12_RESOURCE_STATE_GENERIC_READ)?;
        let mut data = std::ptr::null_mut();
        // SAFETY: the mapping holds the buffer's bytes until unmapped.
        unsafe {
            up.Map(0, None, Some(&mut data))?;
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), data.cast::<u8>(), bytes.len());
            up.Unmap(0, None);
        }
        // SAFETY: two live buffers, the range inside both.
        self.run(|list| unsafe { list.CopyBufferRegion(resource, offset, &up, 0, bytes.len() as u64) })
    }

    /// A compute shader stores, through a root unordered-access view at
    /// `gpu`, the sum of the buffer's first two words in its third.
    fn shade(&mut self, gpu: u64) -> windows::core::Result<()> {
        const SOURCE: &str = "#define RS \"UAV(u0)\"\nRWByteAddressBuffer b : register(u0);\n[RootSignature(RS)]\n[numthreads(1, 1, 1)]\nvoid main() { b.Store(8, b.Load(0) + b.Load(4)); }\n";
        let mut code: Option<ID3DBlob> = None;
        // SAFETY: the source and names live through the call; then the
        // blob's own bytes, which hold the root signature too.
        let (root, pso): (ID3D12RootSignature, ID3D12PipelineState) = unsafe {
            D3DCompile(SOURCE.as_ptr().cast(), SOURCE.len(), s!("inplace"), None, None, s!("main"), s!("cs_5_1"), 0, 0, &mut code, None)?;
            let code = code.ok_or_else(windows::core::Error::empty)?;
            let bytes = std::slice::from_raw_parts(code.GetBufferPointer().cast::<u8>(), code.GetBufferSize());
            let root: ID3D12RootSignature = self.device.CreateRootSignature(0, bytes)?;
            let pso = self.device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() },
                ..Default::default()
            })?;
            (root, pso)
        };
        // SAFETY: an open list of ours; the view names a live buffer.
        self.run(|list| unsafe {
            list.SetComputeRootSignature(&root);
            list.SetPipelineState(&pso);
            list.SetComputeRootUnorderedAccessView(0, gpu);
            list.Dispatch(1, 1, 1);
        })
    }

    /// Milliseconds the card takes to copy `bytes` of `from` into its own
    /// memory, the best of three.
    fn copy_ms(&mut self, from: &ID3D12Resource, bytes: u64) -> windows::core::Result<f64> {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut to: Option<ID3D12Resource> = None;
        // SAFETY: plain creation.
        unsafe {
            self.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &buffer_desc(bytes, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut to)?
        };
        let to = to.ok_or_else(windows::core::Error::empty)?;
        let mut best = f64::MAX;
        for _ in 0..3 {
            let started = std::time::Instant::now();
            // SAFETY: two live buffers of `bytes` bytes or more.
            self.run(|list| unsafe { list.CopyBufferRegion(&to, 0, from, 0, bytes) })?;
            best = best.min(started.elapsed().as_secs_f64() * 1000.0);
        }
        Ok(best)
    }
}

fn fill(at: *mut u8, len: usize, seed: u8) {
    for i in 0..len {
        // SAFETY: the caller's own committed memory of `len` bytes.
        unsafe { at.add(i).write((i as u8).wrapping_mul(31).wrapping_add(seed)) };
    }
}

fn same(at: *const u8, bytes: &[u8]) -> bool {
    // SAFETY: the caller's own committed memory of that length.
    unsafe { std::slice::from_raw_parts(at, bytes.len()) == bytes }
}

/// The process's working set in MB.
fn working_set_mb() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    let mut counters = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(windows_sys::Win32::System::Threading::GetCurrentProcess(), &mut counters, counters.cb) };
    counters.WorkingSetSize as u64 >> 20
}

/// What the probe found. The lines are the whole account; the flags are
/// what the stages build on.
#[derive(Default)]
pub(crate) struct Probe {
    pub(crate) lines: Vec<String>,
    /// A part of private, write-watched memory opens, a buffer in it shows
    /// the memory's bytes to the GPU, also those the CPU wrote afterwards.
    pub(crate) part_reads: bool,
    /// What the GPU writes there (a copy, and a shader through unordered
    /// access) the CPU reads at the memory's address.
    pub(crate) part_writes: bool,
    /// The same two for a committed section, through a view of it.
    pub(crate) section_reads: bool,
    pub(crate) section_writes: bool,
    /// The section's heap outlives the view: the GPU's write with no view
    /// mapped shows in a view mapped afterwards.
    pub(crate) section_outlives_views: bool,
    /// A section made with `SEC_RESERVE` (as `xmem` makes the page pool)
    /// was refused.
    pub(crate) reserved_section_refused: bool,
}

/// Tries the openings on memory of the probe's own, made the way `xmem`
/// makes title memory, with a queue of its own on `device`; `memory`
/// gives the card's memory account (`Host::video_memory`) where there is
/// one. Nothing of the title's is touched. `mb` is the size of the cost
/// measurement (0 leaves it out).
pub(crate) fn probe(device: &ID3D12Device, memory: &dyn Fn() -> Option<[u64; 4]>, mb: usize) -> Probe {
    let mut p = Probe::default();
    let mut rig = match Rig::new(device) {
        Ok(rig) => rig,
        Err(e) => {
            p.lines.push(format!("no queue of its own: {e}"));
            return p;
        }
    };
    let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS::default();
    // SAFETY: a plain query that fills our structure.
    let _ = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS, (&raw mut options).cast(), size_of_val(&options) as u32) };
    p.lines.push(format!(
        "the device: ID3D12Device3 {}, ID3D12Device13 {} (parts of an allocation); cross-adapter row-major textures {}; heap tier {}",
        device.cast::<ID3D12Device3>().is_ok(),
        device.cast::<ID3D12Device13>().is_ok(),
        options.CrossAdapterRowMajorTextureSupported.as_bool(),
        options.ResourceHeapTier.0
    ));
    // SAFETY: memory of the probe's own, made and released here; every
    // address used lies inside it.
    unsafe {
        private(&mut p, &mut rig);
        section(&mut p, &mut rig);
        opens(&mut p, &rig.device);
        if mb > 0 {
            cost(&mut p, &mut rig, memory, mb);
        }
    }
    p.lines.push(format!(
        "VERDICT: private memory in place: reads {}, writes {}; the page pool's section in place: reads {}, writes {}, whatever the views do {}; \
         a reserved section is refused {} (the pool must be made committed to be opened)",
        p.part_reads, p.part_writes, p.section_reads, p.section_writes, p.section_outlives_views, p.reserved_section_refused
    ));
    p
}

fn describe(heap: &ID3D12Heap) -> String {
    // SAFETY: a plain query.
    let d = unsafe { heap.GetDesc() };
    format!(
        "heap of {} KiB: type {} (4 = custom), CPU pages {} (3 = write-back), pool {} (1 = the PC's memory), alignment {}, flags {:#x} (0x1 shared, 0x20 cross-adapter, 0x200 write watch, 0x400 shader atomics)",
        d.SizeInBytes >> 10,
        d.Properties.Type.0,
        d.Properties.CPUPageProperty.0,
        d.Properties.MemoryPoolPreference.0,
        d.Alignment,
        d.Flags.0
    )
}

/// Private memory, reserved as `xmem` reserves the title's heaps
/// (committed, read-write, write-watched): a part of it opened.
unsafe fn private(p: &mut Probe, rig: &mut Rig) {
    const SIZE: usize = 64 * K64;
    // SAFETY (the whole function): the allocation below, `SIZE` bytes.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
        if base.is_null() {
            p.lines.push("private memory: none to try with".to_owned());
            return;
        }
        // The part: 16 pages from the 16th on.
        let (at, bytes) = (base.add(16 * K64), 16 * K64);
        let whole = open(&rig.device, From::Region(base as usize));
        p.lines.push(format!("private memory, the whole allocation (OpenExistingHeapFromAddress): {}", hr(&whole)));
        drop(whole);
        let opened = open(&rig.device, From::Part(at as usize, bytes));
        p.lines.push(format!("private memory, a part of it (OpenExistingHeapFromAddress1): {}", hr(&opened)));
        if let Ok(heap) = &opened {
            p.lines.push(format!("  {}", describe(heap)));
            let placed = place(&rig.device, heap, K64 as u64, 4 * K64 as u64);
            p.lines.push(format!("  a buffer placed in it (cross-adapter, unordered access): {}", hr(&placed)));
            if let Ok(buffer) = &placed {
                let memory = at.add(K64);
                fill(memory, 4 * K64, 1);
                let first = rig.fetch(buffer, 0, 4 * K64).is_ok_and(|got| same(memory, &got));
                fill(memory, 4 * K64, 77);
                let second = rig.fetch(buffer, 0, 4 * K64).is_ok_and(|got| same(memory, &got));
                p.part_reads = first && second;
                p.lines.push(format!("  the GPU reads the memory's bytes: {first}; and those the CPU wrote afterwards, with no call in between: {second}"));
                mem::ResetWriteWatch(base.cast(), SIZE);
                let new: Vec<u8> = (0..K64).map(|i| (i as u8) ^ 0x5a).collect();
                let copied = rig.store(buffer, 4096, &new).is_ok() && same(memory.add(4096), &new);
                let (mut found, mut count, mut granularity) = ([0usize; 64], 64usize, 0u32);
                let watched = mem::GetWriteWatch(0, base.cast(), SIZE, found.as_mut_ptr().cast(), &mut count, &mut granularity) == 0;
                memory.cast::<[u32; 3]>().write([40, 2, 0]);
                let shaded = rig.shade(buffer.GetGPUVirtualAddress());
                let shader = shaded.is_ok() && memory.cast::<[u32; 3]>().read()[2] == 42;
                p.part_writes = copied && shader;
                p.lines.push(format!(
                    "  the CPU reads at the memory's address what the GPU wrote: by a copy {copied}; by a shader through unordered access {shader} ({}); \
                     write watching saw {} of the copy's 16 pages{}",
                    hr(&shaded),
                    if watched { count } else { 0 },
                    if watched { "" } else { " (the asking failed)" }
                ));
            }
            // What the title can still do with the pages while the heap stands.
            let mut old = 0;
            let protect_in = mem::VirtualProtect(at.add(8 * K64).cast(), K64, mem::PAGE_READONLY, &mut old) != 0;
            if protect_in {
                mem::VirtualProtect(at.add(8 * K64).cast(), K64, mem::PAGE_READWRITE, &mut old);
            }
            let decommit_in = mem::VirtualFree(at.add(9 * K64).cast(), K64, mem::MEM_DECOMMIT) != 0;
            let decommit_out = mem::VirtualFree(base.add(40 * K64).cast(), K64, mem::MEM_DECOMMIT) != 0;
            p.lines.push(format!(
                "  with the heap standing, the title's own calls: read-only inside the part {protect_in}, decommit inside {decommit_in}, decommit outside {decommit_out} \
                 (false inside means the heap must go before the title frees or guards those pages)"
            ));
            drop(placed);
        }
        drop(opened);
        let freed = mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE) != 0;
        p.lines.push(format!("  released after the heap went: {freed}"));
    }
}

/// A section and a view of it in a placeholder, as `xmem` maps physical
/// pages: reserved (as it is made today) and committed.
unsafe fn section(p: &mut Probe, rig: &mut Rig) {
    const SIZE: usize = 32 * K64;
    // SAFETY (the whole function): the sections, placeholder and views
    // made below.
    unsafe {
        let process = windows_sys::Win32::System::Threading::GetCurrentProcess();
        let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        let reserved = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_RESERVE, 0, SIZE as u32, std::ptr::null());
        if !reserved.is_null() {
            let opened = open(&rig.device, From::Section(reserved as usize));
            p.reserved_section_refused = opened.is_err();
            p.lines.push(format!("a section made reserved, as the page pool is today (OpenExistingHeapFromFileMapping): {}", hr(&opened)));
            drop(opened);
            windows_sys::Win32::Foundation::CloseHandle(reserved);
        }
        let handle = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, SIZE as u32, std::ptr::null());
        let hole = mem::VirtualAlloc2(process, std::ptr::null(), SIZE, mem::MEM_RESERVE | mem::MEM_RESERVE_PLACEHOLDER, mem::PAGE_NOACCESS, std::ptr::null_mut(), 0).cast::<u8>();
        if handle.is_null() || hole.is_null() {
            p.lines.push("a committed section: none to try with".to_owned());
            return;
        }
        // Pages 4..12 of the section at the placeholder's start.
        mem::VirtualFree(hole.cast(), 8 * K64, mem::MEM_RELEASE | mem::MEM_PRESERVE_PLACEHOLDER);
        let view = mem::MapViewOfFile3(handle, process, hole.cast(), (4 * K64) as u64, 8 * K64, mem::MEM_REPLACE_PLACEHOLDER, mem::PAGE_READWRITE, std::ptr::null_mut(), 0);
        let opened = open(&rig.device, From::Section(handle as usize));
        p.lines.push(format!("a section made committed (OpenExistingHeapFromFileMapping): {}", hr(&opened)));
        let mut unmapped = false;
        if let (Ok(heap), false) = (&opened, view.Value.is_null()) {
            p.lines.push(format!("  {}", describe(heap)));
            // The section's page 5 is the view's second page.
            let placed = place(&rig.device, heap, 5 * K64 as u64, 2 * K64 as u64);
            p.lines.push(format!("  a buffer placed at the section's offset of a view's pages: {}", hr(&placed)));
            if let Ok(buffer) = &placed {
                let memory = hole.add(K64);
                fill(memory, 2 * K64, 3);
                p.section_reads = rig.fetch(buffer, 0, 2 * K64).is_ok_and(|got| same(memory, &got));
                let new: Vec<u8> = (0..K64).map(|i| (i as u8) ^ 0x33).collect();
                p.section_writes = rig.store(buffer, 0, &new).is_ok() && same(memory, &new);
                // The guard of `watch.rs`: the view read-only.
                let mut old = 0;
                let guarded = mem::VirtualProtect(memory.cast(), K64, mem::PAGE_READONLY, &mut old) != 0;
                let new: Vec<u8> = (0..K64).map(|i| (i as u8) ^ 0x44).collect();
                let through = rig.store(buffer, 0, &new).is_ok() && same(memory, &new);
                // The view goes; the GPU writes; another view shows it.
                unmapped = mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER) != 0;
                let new: Vec<u8> = (0..K64).map(|i| (i as u8) ^ 0x55).collect();
                let stored = rig.store(buffer, 0, &new).is_ok();
                let other = mem::MapViewOfFile(handle, mem::FILE_MAP_WRITE, 0, (5 * K64) as u32, K64);
                p.section_outlives_views = unmapped && stored && !other.Value.is_null() && same(other.Value.cast(), &new);
                p.lines.push(format!(
                    "  the GPU reads the view's bytes {}; the CPU reads through the view what the GPU wrote {}; the view made read-only under the heap {guarded}, \
                     and the GPU writes it all the same {through}; the view unmapped under the heap {unmapped}, the GPU's write then shows in a view mapped afterwards {}",
                    p.section_reads, p.section_writes, p.section_outlives_views
                ));
                if !other.Value.is_null() {
                    mem::UnmapViewOfFile(other);
                }
            }
        }
        drop(opened);
        if !unmapped && !view.Value.is_null() {
            mem::UnmapViewOfFile2(process, view, mem::MEM_PRESERVE_PLACEHOLDER);
        }
        windows_sys::Win32::Foundation::CloseHandle(handle);
        // The placeholder was split in two: each half is released.
        mem::VirtualFree(hole.cast(), 0, mem::MEM_RELEASE);
        mem::VirtualFree(hole.add(8 * K64).cast(), 0, mem::MEM_RELEASE);
    }
}

/// A host call's answer for the probe's lines: "ok", or the error it left
/// (87 is `ERROR_INVALID_PARAMETER`, what an open heap makes of it).
fn said(worked: bool) -> String {
    if worked {
        return "ok".to_owned();
    }
    // SAFETY: a plain read of this thread's last error, right after the call.
    let error = unsafe { windows_sys::Win32::Foundation::GetLastError() };
    format!("refused, error {error}")
}

/// Opens `runs` heaps of 64 KiB each from `at` (`Address1`), one by one: how
/// many opened, the mean and the longest open in microseconds, and the heaps.
fn open_runs(device: &ID3D12Device, at: usize, runs: usize) -> (usize, f64, f64, Vec<ID3D12Heap>) {
    let (mut sum, mut most, mut heaps) = (0.0f64, 0.0f64, Vec::new());
    for k in 0..runs {
        let started = std::time::Instant::now();
        let opened = open(device, From::Part(at + k * K64, K64));
        let us = started.elapsed().as_secs_f64() * 1e6;
        if let Ok(heap) = opened {
            sum += us;
            most = most.max(us);
            heaps.push(heap);
        }
    }
    let mean = if heaps.is_empty() { 0.0 } else { sum / heaps.len() as f64 };
    (heaps.len(), mean, most, heaps)
}

/// The shared-memory design's P0 questions (2026-11-26): what `Address1`
/// takes beside private memory, what one open of a 64 KiB run costs (a
/// window let go at a remap is opened again as such runs), and what the
/// title's `VirtualProtect`, `VirtualFree` and unmapping answer while a heap
/// stands on the pages, and after it went (`crate::pinned`: holders are let
/// go first, and a refusal right after is tried again).
unsafe fn opens(p: &mut Probe, device: &ID3D12Device) {
    const RUNS: usize = 32;
    const SIZE: usize = RUNS * K64;
    // SAFETY (the whole function): the allocation, sections and views made
    // below; every address used lies inside them.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), SIZE, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
        if !base.is_null() {
            let (n, mean, most, heaps) = open_runs(device, base as usize, RUNS);
            let mut old = 0;
            let protect = said(mem::VirtualProtect(base.add(K64).cast(), K64, mem::PAGE_READONLY, &mut old) != 0);
            let decommit = said(mem::VirtualFree(base.add(2 * K64).cast(), K64, mem::MEM_DECOMMIT) != 0);
            let release = said(mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE) != 0);
            drop(heaps);
            // The pages are let go a moment after the last reference.
            let started = std::time::Instant::now();
            let mut freed = release == "ok";
            while !freed && started.elapsed() < std::time::Duration::from_millis(100) {
                freed = mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE) != 0;
                if !freed {
                    std::thread::yield_now();
                }
            }
            p.lines.push(format!(
                "P0, private memory: {n} of {RUNS} runs of 64 KiB opened (Address1), {mean:.0} us each on average, {most:.0} us the longest; \
                 under the heaps: read-only {protect}, decommit {decommit}, release {release}; released after the heaps went: {freed} \
                 (in {:.2} ms)",
                started.elapsed().as_secs_f64() * 1e3
            ));
        }
        let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        let committed = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, 0, SIZE as u32, std::ptr::null());
        if !committed.is_null() {
            let view = mem::MapViewOfFile(committed, mem::FILE_MAP_WRITE, 0, 0, SIZE);
            if !view.Value.is_null() {
                let (n, mean, most, heaps) = open_runs(device, view.Value as usize, RUNS);
                let mut old = 0;
                let protect = said(mem::VirtualProtect(view.Value.cast::<u8>().add(K64).cast(), K64, mem::PAGE_READONLY, &mut old) != 0);
                let unmap = said(mem::UnmapViewOfFile(view) != 0);
                let unmapped = unmap == "ok";
                drop(heaps);
                let after = if unmapped { "unmapped already".to_owned() } else { said(mem::UnmapViewOfFile(view) != 0) };
                p.lines.push(format!(
                    "P0, a view of a committed section: {n} of {RUNS} runs opened, {mean:.0} us each, {most:.0} us the longest; \
                     under the heaps: read-only {protect}, unmap {unmap}; unmap after the heaps went: {after}"
                ));
            }
            windows_sys::Win32::Foundation::CloseHandle(committed);
        }
        // What `VICTORY_STRETCH` opens: our own view of the page pool's
        // section, made reserved, whose pages the runtime committed.
        let reserved = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_RESERVE, 0, SIZE as u32, std::ptr::null());
        if !reserved.is_null() {
            let view = mem::MapViewOfFile(reserved, mem::FILE_MAP_WRITE, 0, 0, SIZE);
            if !view.Value.is_null() {
                let committed = !mem::VirtualAlloc(view.Value, SIZE / 2, mem::MEM_COMMIT, mem::PAGE_READWRITE).is_null();
                let (n, mean, most, heaps) = open_runs(device, view.Value as usize, RUNS / 2);
                let uncommitted = hr(&open(device, From::Part(view.Value as usize + SIZE / 2, K64)));
                drop(heaps);
                mem::UnmapViewOfFile(view);
                p.lines.push(format!(
                    "P0, our view of a reserved section, half of it committed ({committed}): {n} of {} committed runs opened, {mean:.0} us each, \
                     {most:.0} us the longest; a run not committed: {uncommitted}",
                    RUNS / 2
                ));
            }
            windows_sys::Win32::Foundation::CloseHandle(reserved);
        }
    }
}

/// What opening costs, on `mb` MB each of private memory never touched
/// and of a committed section never touched: the time, the working set,
/// the card's account of the PC's memory shared with it; and how fast the
/// card copies out of such a heap against a shared buffer of today's kind.
unsafe fn cost(p: &mut Probe, rig: &mut Rig, memory: &dyn Fn() -> Option<[u64; 4]>, mb: usize) {
    let bytes = mb << 20;
    let shared = || memory().map_or(0, |m| m[3] >> 20);
    let ms = |speed: Option<f64>| speed.map_or("?".to_owned(), |ms| format!("{ms:.1}"));
    // SAFETY (the whole function): the allocation and the section below.
    unsafe {
        let base = mem::VirtualAlloc(std::ptr::null(), bytes, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
        if !base.is_null() {
            let (set, account, started) = (working_set_mb(), shared(), std::time::Instant::now());
            let opened = open(&rig.device, From::Part(base as usize, bytes));
            let took = started.elapsed().as_secs_f64() * 1000.0;
            let placed = opened.as_ref().ok().and_then(|heap| place(&rig.device, heap, 0, bytes as u64).ok());
            let speed = placed.as_ref().and_then(|buffer| rig.copy_ms(buffer, bytes as u64).ok());
            p.lines.push(format!(
                "cost, {mb} MB of private memory never touched: {}; opened in {took:.1} ms; working set {set} -> {} MB; shared with the card {account} -> {} MB; \
                 the card copies it out in {} ms",
                hr(&opened),
                working_set_mb(),
                shared(),
                ms(speed)
            ));
            drop((placed, opened));
            mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
        }
        let invalid = windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        let handle = mem::CreateFileMappingW(invalid, std::ptr::null(), mem::PAGE_READWRITE | mem::SEC_COMMIT, (bytes as u64 >> 32) as u32, bytes as u32, std::ptr::null());
        if !handle.is_null() {
            let (set, account, started) = (working_set_mb(), shared(), std::time::Instant::now());
            let opened = open(&rig.device, From::Section(handle as usize));
            let took = started.elapsed().as_secs_f64() * 1000.0;
            let (set_opened, account_opened) = (working_set_mb(), shared());
            let placed = opened.as_ref().ok().and_then(|heap| place(&rig.device, heap, 0, bytes as u64).ok());
            let speed = placed.as_ref().and_then(|buffer| rig.copy_ms(buffer, bytes as u64).ok());
            p.lines.push(format!(
                "cost, {mb} MB of a committed section never touched: {}; opened in {took:.1} ms; working set {set} -> {set_opened} -> after the card read all of it {} MB; \
                 shared with the card {account} -> {account_opened} -> {} MB; the card copies it out in {} ms",
                hr(&opened),
                working_set_mb(),
                shared(),
                ms(speed)
            ));
            drop((placed, opened));
            windows_sys::Win32::Foundation::CloseHandle(handle);
        }
        // Today's kind of host copy, for the comparison.
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let mut buffer: Option<ID3D12Resource> = None;
        let made = rig.device.CreateCommittedResource(
            &heap,
            D3D12_HEAP_FLAG_NONE,
            &buffer_desc(bytes as u64, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS),
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buffer,
        );
        if let (Ok(()), Some(buffer)) = (made, buffer) {
            let speed = rig.copy_ms(&buffer, bytes as u64).ok();
            p.lines.push(format!("cost, for comparison: the card copies {mb} MB out of a shared buffer of today's kind in {} ms", ms(speed)));
        }
    }
}

// The census: which of the title memory that has host copies today could
// be opened, and by which opening.

/// Counts and bytes by kind, in the order of [`KINDS`].
#[derive(Default, Clone, Copy)]
struct Tally([(u64, u64); 6]);

const KINDS: [&str; 6] = [
    "private, committed whole (a part can be opened)",
    "view memory, one run of a section (one placed buffer)",
    "view memory, scattered pages",
    "view memory with unmapped pages",
    "private but not committed whole, or guarded",
    "other",
];

fn kind_of(at: usize, len: usize, known: &mut Vec<(usize, usize)>) -> usize {
    match cover(at, len) {
        Cover::Run(..) => return 1,
        Cover::Scattered => return 2,
        Cover::Holes => return 3,
        Cover::None => {}
    }
    let end = at + len;
    if known.iter().any(|&(from, to)| from <= at && end <= to) {
        return 0;
    }
    // SAFETY: plain data filled in by the query.
    let mut info: mem::MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: a valid out pointer of the right size.
    let n = unsafe { mem::VirtualQuery(at as *const c_void, &mut info, size_of_val(&info)) };
    if n == 0 {
        return 5;
    }
    let reach = (info.BaseAddress as usize).saturating_add(info.RegionSize);
    if info.Type == mem::MEM_PRIVATE && info.State == mem::MEM_COMMIT && info.Protect == mem::PAGE_READWRITE {
        known.push((info.BaseAddress as usize, reach));
        return if reach >= end { 0 } else { 4 };
    }
    match info.Type {
        mem::MEM_PRIVATE => 4,
        mem::MEM_MAPPED => 3,
        _ => 5,
    }
}

/// The census lines for `spans` (start, bytes, whether a window outside
/// buffers).
fn census_of(spans: &[(u64, u64, bool)]) -> Vec<String> {
    let mut known = Vec::new();
    let (mut buffers, mut windows) = (Tally::default(), Tally::default());
    for &(start, len, window) in spans {
        let kind = kind_of(start as usize, len as usize, &mut known);
        let tally = if window { &mut windows } else { &mut buffers };
        tally.0[kind].0 += 1;
        tally.0[kind].1 += len;
    }
    let mut lines = Vec::new();
    for (name, tally) in [("title buffers", buffers), ("windows outside buffers", windows)] {
        let all = tally.0.iter().fold((0, 0), |a, b| (a.0 + b.0, a.1 + b.1));
        lines.push(format!("census, {name}: {} of {} MB", all.0, all.1 >> 20));
        for (kind, &(n, bytes)) in KINDS.iter().zip(&tally.0) {
            if n > 0 {
                lines.push(format!("census,   {kind}: {n} of {} MB", bytes >> 20));
            }
        }
    }
    let v = views();
    let (count, bytes) = (v.views.len(), v.views.values().map(|view| view.0 as u64).sum::<u64>());
    let pages = v.views.values().filter(|view| view.0 == K64).count();
    let big = v.views.values().map(|view| view.0).max().unwrap_or(0);
    lines.push(format!(
        "census, the title's views of physical pages: {count} of {} MB; {pages} of them one 64 KiB page; the longest {} MB",
        bytes >> 20,
        big >> 20
    ));
    for &(_, bytes, committed) in &v.sections {
        lines.push(format!(
            "census, a section of {} MB, {}",
            bytes >> 20,
            if committed { "committed: it can be opened as one heap" } else { "reserved: refused as a heap until it is made with SEC_COMMIT" }
        ));
    }
    lines
}

/// With [`probe_level`] 2: one part of the title's own private memory
/// (the start of the biggest such title buffer, 4 MiB at most) is opened
/// for a moment, a buffer placed, 64 KiB read by the GPU and compared
/// with what the CPU reads there (the title may be writing it meanwhile:
/// the count of equal bytes is given), and all of it released. While the
/// heap stands (milliseconds) a `VirtualFree` of the title's on those
/// pages would fail.
fn real_part(spans: &[(u64, u64, bool)]) -> Vec<String> {
    let Some(host) = crate::host::host() else {
        return Vec::new();
    };
    let mut known = Vec::new();
    let found = spans
        .iter()
        .filter(|s| !s.2 && s.1 >= 2 * K64 as u64)
        .filter(|s| kind_of(s.0 as usize, s.1 as usize, &mut known) == 0)
        .max_by_key(|s| s.1);
    let Some(&(start, len, _)) = found else {
        return vec!["the title's memory: no title buffer in private, committed memory to try".to_owned()];
    };
    let at = (start as usize).next_multiple_of(K64);
    let bytes = ((start + len) as usize).saturating_sub(at).min(4 << 20) & !(K64 - 1);
    if bytes == 0 || !private_whole(at, bytes) {
        return vec!["the title's memory: the buffer found holds no whole 64 KiB page that is still committed".to_owned()];
    }
    let mut lines = Vec::new();
    let (set, started) = (working_set_mb(), std::time::Instant::now());
    let opened = open(&host.device, From::Part(at, bytes));
    lines.push(format!(
        "the title's memory, {} KiB at {at:#x} (of the title buffer {start:#x}+{len:#x}): {}; in {:.1} ms; working set {set} -> {} MB",
        bytes >> 10,
        hr(&opened),
        started.elapsed().as_secs_f64() * 1000.0,
        working_set_mb()
    ));
    if let Ok(heap) = &opened {
        let placed = place(&host.device, heap, 0, bytes as u64);
        lines.push(format!("  a buffer placed over it: {}", hr(&placed)));
        if let (Ok(buffer), Ok(mut rig)) = (&placed, Rig::new(&host.device)) {
            let mut before = vec![0u8; K64];
            crate::host::copy_mapped(before.as_mut_ptr(), at as *const u8, K64, false);
            let got = rig.fetch(buffer, 0, K64);
            let mut after = vec![0u8; K64];
            crate::host::copy_mapped(after.as_mut_ptr(), at as *const u8, K64, false);
            match got {
                Ok(got) => {
                    let equal = (0..K64).filter(|&i| got[i] == before[i] || got[i] == after[i]).count();
                    let zeros = got.iter().filter(|&&b| b == 0).count();
                    lines.push(format!(
                        "  the GPU read 64 KiB of the title's own bytes: {equal} of {K64} equal to what the CPU read just before or just after ({zeros} of them zero)"
                    ));
                }
                Err(e) => lines.push(format!("  the GPU's read failed: {e}")),
            }
        }
    }
    lines
}

/// Called once a second by the thread that submits, before a submission
/// (`host::sweep`): with [`probe_level`], the probe at the first call, the
/// census (on a thread of its own: it asks Windows about every copy) 30
/// and 150 seconds later.
pub(crate) fn tick() {
    if level() > 0 || stretch_on() || in_place_on() {
        say();
    }
    if probe_level() == 0 {
        return;
    }
    static STARTED: AtomicU64 = AtomicU64::new(0);
    static DONE: AtomicU64 = AtomicU64::new(0);
    let now = crate::host::now_ms().max(1);
    let started = match STARTED.compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed) {
        Ok(_) => {
            let Some(host) = crate::host::host() else {
                return;
            };
            let mb = std::env::var("VICTORY_INPLACE_PROBE_MB").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(64usize);
            let took = std::time::Instant::now();
            let probe = probe(&host.device, &|| host.video_memory(), mb.min(1024));
            for line in &probe.lines {
                tracing::info!("in place probe: {line}");
            }
            tracing::info!("in place probe: took {:.0} ms", took.elapsed().as_secs_f64() * 1000.0);
            now
        }
        Err(started) => started,
    };
    let due = match DONE.load(Ordering::Relaxed) {
        0 => now >= started + 30_000,
        1 => now >= started + 150_000,
        _ => false,
    };
    if due {
        let which = DONE.fetch_add(1, Ordering::Relaxed);
        std::thread::spawn(move || {
            let spans = crate::shadow::spans();
            for line in census_of(&spans) {
                tracing::info!("in place {line}");
            }
            if which == 0 && probe_level() >= 2 {
                for line in real_part(&spans) {
                    tracing::info!("in place probe: {line}");
                }
            }
        });
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn copy_without_aliases_stays_inline_even_when_other_pages_are_aliased() {
        let at = 4 * K64;
        let mut v = Views {
            views: BTreeMap::from([(at, (K64, 7, 0))]),
            pages: BTreeMap::from([((7, 0), vec![at])]),
            pages_twice: 0,
            sections: Vec::new(), whole: Vec::new(),
        };
        for twice in [0, 1] {
            v.pages_twice = twice;
            #[cfg(feature = "diagnostics")]
            let allocations = crate::copystat::test_allocations();
            for _ in 0..128 {
                assert_eq!(write_aliases_in(&v, at + 8, 16), crate::refresh_ranges::Ranges::One((at + 8, at + 24)));
                assert_eq!(write_aliases_in(&v, 2 * K64, 16), crate::refresh_ranges::Ranges::One((2 * K64, 2 * K64 + 16)));
            }
            #[cfg(feature = "diagnostics")]
            assert_eq!(crate::copystat::test_allocations(), allocations);
        }
    }

    #[test]
    fn copy_aliases_include_every_view_and_clip_partial_pages() {
        let (a, b, c) = (4 * K64, 16 * K64, 32 * K64);
        let many: Vec<_> = (0..crate::watch::MANY_VIEWS + 2).map(|i| (64 + i) * K64).collect();
        let mut second = vec![a + K64, c];
        second.extend(many.iter().copied());
        let v = Views {
            views: BTreeMap::from([(a, (2 * K64, 7, 3 * K64 as u64))]),
            pages: BTreeMap::from([((7, 3 * K64 as u64), vec![a, b]), ((7, 4 * K64 as u64), second)]),
            pages_twice: 2,
            sections: Vec::new(),
            whole: Vec::new(),
        };
        let aliases = write_aliases_in(&v, a + K64 - 8, 16);
        let ranges = aliases.as_slice();
        assert!(ranges.contains(&(a + K64 - 8, a + K64 + 8)));
        assert!(ranges.contains(&(b + K64 - 8, b + K64)));
        assert!(ranges.contains(&(c, c + 8)));
        for other in many { assert!(ranges.contains(&(other, other + 8))); }
        assert!(write_aliases_in(&v, a, 0).is_empty());
        assert_eq!(write_aliases_in(&v, usize::MAX - 8, 16).as_slice(), [(usize::MAX - 8, usize::MAX)]);
    }

    #[test]
    fn copy_aliases_cross_view_boundaries_and_unmapped_gaps() {
        let (a, b, c) = (4 * K64, 16 * K64, 32 * K64);
        let v = Views {
            views: BTreeMap::from([
                (a, (K64, 7, 3 * K64 as u64)),
                (a + K64, (K64, 8, 9 * K64 as u64)),
                (a + 3 * K64, (K64, 7, 3 * K64 as u64)),
            ]),
            pages: BTreeMap::from([
                ((7, 3 * K64 as u64), vec![a, b, a + 3 * K64]),
                ((8, 9 * K64 as u64), vec![a + K64, c]),
            ]),
            pages_twice: 2,
            sections: Vec::new(),
            whole: Vec::new(),
        };
        assert_eq!(write_aliases_in(&v, a + K64 - 8, 16).as_slice(), [
            (a + K64 - 8, a + K64 + 8),
            (a + 4 * K64 - 8, a + 4 * K64),
            (b + K64 - 8, b + K64),
            (c, c + 8),
        ]);
        assert_eq!(write_aliases_in(&v, a + 2 * K64 + 8, K64).as_slice(), [
            (a, a + 8), (a + 2 * K64 + 8, a + 3 * K64 + 8), (b, b + 8),
        ]);
        assert_eq!(write_aliases_in(&v, 2 * K64, 8).as_slice(), [(2 * K64, 2 * K64 + 8)]);
    }

    /// Views that follow one another in memory and in their section make a
    /// stretch; a gap in either ends it (Belobug/VIctory-Belobug-AMD
    /// 0434b3ac).
    #[test]
    fn a_stretch_is_views_that_follow_in_memory_and_in_the_section() {
        // Addresses nothing has, a gigabyte of their own: only the record
        // is asked.
        let base = 0x7a40_0000_0000usize;
        let (section, other) = (0x51, 0x52);
        for k in 0..3 {
            title_memory_view(base + k * K64, K64, section, (k * K64) as u64);
        }
        // Next in memory, not in the section.
        title_memory_view(base + 3 * K64, K64, section, (9 * K64) as u64);
        // Next in the section's offsets, of another section.
        title_memory_view(base + 4 * K64, K64, other, (10 * K64) as u64);
        let reach = 1 << 30;
        assert_eq!(stretch(base + K64 + 8, base + K64 + 16, reach), Some((base, base + 3 * K64, section, 0)));
        assert_eq!(
            stretch(base + 3 * K64, base + 3 * K64 + 1, reach),
            Some((base + 3 * K64, base + 4 * K64, section, (9 * K64) as u64))
        );
        // Across the gap: no stretch holds it.
        assert_eq!(stretch(base + 2 * K64, base + 3 * K64 + 1, reach), None);
        // Outside every view.
        assert_eq!(stretch(base + 6 * K64, base + 6 * K64 + 1, reach), None);
        // Within the reach only.
        assert_eq!(stretch(base + K64, base + K64 + 1, K64), Some((base + K64, base + 2 * K64, section, K64 as u64)));
        views_gone(base, 5 * K64);
        assert_eq!(stretch(base, base + 1, reach), None);
    }

    /// Views as the runtime tells them: a range inside one view, or over
    /// views that continue each other in one section, is one run; over
    /// views from elsewhere it is scattered; over a gap it has holes.
    #[test]
    fn the_views_say_how_much_of_a_range_is_there() {
        const K64: usize = 64 << 10;
        // Addresses nothing has: only the record is asked.
        let at = 0x7ff1_0000_0000_usize;
        for (block, blocks) in [(0, 1), (1, 1), (4, 2)] {
            super::title_memory_view(at + block * K64, blocks * K64, 7, 0);
        }
        let shown = |from: usize, len: usize| super::shown_bytes(at + from, len);
        assert_eq!(shown(0, 8 * K64), Some(4 * K64 as u64));
        assert_eq!(shown(100, K64), Some(K64 as u64));
        assert_eq!(shown(K64 + 100, 2 * K64), Some(K64 as u64 - 100));
        assert_eq!(shown(5 * K64 + 1, 10), Some(10));
        assert_eq!(shown(2 * K64, 2 * K64), None);
        assert_eq!(shown(6 * K64, 2 * K64), None);
        // The same as runs: views that touch are one, cut to the range.
        let runs = |from: usize, len: usize| super::shown_runs(at + from, len);
        assert_eq!(runs(0, 8 * K64), vec![(at, 2 * K64), (at + 4 * K64, 2 * K64)]);
        assert_eq!(runs(100, K64), vec![(at + 100, K64)]);
        assert_eq!(runs(5 * K64 + 1, 10), vec![(at + 5 * K64 + 1, 10)]);
        assert_eq!(runs(2 * K64, 2 * K64), vec![]);
        super::views_gone(at + K64, K64);
        assert_eq!(shown(0, 2 * K64), Some(K64 as u64));
        assert_eq!(runs(0, 2 * K64), vec![(at, K64)]);
        super::views_gone(at, 8 * K64);
        assert_eq!(shown(0, 8 * K64), None);
    }

    #[test]
    fn views_say_what_one_placed_buffer_could_show() {
        let mut views = BTreeMap::new();
        let at = 0x7_0000_0000usize;
        views.insert(at, (4 * K64, 9, 16 * K64 as u64));
        // Continues the first in the section.
        views.insert(at + 4 * K64, (2 * K64, 9, 20 * K64 as u64));
        // Follows in address, from elsewhere in the section.
        views.insert(at + 6 * K64, (K64, 9, 3 * K64 as u64));
        // After a gap of one page.
        views.insert(at + 8 * K64, (K64, 9, 4 * K64 as u64));
        assert_eq!(cover_in(&views, at + K64, 2 * K64), Cover::Run(9, 17 * K64 as u64));
        assert_eq!(cover_in(&views, at + K64, 5 * K64), Cover::Run(9, 17 * K64 as u64));
        assert_eq!(cover_in(&views, at, 7 * K64), Cover::Scattered);
        assert_eq!(cover_in(&views, at + 6 * K64, 3 * K64), Cover::Holes);
        assert_eq!(cover_in(&views, at + 7 * K64, K64), Cover::None);
        assert_eq!(cover_in(&views, at - K64, 2 * K64), Cover::None);
    }

    /// The stretch around a run: views on both sides that follow in memory
    /// and in the section, up to a view from elsewhere or a gap.
    #[test]
    fn a_stretch_is_the_views_around_a_run_that_follow_in_the_section() {
        let mut views = BTreeMap::new();
        let at = 0x7_2000_0000usize;
        // From elsewhere in the section, just below.
        views.insert(at - K64, (K64, 9, 40 * K64 as u64));
        for (k, n) in [(0usize, 2usize), (2, 3), (5, 1)] {
            views.insert(at + k * K64, (n * K64, 9, ((10 + k) * K64) as u64));
        }
        // Next in memory, of another section; then a gap.
        views.insert(at + 6 * K64, (K64, 8, 16 * K64 as u64));
        views.insert(at + 8 * K64, (K64, 9, 18 * K64 as u64));
        let whole = Some((at, 6 * K64, 9, 10 * K64 as u64));
        assert_eq!(stretch_in(&views, at + 3 * K64 + 5, 10), whole);
        assert_eq!(stretch_in(&views, at, 6 * K64), whole);
        assert_eq!(stretch_in(&views, at + 5 * K64, 2 * K64), None, "into the other section");
        assert_eq!(stretch_in(&views, at + 6 * K64, K64), Some((at + 6 * K64, K64, 8, 16 * K64 as u64)));
        assert_eq!(stretch_in(&views, at + 7 * K64, K64), None, "the gap");
    }

    /// What the runtime forgets when memory is mapped anew.
    #[test]
    fn remapped_memory_forgets_its_views() {
        let at = 0x7_4000_0000usize;
        title_memory_view(at, 4 * K64, 77, 0);
        title_memory_view(at + 4 * K64, K64, 77, 4 * K64 as u64);
        assert_eq!(cover(at, 5 * K64), Cover::Run(77, 0));
        // One page inside the first view goes: the whole view is forgotten
        // (the runtime maps and tells again what stays of it).
        views_gone(at + K64, K64);
        assert_eq!(cover(at, K64), Cover::None);
        assert_eq!(cover(at + 4 * K64, K64), Cover::Run(77, 4 * K64 as u64));
        views_gone(at + 4 * K64, K64);
        assert_eq!(cover(at + 4 * K64, K64), Cover::None);
    }

    /// What shaders wrote in place is noted where every answer about the
    /// pages comes from (#2112's `landed`): a copy of the same bytes that
    /// took them before the landing takes them again; pages outside the
    /// range are not noted.
    #[test]
    fn writes_in_place_are_noted_for_the_other_copies() {
        // SAFETY: an allocation of the test's own.
        unsafe {
            let base = mem::VirtualAlloc(std::ptr::null(), 4 * K64, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE) as usize;
            assert_ne!(base, 0);
            let end = base + 4 * K64;
            // A copy takes the memory: the kernel is asked, and its bits reset.
            let (taken, _) = crate::watch::writes(base, end, false).expect("write-watched");
            landed(&[(base + K64 + 8, base + K64 + 24)]);
            let (_, written) = crate::watch::writes(base, end, false).expect("write-watched");
            let page = |at: usize| (at / crate::watch::PAGE, at);
            let noted = |at: usize| written.iter().any(|&(p, w)| p == page(at).0 && w > taken);
            assert!(noted(base + K64), "the page written in place is noted after the copy took it: {written:?}");
            assert!(!noted(base) && !noted(base + 2 * K64), "pages beside it are not: {written:?}");
            mem::VirtualFree(base as *mut c_void, 0, mem::MEM_RELEASE);
        }
    }

    /// Only private memory committed whole, read-write, is taken for a part.
    #[test]
    fn only_private_memory_committed_whole_is_a_part() {
        // SAFETY: an allocation of the test's own.
        unsafe {
            let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE, mem::PAGE_NOACCESS).cast::<u8>();
            assert!(!base.is_null());
            assert!(!private_whole(base as usize, K64), "reserved only");
            mem::VirtualAlloc(base.cast(), 4 * K64, mem::MEM_COMMIT, mem::PAGE_READWRITE);
            assert!(private_whole(base as usize, 4 * K64));
            assert!(private_whole(base as usize + K64, 2 * K64));
            assert!(!private_whole(base as usize, 5 * K64), "reaches into the reserved half");
            let mut old = 0;
            mem::VirtualProtect(base.cast(), K64, mem::PAGE_READONLY, &mut old);
            assert!(!private_whole(base as usize, 2 * K64), "a guarded page");
            mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
        }
    }

    pub(crate) fn warp() -> Option<ID3D12Device> {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::*;
        // SAFETY: plain DXGI queries and device creation on the software
        // adapter; a card is never opened.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().ok()?;
            let desc = adapter.cast::<IDXGIAdapter1>().ok()?.GetDesc1().ok()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
                return None;
            }
            let mut device: Option<ID3D12Device> = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            device
        }
    }

    /// The probe, whole, on the software adapter: the same calls the card
    /// gets. The runtime's and the kernel's rules hold there; the card's
    /// driver is what a run with `VICTORY_INPLACE_PROBE=1` adds.
    #[test]
    fn warp_probe_opens_title_like_memory_and_the_gpu_sees_its_bytes() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = warp() else { return };
        if device.cast::<ID3D12Device13>().is_err() {
            eprintln!("no ID3D12Device13 here: parts of an allocation cannot be opened");
            return;
        }
        let probe = probe(&device, &|| None, 4);
        for line in &probe.lines {
            eprintln!("in place probe: {line}");
        }
        assert!(probe.part_reads, "the GPU reads private memory in place");
        assert!(probe.part_writes, "GPU writes land in private memory");
        assert!(probe.section_reads && probe.section_writes, "a committed section in place");
        assert!(probe.section_outlives_views, "the section's heap does not depend on views");
        assert!(probe.reserved_section_refused, "a reserved section is refused");
    }

    /// The first hardware adapter's device (none on a machine with no card).
    fn card() -> Option<ID3D12Device> {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::*;
        // SAFETY: plain DXGI queries and device creation.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            (0..8).find_map(|i| {
                let adapter: IDXGIAdapter1 = factory.EnumAdapters1(i).ok()?;
                let desc = adapter.GetDesc1().ok()?;
                if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
                    return None;
                }
                let mut device: Option<ID3D12Device> = None;
                D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
                device
            })
        }
    }

    /// P0's probe on the card itself, for a second, outside the game (see
    /// [`probe_level`]). Ignored: run it by hand, only when nothing else uses
    /// the card. It asserts nothing: the lines are the result.
    #[test]
    #[ignore = "opens the card: run by hand (VICTORY_INPLACE_PROBE's docs)"]
    fn card_probe() {
        let Some(device) = card() else {
            eprintln!("no hardware adapter");
            return;
        };
        if device.cast::<ID3D12Device13>().is_err() {
            eprintln!("no ID3D12Device13 on the inbox runtime: run VICTORY_INPLACE_PROBE=1 in the game instead");
        }
        let started = std::time::Instant::now();
        let probe = probe(&device, &|| None, 64);
        for line in &probe.lines {
            eprintln!("in place probe (card): {line}");
        }
        eprintln!("in place probe (card): took {:.0} ms", started.elapsed().as_secs_f64() * 1e3);
    }

    /// Stage 1's own call on the software adapter: a title buffer that
    /// begins and ends off the 64 KiB lines is placed over its pages, the
    /// GPU reads the buffer's bytes at the offset the views use, and its
    /// write lands at the title's address. Memory that is not committed
    /// whole is turned down without asking the host.
    #[test]
    fn warp_a_title_buffer_in_place_shows_its_bytes_at_its_offset() {
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = warp() else { return };
        if device.cast::<ID3D12Device13>().is_err() {
            return;
        }
        // SAFETY: an allocation of the test's own.
        unsafe {
            let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE).cast::<u8>();
            let (start, len) = (base as u64 + K64 as u64 + 0x1230, 2 * K64 as u64 + 5);
            let placed = place_part(&device, start, len).unwrap_or_else(|e| panic!("not placed: {e:?}"));
            assert_eq!(placed.bias, 0x1230);
            assert_eq!(placed.gpu, placed.buffer.GetGPUVirtualAddress() + 0x1230);
            assert_eq!(placed.buffer.GetDesc().Width, 3 * K64 as u64, "the pages that hold the buffer");
            let mut rig = Rig::new(&device).unwrap();
            fill(start as *mut u8, len as usize, 7);
            let got = rig.fetch(&placed.buffer, placed.bias, len as usize).unwrap();
            assert!(same(start as *const u8, &got), "the GPU reads the title buffer's bytes");
            rig.store(&placed.buffer, placed.bias + 16, &[0xa5; 64]).unwrap();
            assert!(same((start + 16) as *const u8, &[0xa5; 64]), "the GPU's write is at the title's address");
            drop(placed);
            // Half of it decommitted: turned down, the host not asked.
            // The heap lets go of the pages a moment after its last
            // reference, if the adapter is busy with other tests' work.
            let gone = (0..500).any(|_| {
                let done = mem::VirtualFree(base.add(2 * K64).cast(), K64, mem::MEM_DECOMMIT) != 0;
                if !done {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                done
            });
            assert!(gone, "the heap keeps the pages");
            assert!(matches!(place_part(&device, start, len), Err(None)));
            mem::VirtualFree(base.cast(), 0, mem::MEM_RELEASE);
        }
    }

    /// The census names each kind of memory.
    #[test]
    fn census_tells_private_memory_from_views() {
        // SAFETY: an allocation of the test's own.
        unsafe {
            let base = mem::VirtualAlloc(std::ptr::null(), 8 * K64, mem::MEM_RESERVE | mem::MEM_COMMIT, mem::PAGE_READWRITE) as u64;
            let view = 0x7_8000_0000u64;
            title_memory_view(view as usize, 2 * K64, 5, 0);
            title_memory_view(view as usize + 2 * K64, K64, 5, 9 * K64 as u64);
            let lines = census_of(&[(base, 2 * K64 as u64, false), (base + 4 * K64 as u64, K64 as u64, true), (view, K64 as u64, true), (view, 3 * K64 as u64, false)]);
            let text = lines.join("\n");
            assert!(text.contains("census, title buffers: 2 of"), "{text}");
            assert!(text.contains("census,   private, committed whole (a part can be opened): 1 of"), "{text}");
            assert!(text.contains("census,   view memory, scattered pages: 1 of"), "{text}");
            assert!(text.contains("census,   view memory, one run of a section (one placed buffer): 1 of"), "{text}");
            views_gone(view as usize, 3 * K64);
            mem::VirtualFree(base as *mut c_void, 0, mem::MEM_RELEASE);
        }
    }
}
