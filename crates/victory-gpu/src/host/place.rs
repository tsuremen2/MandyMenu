//! The title's buffer copies, done on the card at their place in the list
//! (`VICTORY_COPIES_IN_PLACE`, on by default; `0`: all at submission, on the
//! CPU, as before).
//!
//! A buffer copy was done in title memory when its list was submitted, before
//! any draw of the submission ran, and the host copies refreshed after it.
//! That is another order than the list's: draws ahead of the copy read what
//! it put; of two copies to the same bytes with a draw behind each, both
//! draws read the second; a source that a dispatch of the same submission
//! writes first was read as it was before it; and a destination the
//! submissions in the air still read changed under them (where its host copy
//! has one side only, `crate::shadow::card_all`).
//!
//! Now the list copies, in the destination's host copy: out of the source's
//! host copy where shaders write that one, else out of upload memory of the
//! list that takes the source's bytes when the list is submitted (a source
//! shaders never wrote is the title's CPU's, or a copy's put there earlier in
//! the submission). What is written there is a shader's write from then on:
//! the bytes are declared, and what the card made of them is put into title
//! memory before the title is told of the submission.
//!
//! Title memory takes the copy at submission as well, as it did: fills of
//! upload memory, textures and host copies that lie over the same bytes read
//! it there. The reference of the destination's host copy takes the same
//! bytes ([`Shadow::placed_copy`]), so what the landing finds is what the card
//! made of them afterwards (a counter copied to zero and counted up; a source
//! that a shader wrote in between), and nothing is sent up over it. Where
//! flights in the air may write the source or the destination this is left to
//! the landing: what they wrote is not in title memory yet, and what they
//! will put there must not stand over this copy's bytes. If a step of the
//! submission reads the destination on the CPU, it waits for them instead
//! ([`Placed::waits`]).
//!
//! Copies to memory that has no host copy yet are done as before: nothing on
//! the card has read or written it. So are those of more than 8 MiB out of
//! memory shaders do not write (streaming).

use super::*;
use crate::shadow::Shadow;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_COPIES_IN_PLACE").is_none_or(|v| v != "0"))
}

/// The most bytes copied out of memory shaders do not write.
const MOST: usize = 8 << 20;

/// Since the last frame-rate line: copies at their place, their bytes, those
/// out of a host copy, and texture copies out of one.
pub(super) static STATS: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the CPU does at submission for a copy at its place in a list.
pub(super) struct Placed {
    pub(super) dst: usize,
    pub(super) src: usize,
    pub(super) len: usize,
    /// The destination's host copy.
    pub(super) shadow: std::sync::Arc<Shadow>,
    /// Upload memory the list copies from, to be given the source's bytes.
    from: Option<usize>,
}

impl Placed {
    /// Whether the source is taken on the CPU at submission (into the list's
    /// upload memory), not read out of a host copy by the card.
    pub(super) fn source_on_cpu(&self) -> bool {
        self.from.is_some()
    }

    /// Whether flights that write `written` are waited for.
    pub(super) fn waits(&self, written: &[(usize, usize)]) -> Waits {
        let source = touches(written, self.src, self.src + self.len);
        if source && self.from.is_some() {
            return Waits::Yes;
        }
        match source || touches(written, self.dst, self.dst + self.len) {
            true => Waits::ForReaders,
            false => Waits::No,
        }
    }

    /// Whether the list copies out of its own upload memory, which takes the
    /// source's bytes on the CPU at submission ([`Placed::prepare`]): the
    /// bytes it puts are known then (`card_steps::Forward`).
    pub(super) fn takes_source(&self) -> bool {
        self.from.is_some()
    }

    /// At submission, in the order of the steps: the list's upload memory
    /// takes the source's bytes and, if `free` (no flight in the air may write
    /// source or destination), title memory at the destination does. Gives
    /// the bytes if it took them.
    pub(super) fn prepare(&self, free: bool) -> Option<Vec<u8>> {
        self.prepare_keep(free, &mut None)
    }

    /// [`Placed::prepare`]; when title memory is not written (not `free`)
    /// and the upload memory took the source's bytes, `kept` takes them too:
    /// they are what the list puts at the destination.
    pub(super) fn prepare_keep(&self, free: bool, kept: &mut Option<Vec<u8>>) -> Option<Vec<u8>> {
        if !free && self.from.is_none() {
            return None;
        }
        let mut bytes = vec![0u8; self.len];
        // (What is not there reads as zeros, as any copy's source.)
        copy_mapped(bytes.as_mut_ptr(), self.src as *const u8, self.len, false);
        if let Some(to) = self.from {
            // SAFETY: the list's own upload memory of that many bytes.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to as *mut u8, self.len) };
        }
        if !free {
            *kept = Some(bytes);
            return None;
        }
        copy_mapped(self.dst as *mut u8, bytes.as_ptr(), self.len, true);
        crate::watch::wrote(self.dst, self.len);
        // Title memory that is not all there was left alone.
        let mut there = vec![0u8; self.len];
        (read_into(self.dst as *const u8, &mut there) && there == bytes).then_some(bytes)
    }
}

/// Whether a copy waits for flights before its submission is prepared: not;
/// yes, as it takes a source on the CPU that they may write; or only if
/// another step of the submission reads its destination on the CPU.
pub(super) enum Waits {
    No,
    ForReaders,
    Yes,
}

/// Whether a step of `runs` reads on the CPU what one of their copies at its
/// place, ahead of it, waits for its readers ([`Waits::ForReaders`]) with. (A
/// reader ahead of the copy wants what was there before it, and the steps are
/// done in this order: `VICTORY_PLACED_READERS=0` counts those as well, as
/// before.)
pub(super) fn read_by(runs: &[&HostList], written: &[(usize, usize)]) -> bool {
    static ALL: OnceLock<bool> = OnceLock::new();
    let all = *ALL.get_or_init(|| std::env::var_os("VICTORY_PLACED_READERS").is_some_and(|v| v == "0"));
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    let waits = |p: &Placed| matches!(p.waits(written), Waits::ForReaders);
    if all {
        for list in runs {
            let steps = &list.deferred().copies;
            let placed = steps.iter().filter_map(|s| if let Step::Placed(p) = s { Some(p) } else { None });
            let placed: Vec<_> = placed.filter(|p| waits(p)).map(|p| (p.dst, p.dst + p.len)).collect();
            join_ranges(&mut ranges, placed);
        }
    }
    let mut forward = super::card_steps::self_on().then(super::card_steps::Forward::<()>::default);
    runs.iter().any(|list| {
        list.deferred().copies.iter().any(|step| {
            if let Some(forward) = &mut forward
                && forward.see(super::card_steps::Seen::of(step), || Some(()))
            {
                return false;
            }
            // What reads, by kind ([`READERS`]).
            let (read, kind) = match step {
                Step::Placed(p) => {
                    let read = p.from.is_some() && touches(&ranges, p.src, p.src + p.len);
                    if !all && waits(p) {
                        join_ranges(&mut ranges, [(p.dst, p.dst + p.len)]);
                    }
                    (read, 0)
                }
                _ if ranges.is_empty() => (false, 0),
                Step::Copy(..) => (reads(step, &ranges), 1),
                Step::Fill(..) => (reads(step, &ranges), 2),
                Step::Texture(..) => (reads(step, &ranges), 3),
                Step::Host(..) => (reads(step, &ranges), 4),
                _ => (false, 0),
            };
            #[cfg(feature = "diagnostics")]
            if read {
                READERS[kind].fetch_add(1, Ordering::Relaxed);
            }
            let _ = kind;
            read
        })
    })
}

/// Whether `step` reads one of `ranges` (in order, joined) on the CPU.
pub(super) fn reads(step: &Step, ranges: &[(usize, usize)]) -> bool {
    match step {
        &Step::Copy(_, src, len) | &Step::Fill(_, src, len, _) => touches(ranges, src, src + len),
        Step::Texture(staging) => {
            let (at, len) = staging.memory();
            touches(ranges, at, at + len)
        }
        Step::Host(_, (from, to)) => touches(ranges, *from, *to),
        Step::Placed(p) => p.from.is_some() && touches(ranges, p.src, p.src + p.len),
        _ => false,
    }
}

// Adapted from Grimkaaah f2586ef4d: selection is the source algorithm;
// rewrites below are scoped to one planning/preparation pass.
/// Whether a fill of upload memory that flights in the air may write, and
/// that stands behind a copy at its place of the same submission which puts
/// all of its bytes, takes them from that copy instead (`VICTORY_FILL_FORWARD=1`;
/// off by default; flippable with `VICTORY_FLIP`; requires PLACED_ORDER=1).
///
/// Why: the title keeps small blocks of constants (0xb0 to 0xd60 bytes) in
/// buffers it puts new values in each frame with a buffer copy out of its
/// upload memory, and draws read them as constants, some ahead of the copy
/// (the old values), some behind it (the new ones). The copy of the frame
/// before is a flight's declared write there, so the fills wait for flights;
/// done on the card in front of all lists they would read the old values
/// behind the copy too, so the whole submission was refused
/// (`card_steps`, "a copy at its place in a list writes what it reads") and
/// stood until the card had run everything: 13 to 28 ms a frame with the
/// ray-tracing structure builder on (runs trace and trace2: lists 11 and
/// 13 behind the copy at list 11 step 313, lists 0, 7 and 11 ahead of the
/// one at step 367).
///
/// What the fill reads then is what the card puts there: a copy whose source
/// is taken on the CPU at submission ([`Placed::prepare`]) puts in its list's
/// own upload memory (`from`) the bytes the card copies, before any step
/// behind it is done. Only when nothing between the copy and the fill writes
/// any of the fill's bytes (another copy, a buffer copy, a shader's declared
/// write, a step of ours), and only for a fill that would wait otherwise.
/// The fills ahead of the copy still read the old values, on the card with
/// `VICTORY_PLACED_ORDER=1`, which takes what stands ahead of a copy at its
/// place.
pub(super) fn forwarding() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    victory_core::flip::FILL_FORWARD.on(*ON.get_or_init(|| std::env::var_os("VICTORY_FILL_FORWARD").is_some_and(|v| v == "1")))
        && super::card_steps::placed_order()
}

/// Since the last frame line: fills that took their bytes from a copy at its
/// place ([`forward_fills`]).
pub(super) static FORWARDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// What [`forwards`] looks at of a step.
#[derive(Clone, Copy, Debug)]
enum View {
    /// A copy at its place: where it puts its bytes, how many, and where its
    /// list holds them if it took them on the CPU at submission.
    Put { dst: usize, len: usize, from: Option<usize> },
    /// A write of `[at, at + len)`: a buffer copy, a shader's declared write.
    Writes { at: usize, len: usize },
    /// A step of ours: it may write anything.
    Run,
    /// A fill of upload memory out of `[src, src + len)`.
    Fill { src: usize, len: usize },
    /// Reads alone.
    Other,
}

impl View {
    fn of(step: &Step) -> View {
        match step {
            Step::Placed(p) => View::Put { dst: p.dst, len: p.len, from: p.from },
            &Step::Copy(dst, _, len) => View::Writes { at: dst, len },
            &Step::GpuWrite(_, at, len) => View::Writes { at, len },
            Step::Run(_) => View::Run,
            &Step::Fill(_, src, len, _) => View::Fill { src, len },
            _ => View::Other,
        }
    }
}

/// Which fills of `runs` (each: whether its list is named twice in the
/// submission, its steps in order) take their bytes from a copy at its
/// place ([`forwarding`]); `blocked` says which fills would wait for
/// flights. Each: (the run's place, the step's place, where its bytes are).
fn forwards(runs: &[(bool, Vec<View>)], blocked: impl Fn(usize, usize) -> bool) -> Vec<(usize, usize, usize)> {
    // The copies whose bytes still stand: (where, how many, where held).
    let mut puts: Vec<(usize, usize, usize)> = Vec::new();
    let mut moves = Vec::new();
    // What writes `[at, at + n)` leaves no copy's bytes standing there.
    let wrote = |puts: &mut Vec<(usize, usize, usize)>, at: usize, n: usize| {
        if let Some(end) = at.checked_add(n) {
            puts.retain(|p| !(at < p.0 + p.1 && p.0 < end));
        } else {
            puts.clear();
        }
    };
    for (k, (twice, steps)) in runs.iter().enumerate() {
        for (i, step) in steps.iter().enumerate() {
            match *step {
                View::Put { dst, len, from } => {
                    wrote(&mut puts, dst, len);
                    if let Some(from) = from
                        && len > 0 && dst.checked_add(len).is_some() && from.checked_add(len).is_some()
                    {
                        puts.push((dst, len, from));
                    }
                }
                View::Writes { at, len } => wrote(&mut puts, at, len),
                View::Run => puts.clear(),
                // (A list named twice in a submission does its steps twice:
                // left alone.)
                View::Fill { src, len } if !twice && len > 0 && src.checked_add(len).is_some() && blocked(src, len) => {
                    if let Some(&(dst, _, from)) = puts.iter().rev().find(|p| p.0 <= src && src + len <= p.0 + p.1) {
                        moves.push((k, i, from + (src - dst)));
                    }
                }
                View::Fill { .. } | View::Other => {}
            }
        }
    }
    moves
}

/// Restore every fill before lists can split, be submitted again, or be
/// recycled by the reaper. No raw source pointer crosses a submission.
#[must_use]
pub(super) struct Forwarded<'a> {
    original: Vec<(&'a Mutex<Deferred>, usize, usize)>,
}

impl Forwarded<'_> {
    pub(super) fn served(&self) {
        FORWARDED.fetch_add(self.original.len() as u64, Ordering::Relaxed);
    }
}

impl Drop for Forwarded<'_> {
    fn drop(&mut self) {
        for &(steps, i, original) in &self.original {
            let mut steps = steps.lock().unwrap_or_else(|e| e.into_inner());
            if let Step::Fill(_, src, ..) = &mut steps.copies[i] {
                *src = original;
            }
        }
    }
}

/// From Grimkaaah f2586ef4d, adapted: inspect one list lock at a time and
/// keep a restoration guard instead of leaving upload pointers in the lists.
/// Closed lists' step indices stay stable throughout this scope.
pub(super) fn forward_fills<'a>(runs: &[&'a HostList], written: &[(usize, usize)]) -> Forwarded<'a> {
    if written.is_empty() {
        return Forwarded { original: Vec::new() };
    }
    let steps: Vec<_> = runs.iter().map(|list| &list.deferred).collect();
    forward_steps(&steps, |src, len| read_blocked(written, src, len))
}

fn forward_steps<'a>(lists: &[&'a Mutex<Deferred>], blocked: impl Fn(usize, usize) -> bool) -> Forwarded<'a> {
    let views: Vec<_> = lists.iter().map(|&steps| {
        let twice = lists.iter().filter(|&&other| std::ptr::eq(other, steps)).count() > 1;
        let steps = steps.lock().unwrap_or_else(|e| e.into_inner());
        (twice, steps.copies.iter().map(View::of).collect())
    }).collect();
    let moves = forwards(&views, blocked);
    let mut forwarded = Forwarded { original: Vec::with_capacity(moves.len()) };
    for (k, i, from) in moves {
        let mut steps = lists[k].lock().unwrap_or_else(|e| e.into_inner());
        if let Step::Fill(_, src, ..) = &mut steps.copies[i] {
            forwarded.original.push((lists[k], i, *src));
            *src = from;
        }
    }
    forwarded
}

static WAITED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Count remaining blocked fills once when this submission actually waits,
/// excluding fills handled by our existing CARD_STEPS_SELF path.
pub(super) fn waited(runs: &[&HostList]) {
    let written = line().written.clone();
    let mut own = super::card_steps::self_on().then(super::card_steps::Forward::<()>::default);
    let mut count = 0;
    for list in runs {
        for step in &list.deferred().copies {
            if let Some(own) = &mut own
                && own.see(super::card_steps::Seen::of(step), || Some(())) {
                continue;
            }
            if let &Step::Fill(_, src, len, _) = step
                && read_blocked(&written, src, len) {
                count += 1;
            }
        }
    }
    WAITED.fetch_add(count, Ordering::Relaxed);
}

pub(super) fn forward_line(seconds: f64) {
    let forwarded = FORWARDED.swap(0, Ordering::Relaxed);
    let waited = WAITED.swap(0, Ordering::Relaxed);
    if forwarded + waited > 0 {
        tracing::info!("fill forward per second: {:.1} fills served from staged copies, {:.1} remaining blocked fills waited (VICTORY_FILL_FORWARD)", forwarded as f64 / seconds, waited as f64 / seconds);
    }
}

/// Diagnostics: the steps found reading what a copy at its place writes
/// ([`read_by`]) since the last frame line: another such copy, a buffer copy,
/// a fill, a texture, a step of ours.
#[cfg(feature = "diagnostics")]
pub(super) static READERS: [std::sync::atomic::AtomicU64; 5] = [const { std::sync::atomic::AtomicU64::new(0) }; 5];

/// Everything recorded so far is done, and seen, before what follows.
///
/// # Safety
/// An open list.
unsafe fn wait_for_all(host: &Host, list: &ID3D12GraphicsCommandList) {
    static ENHANCED: OnceLock<bool> = OnceLock::new();
    let enhanced = *ENHANCED.get_or_init(|| {
        let mut o = D3D12_FEATURE_DATA_D3D12_OPTIONS12::default();
        // SAFETY: a feature structure of its size.
        let known = unsafe {
            host.device.CheckFeatureSupport(
                D3D12_FEATURE_D3D12_OPTIONS12,
                (&raw mut o).cast(),
                size_of::<D3D12_FEATURE_DATA_D3D12_OPTIONS12>() as u32,
            )
        };
        known.is_ok() && o.EnhancedBarriersSupported.as_bool()
    });
    // SAFETY: the caller's.
    unsafe {
        if enhanced && let Ok(list) = list.cast::<ID3D12GraphicsCommandList7>() {
            let all = [D3D12_GLOBAL_BARRIER {
                SyncBefore: D3D12_BARRIER_SYNC_ALL,
                SyncAfter: D3D12_BARRIER_SYNC_ALL,
                AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
            }];
            list.Barrier(&[D3D12_BARRIER_GROUP {
                Type: D3D12_BARRIER_TYPE_GLOBAL,
                NumBarriers: 1,
                Anonymous: D3D12_BARRIER_GROUP_0 {
                    pGlobalBarriers: all.as_ptr(),
                },
            }]);
            return;
        }
        let alias = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_ALIASING,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                Aliasing: std::mem::ManuallyDrop::new(D3D12_RESOURCE_ALIASING_BARRIER {
                    pResourceBefore: std::mem::ManuallyDrop::new(None),
                    pResourceAfter: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        let uav = D3D12_RESOURCE_BARRIER {
            Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
            Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
            Anonymous: D3D12_RESOURCE_BARRIER_0 {
                UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER {
                    pResource: std::mem::ManuallyDrop::new(None),
                }),
            },
        };
        list.ResourceBarrier(&[alias, uav]);
    }
}

/// The host copy of `[src, src + len)` if shaders write it: what it holds at
/// a place in a list is not what title memory holds at submission.
fn shaders_own(src: usize, len: usize) -> Option<std::sync::Arc<Shadow>> {
    crate::shadow::peek(src as u64, len as u64).filter(|s| s.written() && !s.in_place())
}

/// `VICTORY_CARD_TITLE_COPIES=0`: [`HostList::copy_written_on_card`] is off
/// (fxceless #994's switch); on by default, and only ever asked with the
/// structure builder on (`crate::list`).
pub(crate) fn card_title_copies() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_CARD_TITLE_COPIES").is_none_or(|v| v != "0"))
}

impl HostList {
    /// A title buffer copy of `len` bytes from `src` to `dst` in a list that
    /// ran the structure builder (`crate::memory::BUILDS`), whose source
    /// shaders recorded earlier in this list declared written: on the card,
    /// out of the host copy they wrote, behind them, and the destination
    /// declared written, so that it reaches title memory when the list has
    /// run. Done at submission on the CPU, the copy took what the source held
    /// before the shaders ran (the structures' compacted sizes the title
    /// copies out of the builder's buffer this way and reads: the previous
    /// build's, or zeros).
    ///
    /// fxceless/victory-fork #994 (PiloteCode, fd26fb66: `copy_on_card`),
    /// adapted: here the copies at their place ([`HostList::place_copy`])
    /// do this already where the source's own host copy holds what shaders
    /// wrote and the destination has a host copy. What this adds: a source
    /// the builder wrote through title memory by address (a small title
    /// buffer's results go to a window copy of title memory,
    /// `crate::memory`, not to the buffer's own copy), and a destination
    /// with no host copy yet (a read-back buffer). `false` where it does not
    /// apply; the caller goes on as before.
    pub(crate) fn copy_written_on_card(&self, dst: usize, src: usize, len: usize) -> bool {
        if !card_title_copies() || len == 0 || !self.used(crate::memory::BUILDS) {
            return false;
        }
        let end = src.saturating_add(len);
        // The last host copy this list's shaders declared written over all of
        // the source (`Step::GpuWrite`).
        let from = self.deferred().copies.iter().rev().find_map(|step| match step {
            Step::GpuWrite(shadow, at, n) if *at <= src && end <= at.saturating_add(*n) => Some(shadow.clone()),
            _ => None,
        });
        let Some(from) = from.filter(|s| !s.in_place()) else {
            return false;
        };
        // Its own host copy and a destination with one: the copy at its place
        // does it, with what it notes for the landing.
        let own = shaders_own(src, len).is_some_and(|s| std::sync::Arc::ptr_eq(&s, &from));
        if own && on() && crate::shadow::peek(dst as u64, len as u64).is_some_and(|s| !s.in_place()) {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::find(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        if to.buffer.as_raw() == from.buffer.as_raw() {
            return false;
        }
        // The destination's title bytes first; then its range is the card's.
        to.refresh(self, dst as u64, len as u64);
        // SAFETY: an open list; live buffers (the list keeps them), ranges
        // inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&to.buffer, to.offset(dst as u64), &from.buffer, from.offset(src as u64), len as u64);
            wait_for_all(host, &self.list);
        }
        self.keep(&to.buffer);
        self.keep(&from.buffer);
        to.gpu_writes(self, dst as u64, len as u64);
        static TIMES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = TIMES.fetch_add(1, Ordering::Relaxed) + 1;
        if n.is_power_of_two() {
            tracing::info!(
                n,
                dst = format_args!("{dst:#x}"),
                src = format_args!("{src:#x}"),
                len,
                "a title buffer copy the structure builder's shaders write the source of, on the card behind them (VICTORY_CARD_TITLE_COPIES)"
            );
        }
        true
    }

    /// Copies `len` bytes of title memory at `src` to `dst`, at this place of
    /// the list (see the file). `false` if it is to be done at submission.
    pub(crate) fn place_copy(&self, dst: usize, src: usize, len: usize) -> bool {
        if !on() {
            return false;
        }
        let Some(host) = host() else {
            return false;
        };
        let Some(to) = crate::shadow::peek(dst as u64, len as u64).filter(|s| !s.in_place()) else {
            return false;
        };
        let own = shaders_own(src, len);
        let scratch = match &own {
            Some(_) => None,
            None if len <= MOST => match self.scratch_at(len as u64, 256) {
                Some(scratch) => Some(scratch),
                None => return false,
            },
            None => return false,
        };
        let at = to.offset(dst as u64);
        // What the title's CPU wrote around and under it so far goes first.
        to.refresh(self, dst as u64, len as u64);
        // SAFETY (both): an open list; live buffers (the list holds the
        // copies and its scratch memory), ranges inside them.
        unsafe { wait_for_all(host, &self.list) };
        match (&own, &scratch) {
            (Some(from), _) => {
                from.refresh(self, src as u64, len as u64);
                let offset = from.offset(src as u64);
                if from.buffer.as_raw() == to.buffer.as_raw() {
                    let Some(between) = self.between(host, len as u64) else {
                        return false;
                    };
                    unsafe {
                        self.list.CopyBufferRegion(&between, 0, &from.buffer, offset, len as u64);
                        self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        wait_for_all(host, &self.list);
                        self.list.CopyBufferRegion(&to.buffer, at, &between, 0, len as u64);
                    }
                } else {
                    unsafe { self.list.CopyBufferRegion(&to.buffer, at, &from.buffer, offset, len as u64) };
                }
                STATS[2].fetch_add(1, Ordering::Relaxed);
            }
            (None, Some((from, offset, _))) => unsafe {
                self.list.CopyBufferRegion(&to.buffer, at, from, *offset, len as u64);
            },
            (None, None) => return false,
        }
        unsafe { wait_for_all(host, &self.list) };
        STATS[0].fetch_add(1, Ordering::Relaxed);
        STATS[1].fetch_add(len as u64, Ordering::Relaxed);
        to.gpu_writes(self, dst as u64, len as u64);
        let mut deferred = self.deferred();
        deferred.copies.push(Step::Placed(Placed {
            dst,
            src,
            len,
            shadow: to,
            from: scratch.map(|s| s.2 as usize),
        }));
        deferred.title_written();
        self.changed_something();
        true
    }

    /// For a copy of `[src, src + len)` into a texture: a buffer (readable by
    /// copies) that holds what shaders wrote there, at this place of the list.
    /// `None` where shaders do not write it.
    pub(crate) fn place_source(&self, src: usize, len: usize) -> Option<ID3D12Resource> {
        if !on() {
            return None;
        }
        let host = host()?;
        let from = shaders_own(src, len)?;
        let between = self.between(host, len as u64)?;
        from.refresh(self, src as u64, len as u64);
        STATS[3].fetch_add(1, Ordering::Relaxed);
        // SAFETY: an open list; live buffers, ranges inside them.
        unsafe {
            wait_for_all(host, &self.list);
            self.list.CopyBufferRegion(&between, 0, &from.buffer, from.offset(src as u64), len as u64);
            self.list.ResourceBarrier(&[transition(&between, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
            wait_for_all(host, &self.list);
        }
        Some(between)
    }

    /// A buffer on the card for this recording alone.
    fn between(&self, host: &Host, len: u64) -> Option<ID3D12Resource> {
        let buffer = host.uav_buffer(len.next_multiple_of(1 << 16))?;
        name(&buffer, || "bytes between copies".into());
        self.keep(&buffer);
        Some(buffer)
    }
}

#[cfg(test)]
mod tests {
    /// What copies with two sides cost to make (ignored: a measurement for
    /// `VICTORY_CARD_ALL`): buffers of 64 KiB on the card and in the PC's
    /// memory.
    #[test]
    #[ignore]
    fn small_buffers_cost() {
        let Some(host) = super::host() else {
            return;
        };
        const N: usize = 1000;
        let used = || host.video_memory().map_or(0, |m| m[1] >> 20);
        let before = used();
        let t = std::time::Instant::now();
        let card: Vec<_> = (0..N).map(|_| host.uav_buffer(1 << 16)).collect();
        let card_us = t.elapsed().as_micros() as f64 / N as f64;
        let after = used();
        let t = std::time::Instant::now();
        let pc: Vec<_> = (0..N).map(|_| host.shared_buffer(1 << 16)).collect();
        let pc_us = t.elapsed().as_micros() as f64 / N as f64;
        println!(
            "{N} buffers of 64 KiB: on the card {card_us:.0} us each, {} MB of its memory; in the PC's memory {pc_us:.0} us each",
            after.saturating_sub(before)
        );
        drop((card, pc));
    }
}

/// [`forwards`]: which fills take the bytes of a copy at its place ahead of
/// them, and which keep reading title memory.
#[cfg(test)]
mod forward_tests {
    use super::{View, forwards};

    fn put(dst: usize, len: usize, from: usize) -> View {
        View::Put { dst, len, from: Some(from) }
    }

    fn fill(src: usize, len: usize) -> View {
        View::Fill { src, len }
    }

    #[test]
    fn a_fill_behind_a_copy_takes_its_bytes() {
        let runs = vec![(false, vec![put(0x1000, 0xd0, 0x9000), View::Other, fill(0x1020, 0xb0)])];
        assert_eq!(forwards(&runs, |_, _| true), vec![(0, 2, 0x9020)]);
        // In a later list too.
        let runs = vec![(false, vec![put(0x1000, 0xd0, 0x9000)]), (false, vec![View::Other, fill(0x1000, 0xd0)])];
        assert_eq!(forwards(&runs, |_, _| true), vec![(1, 1, 0x9000)]);
    }

    #[test]
    fn fills_ahead_of_the_copy_keep_the_old_bytes() {
        let runs = vec![(false, vec![fill(0x1000, 0x20)]), (false, vec![fill(0x1040, 0x20), put(0x1000, 0xd0, 0x9000)])];
        assert!(forwards(&runs, |_, _| true).is_empty());
    }

    #[test]
    fn the_last_copy_ahead_of_the_fill_is_the_one_taken() {
        let runs = vec![(false, vec![put(0x1000, 0xd0, 0x9000), put(0x1000, 0xd0, 0xa000), fill(0x1010, 0x10)])];
        assert_eq!(forwards(&runs, |_, _| true), vec![(0, 2, 0xa010)]);
        // One that puts only part of the first leaves neither standing there.
        let runs = vec![(false, vec![put(0x1000, 0xd0, 0x9000), put(0x1080, 0x10, 0xa000), fill(0x1000, 0x10)])];
        assert!(forwards(&runs, |_, _| true).is_empty());
    }

    #[test]
    fn anything_that_may_change_the_bytes_leaves_the_fill_alone() {
        let alone = |steps: Vec<View>, twice: bool, blocked: bool| forwards(&[(twice, steps)], |_, _| blocked).is_empty();
        // A shader's declared write or a buffer copy in between.
        assert!(alone(vec![put(0x1000, 0xd0, 0x9000), View::Writes { at: 0x10cc, len: 4 }, fill(0x1000, 0xd0)], false, true));
        // A step of ours in between.
        assert!(alone(vec![put(0x1000, 0xd0, 0x9000), View::Run, fill(0x1000, 0xd0)], false, true));
        // A fill that reaches past the copy's bytes.
        assert!(alone(vec![put(0x1000, 0xd0, 0x9000), fill(0x1000, 0xe0)], false, true));
        // A copy that did not take its bytes on the CPU (out of a host copy).
        assert!(alone(vec![View::Put { dst: 0x1000, len: 0xd0, from: None }, fill(0x1000, 0xd0)], false, true));
        // A list named twice in the submission.
        assert!(alone(vec![put(0x1000, 0xd0, 0x9000), fill(0x1000, 0xd0)], true, true));
        // A fill that would not wait for flights: as before.
        assert!(alone(vec![put(0x1000, 0xd0, 0x9000), fill(0x1000, 0xd0)], false, false));
        // A write elsewhere leaves it standing.
        assert!(!alone(vec![put(0x1000, 0xd0, 0x9000), View::Writes { at: 0x10d0, len: 4 }, fill(0x1000, 0xd0)], false, true));
    }

    #[test]
    fn overflowing_ranges_are_never_forwarded() {
        let runs = |steps| vec![(false, steps)];
        assert!(forwards(&runs(vec![put(usize::MAX - 8, 16, 0x9000), fill(usize::MAX - 8, 4)]), |_, _| true).is_empty());
        assert!(forwards(&runs(vec![put(0x1000, 16, usize::MAX - 8), fill(0x1000, 4)]), |_, _| true).is_empty());
        assert!(forwards(&runs(vec![put(0x1000, 16, 0x9000), View::Writes { at: usize::MAX, len: 2 }, fill(0x1000, 4)]), |_, _| true).is_empty());
        assert!(forwards(&runs(vec![put(0x1000, 16, 0x9000), fill(usize::MAX, 2)]), |_, _| true).is_empty());
    }

    #[test]
    fn staged_bytes_are_exact_and_sources_restore_before_reuse_or_split() {
        use super::*;
        let mut source: Vec<u8> = (0..64).map(|i| (i * 37) as u8).collect();
        let mut upload = vec![0u8; 64];
        let mut output = vec![0u8; 32];
        // The copy need not write title memory while a flight owns it.
        let shadow = Shadow::unbacked(0x1000, std::ptr::null_mut(), 64, false);
        let mut placed = Deferred::default();
        placed.copies.push(Step::Placed(Placed {
                dst: 0x1000, src: source.as_ptr() as usize, len: 64,
                shadow: shadow.clone(), from: Some(upload.as_mut_ptr() as usize),
        }));
        let placed = Mutex::new(placed);
        let mut filled = Deferred::default();
        filled.copies.push(Step::Fill(output.as_mut_ptr() as usize, 0x1010, 32, None));
        let filled = Mutex::new(filled);
        let original = || match filled.lock().unwrap().copies[0] { Step::Fill(_, src, ..) => src, _ => unreachable!() };
        for round in 0..3 {
            let wanted = source[16..48].to_vec();
            {
                let guard = forward_steps(&[&placed, &filled], |_, _| true);
                assert_eq!(guard.original.len(), 1);
                let steps = placed.lock().unwrap();
                let Step::Placed(p) = &steps.copies[0] else { unreachable!() };
                assert!(p.prepare(false).is_none());
                // The original source changes after the copy captured it.
                // Fills must read the captured upload bytes, not source now.
                source.fill(91 + round);
                let steps = filled.lock().unwrap();
                let Step::Fill(dst, src, len, _) = steps.copies[0] else { unreachable!() };
                copy_mapped(dst as *mut u8, src as *const u8, len, false);
                assert_eq!(output, wanted);
            }
            assert_eq!(original(), 0x1010);
            // If split, the second half alone must keep its original read.
            let second = forward_steps(&[&filled], |_, _| true);
            assert!(second.original.is_empty());
            assert_eq!(original(), 0x1010);
        }
        // Repeated consumer lists cannot store two different source rewrites.
        let repeated = forward_steps(&[&placed, &filled, &filled], |_, _| true);
        assert!(repeated.original.is_empty());
        // Classification includes actual GPU writes, not just CPU copies.
        placed.lock().unwrap().copies.push(Step::GpuWrite(shadow, 0x1020, 4));
        let written = forward_steps(&[&placed, &filled], |_, _| true);
        assert!(written.original.is_empty());
    }

    #[test]
    fn every_forwarded_slice_matches_sequential_copy_contents() {
        let mut seed = 0x1234_5678u64;
        let mut random = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize % n
        };
        let mut checked = 0;
        for _ in 0..200 {
            let mut steps = vec![put(0x1000, 128, 0x8000), fill(0x1020, 32)];
            for i in 0..100 {
                let at = random(128);
                let len = 1 + random(128 - at);
                steps.push(match random(7) {
                    0 | 1 => put(0x1000 + at, len, 0x9000 + i * 256),
                    2 => View::Writes { at: 0x1000 + at, len },
                    3 => View::Run,
                    _ => fill(0x1000 + at, len),
                });
            }
            // Split into lists while preserving one submission's order.
            let runs: Vec<_> = steps.chunks(11).map(|s| (false, s.to_vec())).collect();
            let selected = forwards(&runs, |_, _| true);
            let mut title = vec![0u8; 128];
            let mut staged = std::collections::BTreeMap::new();
            for (k, (_, steps)) in runs.iter().enumerate() {
                for (i, step) in steps.iter().enumerate() {
                    let value = (k * 11 + i) as u8;
                    match *step {
                        View::Put { dst, len, from: Some(from) } => {
                            for j in 0..len {
                                let byte = value.wrapping_add((j * 37) as u8);
                                title[dst - 0x1000 + j] = byte;
                                staged.insert(from + j, byte);
                            }
                        }
                        View::Writes { at, len } => title[at - 0x1000..at - 0x1000 + len].fill(value),
                        View::Run => title.fill(value),
                        View::Fill { src, len } => {
                            if let Some(&(_, _, from)) = selected.iter().find(|&&(list, step, _)| (list, step) == (k, i)) {
                                let actual: Vec<_> = (from..from + len).map(|a| staged[&a]).collect();
                                assert_eq!(actual, title[src - 0x1000..src - 0x1000 + len]);
                                checked += 1;
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        assert!(checked > 200);
    }

    #[test]
    fn forward_switch_is_live_and_respects_placed_order() {
        use victory_core::flip::{FILL_FORWARD, Side};
        let _restore = crate::flip::tests::Restore::new(vec![&FILL_FORWARD]);
        FILL_FORWARD.set(Side::A);
        assert!(!super::forwarding());
        FILL_FORWARD.set(Side::B);
        assert_eq!(super::forwarding(), super::super::card_steps::placed_order());
        FILL_FORWARD.set(Side::A);
        assert!(!super::forwarding());
    }
}
