//! Prepare-ahead (`VICTORY_PREPARE_AHEAD`; off by default): title bytes read
//! ahead of the line's thread, adopted by it only under a certificate.
//!
//! The design is `docs/prepare-ahead-design.md` (Kyty's speculator, its
//! `ReadsCurrent` lesson): the line's thread (`crate::queue::behind`) works
//! some 88 ms of a 90 ms frame, serially, and a third of it is reading title
//! memory into host copies. A thread of ours may read those bytes earlier,
//! into staging of its own, while the line's thread works on the submissions
//! before; the line's thread then takes the staging instead of reading title
//! memory, if nothing could have changed the bytes in between.
//!
//! # The certificate
//!
//! Every 64 KiB block of title memory has write generations here, counters
//! that every path that can change title bytes bumps:
//!
//! - a write-watch asking that finds the block written (the journal's notes,
//!   `crate::watch`, which every answer of the kernel and of the guards goes
//!   through, and our own writes told to it, `watch::wrote`);
//! - a guard fault, and bytes the title puts in beside a guard
//!   (`watch::put_beside`), and every opening of a guard;
//! - writes of the kernel and of DirectStorage (`watch::writing`,
//!   `watch::kernel_writing` and its end, `watch::title_memory_written`);
//! - what shaders wrote put into title memory (`watch::landing` before,
//!   `watch::landed_beside` and the writers' ends after), and the title's
//!   bytes put into copies under shader writes (`Shadow::merge_under_writes`);
//! - mapping, unmapping, freeing, allocating and splitting title memory.
//!
//! A reader records a block's generations before it reads the block
//! ([`read_block`]); its bytes are certified ([`certify`]) while the
//! generations are unchanged. A writer bumps after its bytes are in, or the
//! next asking finds the block written and bumps then; the line's thread
//! asks the write watch for a submission before it refreshes anything of it,
//! so a write between the read ahead and that asking is seen. (One after the
//! asking is the next submission's, for the copy as for title memory: the
//! journal finds it at the next asking and the block is taken again.)
//!
//! A table of `SLOTS` counters, by block number modulo its size: two blocks
//! 4 GiB apart share one, which only refuses more. A bump of more blocks
//! than [`MOST`] bumps an epoch that every certificate holds instead.
//!
//! # Verify (`VICTORY_PREPARE_AHEAD=verify`)
//!
//! Every adoption is also done the normal way, from title memory, and the
//! two are compared; the bytes read the normal way are used. A difference is
//! counted and said with its range, and told apart from a write the title made
//! after the submission's asking (the block is written and not asked about
//! yet: the write watch's bits or the guards say so), which the normal way
//! may or may not have seen depending on when it read. What is not so
//! explained must be none: Kyty's speculator was used only after its
//! certificate check (`KYTY_RESOLVE_CERT=1`) showed 0.
//!
//! # Snapshots taken ahead (`VICTORY_PREPARE_AHEAD=1`, `verify`)
//!
//! What is done ahead first is the snapshots: the line's thread spends some
//! 13 ms a frame copying the ranges shaders will write out of host copies in
//! the PC's memory (`Shadow::writing`, `take_snapshots`), its refreshes only
//! about 1 ms (with the upload pipe and the light refresh). The thread
//! `victory-ahead` looks at the first `VICTORY_PREPARE_AHEAD_DEPTH` (4)
//! submissions waiting in the line ([`crate::queue::waiting`]), and copies the
//! ranges each declares of such a copy into a buffer of the copy's length,
//! recording per 64 KiB piece the copy's own generations: a snapshot is of the
//! copy's bytes, which a refresh changes (`Shadow::changed`), the title's
//! bytes merged under shader writes, and the card, until the submission that
//! declared a range is done (`Shadow::copy_back_done`). It leaves out what an
//! earlier submission in the line declares of the same copy, and what a
//! flight in the air may be writing.
//!
//! The line's thread, at a copy's first declared range of a submission with
//! no snapshot under way, takes that buffer as the snapshot ([`take_snapshot`])
//! and leaves out of what it copies every piece whose certificate holds
//! ([`snapshot_left`]); the rest it copies as before. A declared range's bytes
//! do not change until the lists go to the card, so what holds at the
//! declaration holds when the snapshots are taken. The noting of snapshots
//! (`SNAPS`, the pool, `pending`) stays on the line's thread; the speculator
//! never writes a host copy, never waits for anything of the line's, and the
//! line's thread never waits for it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::shadow::Shadow;

/// The unit of the generations and of the staging: the write watch's page.
pub(crate) const BLOCK: usize = crate::watch::PAGE;

/// Generation counters, by block number modulo this.
const SLOTS: usize = 1 << 16;

/// A bump of more blocks than this (1 GiB) bumps the epoch instead: the
/// title gives `fread`'s length, saturated, for what the kernel will write.
pub(crate) const MOST: usize = 1 << 14;

/// Bumped by a write of title bytes, or an asking that found them written.
static WRITES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Bumped by what shaders wrote put into title memory, and by the title's
/// bytes put into copies under shader writes.
static LANDINGS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
/// Bumped in place of every block's generations, for a huge range.
static EPOCH: AtomicU64 = AtomicU64::new(0);
/// Bumps of any block since the start: a reader that saw the same number
/// knows no certificate changed meanwhile.
static BUMPS: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
thread_local! {
    /// Tests: this thread's bumps are left out (to show what a missed one
    /// does).
    pub(crate) static SKIP_BUMPS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn bump(table: &[AtomicU64; SLOTS], first: usize, last: usize) {
    // Independent of prepare-ahead's switch (and its test-only skipped
    // bumps): a refresh certificate must not outlive a reported writer.
    let _changing = crate::nothing_new::changing();
    #[cfg(test)]
    if SKIP_BUMPS.get() {
        return;
    }
    if first >= last {
        return;
    }
    if last - first > MOST {
        EPOCH.fetch_add(1, SeqCst);
        STATS[EPOCHS].fetch_add(1, Relaxed);
    } else {
        for block in first..last {
            table[block % SLOTS].fetch_add(1, SeqCst);
        }
    }
    BUMPS.fetch_add(1, SeqCst);
}

/// The blocks of `[at, at + len)`, first and past the last.
fn blocks_of(at: usize, len: usize) -> (usize, usize) {
    if len == 0 {
        return (0, 0);
    }
    (at / BLOCK, at.saturating_add(len - 1) / BLOCK + 1)
}

/// Title bytes of `[at, at + len)` were written, or are about to be, or an
/// asking found them written.
pub(crate) fn written(at: usize, len: usize) {
    let (first, last) = blocks_of(at, len);
    bump(&WRITES, first, last);
}

/// [`written`] of blocks `[first, last)`.
pub(crate) fn written_blocks(first: usize, last: usize) {
    bump(&WRITES, first, last);
}

/// What shaders wrote went into title memory `[at, at + len)`, or is about
/// to; or the title's bytes there went into a copy under shader writes.
pub(crate) fn landed(at: usize, len: usize) {
    let (first, last) = blocks_of(at, len);
    bump(&LANDINGS, first, last);
}

/// The bumps so far, of any block.
pub(crate) fn bumps() -> u64 {
    BUMPS.load(SeqCst)
}

/// A block's generations, as a reader records them before it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub(crate) struct Gens {
    epoch: u64,
    written: u64,
    landed: u64,
}

// (Of title memory: for refreshes and textures, step 3 of the design; the
// snapshots below have their own, of the copies.)
#[cfg_attr(not(test), allow(dead_code))]
/// `block`'s generations now.
pub(crate) fn gens(block: usize) -> Gens {
    Gens {
        epoch: EPOCH.load(SeqCst),
        written: WRITES[block % SLOTS].load(SeqCst),
        landed: LANDINGS[block % SLOTS].load(SeqCst),
    }
}

#[cfg_attr(not(test), allow(dead_code))]
/// The generations of each block of `[from, to)`, the first on.
pub(crate) fn gens_of(from: usize, to: usize) -> Vec<Gens> {
    let (first, last) = blocks_of(from, to.saturating_sub(from));
    (first..last).map(gens).collect()
}

/// Why a certificate failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Why {
    /// The title (or the kernel, DirectStorage, a mapping, our own CPU
    /// writes) wrote the block since it was read.
    Written,
    /// What shaders wrote was put into it since.
    Landed,
}

#[cfg_attr(not(test), allow(dead_code))]
/// Whether bytes of `block` read under `read` are still its bytes: nothing
/// that changes them came since.
pub(crate) fn certify(block: usize, read: Gens) -> Result<(), Why> {
    let now = gens(block);
    if now.landed != read.landed {
        Err(Why::Landed)
    } else if now.written != read.written || now.epoch != read.epoch {
        Err(Why::Written)
    } else {
        Ok(())
    }
}

/// [`certify`] of every block of `[from, to)`, with `read` as [`gens_of`]
/// gave them when the range was read.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn certify_range(from: usize, to: usize, read: &[Gens]) -> Result<(), Why> {
    let (first, last) = blocks_of(from, to.saturating_sub(from));
    if read.len() != last - first {
        return Err(Why::Written);
    }
    (first..last).zip(read).try_for_each(|(block, &gens)| certify(block, gens))
}

#[cfg_attr(not(test), allow(dead_code))]
/// A block of title memory read ahead, and the generations it was read
/// under.
pub(crate) struct Staged {
    gens: Gens,
    bytes: Box<[u8]>,
    /// What the read took: what an adoption of all of it saves, less the
    /// adoption's own copy.
    read_ns: u64,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Staged {
    pub(crate) fn gens(&self) -> Gens {
        self.gens
    }
}

/// Reads 64 KiB block `block` of title memory into staging of its own,
/// recording its generations first (zeros for what is not there, as a
/// refresh reads it). `None` while the runtime changes a mapping: what is
/// read then may be gone for that moment only.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn read_block(block: usize) -> Option<Staged> {
    let _reading = crate::watch::title_memory_reading_now()?;
    let gens = gens(block);
    let started = std::time::Instant::now();
    let mut bytes = vec![0u8; BLOCK].into_boxed_slice();
    crate::host::copy_mapped(bytes.as_mut_ptr(), (block * BLOCK) as *const u8, BLOCK, false);
    Some(Staged {
        gens,
        bytes,
        read_ns: started.elapsed().as_nanos() as u64,
    })
}

/// Whether `VICTORY_PREPARE_AHEAD=verify`: every adoption is done the normal
/// way too and compared.
pub(crate) fn verify() -> bool {
    #[cfg(test)]
    if VERIFY_IN_TEST.load(Relaxed) {
        return true;
    }
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PREPARE_AHEAD").is_ok_and(|v| v.trim() == "verify"))
}

#[cfg(test)]
pub(crate) static VERIFY_IN_TEST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Puts title bytes `[at, at + n)`, which lie in `staged`'s block `block`,
/// at `dst` from the staging, if its certificate holds. With [`verify`] they
/// are read from title memory as well, compared, and those go to `dst`.
///
/// `copy`: the host copy they are for (by address), for what is said of a
/// mismatch.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn adopt(staged: &Staged, block: usize, dst: *mut u8, at: usize, n: usize, copy: usize) -> Result<(), Why> {
    debug_assert!(at >= block * BLOCK && at + n <= (block + 1) * BLOCK);
    if let Err(why) = certify(block, staged.gens) {
        STATS[match why {
            Why::Written => REFUSED_WRITTEN,
            Why::Landed => REFUSED_LANDED,
        }]
        .fetch_add(1, Relaxed);
        return Err(why);
    }
    let started = std::time::Instant::now();
    let from = &staged.bytes[at - block * BLOCK..][..n];
    if verify() {
        thread_local! {
            static NORMAL: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
        }
        NORMAL.with_borrow_mut(|normal| {
            normal.clear();
            normal.resize(n, 0);
            crate::host::copy_mapped(normal.as_mut_ptr(), at as *const u8, n, false);
            if normal[..] != *from {
                mismatch(block, staged.gens, copy, at, from, normal);
            }
            // SAFETY: the caller's: `dst` holds `n` bytes.
            unsafe { crate::shadow::copy_streaming(normal.as_ptr(), dst, n) };
        });
    } else {
        // SAFETY: the caller's: `dst` holds `n` bytes, none of the staging's.
        unsafe { crate::shadow::copy_streaming(from.as_ptr(), dst, n) };
    }
    STATS[ADOPTED].fetch_add(1, Relaxed);
    STATS[ADOPTED_BYTES].fetch_add(n as u64, Relaxed);
    STATS[READ_NS_ADOPTED].fetch_add(staged.read_ns * n as u64 / BLOCK as u64, Relaxed);
    STATS[ADOPT_NS].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    Ok(())
}

/// [`verify`] found staged bytes of `[at, at + n)` that differ from title
/// memory although their certificate held.
#[cfg_attr(not(test), allow(dead_code))]
fn mismatch(block: usize, read: Gens, copy: usize, at: usize, staged: &[u8], normal: &[u8]) {
    // A write after the submission's asking, not asked about yet: the bytes
    // read the normal way may be newer than what the asking saw. (Or one
    // that an asking found meanwhile.)
    let explained = certify(block, read).is_err() || crate::watch::written_unasked(at, staged.len()) == Some(true);
    let first = staged.iter().zip(normal).position(|(a, b)| a != b).unwrap_or(0);
    let differing = staged.iter().zip(normal).filter(|(a, b)| a != b).count();
    let n = if explained {
        STATS[MISMATCHES_EXPLAINED].fetch_add(1, Relaxed) + 1
    } else {
        STATS[MISMATCHES].fetch_add(1, Relaxed) + 1
    };
    if n <= 16 || n.is_power_of_two() {
        tracing::warn!(
            n,
            explained,
            copy = format_args!("{copy:#x}"),
            range = format_args!("{at:#x}..{:#x}", at + staged.len()),
            first = format_args!("{:#x}", at + first),
            differing,
            "prepare ahead (verify): a certified adoption differs from title memory{}",
            if explained { " (written after the submission's asking, not asked about yet)" } else { "" }
        );
    }
}

/// Counters since the last line (see [`line`]).
static STATS: [AtomicU64; 16] = [const { AtomicU64::new(0) }; 16];
const STAGED: usize = 0;
const STAGED_BYTES: usize = 1;
const ADOPTED: usize = 2;
const ADOPTED_BYTES: usize = 3;
const REFUSED_WRITTEN: usize = 4;
const REFUSED_LANDED: usize = 5;
const REFUSED_EARLIER: usize = 6;
const NOT_REACHED: usize = 7;
/// What reading the adopted bytes took the speculator, and what the
/// adoptions took.
const READ_NS_ADOPTED: usize = 8;
const ADOPT_NS: usize = 9;
const BUSY_NS: usize = 10;
const MISMATCHES: usize = 11;
const MISMATCHES_EXPLAINED: usize = 12;
const EPOCHS: usize = 13;

const SNAP_COPIES: usize = 14;
const ADOPTED_COPIES: usize = 15;

// ---------------------------------------------------------------------------
// Step 2: the speculator, for snapshots.
// ---------------------------------------------------------------------------

/// Whether snapshots are taken ahead and adopted (`VICTORY_PREPARE_AHEAD=1`,
/// or `verify`; off by default; flippable in-run, `VICTORY_FLIP=prepare_ahead`).
pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env = *ENV.get_or_init(|| std::env::var("VICTORY_PREPARE_AHEAD").is_ok_and(|v| matches!(v.trim(), "1" | "verify")));
    victory_core::flip::PREPARE_AHEAD.on(env)
}

/// How many submissions waiting in the line the speculator looks at
/// (`VICTORY_PREPARE_AHEAD_DEPTH`, 4 unless given).
fn depth() -> usize {
    static DEPTH: OnceLock<usize> = OnceLock::new();
    *DEPTH.get_or_init(|| {
        std::env::var("VICTORY_PREPARE_AHEAD_DEPTH").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(4).clamp(1, 64)
    })
}

/// The most bytes of snapshots taken ahead and not adopted yet.
const BUDGET: usize = 256 << 20;
/// Copies longer than this are not taken ahead (the buffer is the copy's
/// length, as a snapshot's is).
const COPY_MOST: usize = 64 << 20;

// The copies' own generations: a snapshot is of a host copy's bytes, not of
// title memory's, so its certificate is of what writes the copy: a refresh
// (`Shadow::changed`, after the bytes are in), the title's bytes merged under
// shader writes, and the card's writes into a copy in the PC's memory, done
// when the submission that declared them is (`Shadow::copy_back_done`).

static COPY_WRITES: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];
static COPY_LANDINGS: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

fn key(shadow: &Shadow) -> usize {
    std::ptr::from_ref(shadow) as usize
}

/// The slot of 64 KiB block `block` of title memory of copy `copy`: a
/// copy's blocks one after the other.
fn copy_slot(copy: usize, block: usize) -> usize {
    ((copy >> 4).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ block) % SLOTS
}

fn copy_bump(table: &[AtomicU64; SLOTS], shadow: &Shadow, from: usize, to: usize) {
    let _changing = crate::nothing_new::changing();
    #[cfg(test)]
    if SKIP_BUMPS.get() {
        return;
    }
    if from >= to {
        return;
    }
    let (_, start, _) = shadow.bytes_at();
    let (first, last) = ((start + from) / BLOCK, (start + to - 1) / BLOCK + 1);
    if last - first > MOST {
        EPOCH.fetch_add(1, SeqCst);
        STATS[EPOCHS].fetch_add(1, Relaxed);
    } else {
        let copy = key(shadow);
        for block in first..last {
            table[copy_slot(copy, block)].fetch_add(1, SeqCst);
        }
    }
    BUMPS.fetch_add(1, SeqCst);
}

/// The copy's bytes at offsets `[from, to)` changed: a refresh put title
/// bytes there.
pub(crate) fn copy_written(shadow: &Shadow, from: usize, to: usize) {
    copy_bump(&COPY_WRITES, shadow, from, to);
}

/// The copy's bytes at offsets `[from, to)` changed: shaders wrote them (the
/// submission that declared them is done), or the title's were merged under
/// shader writes.
pub(crate) fn copy_landed(shadow: &Shadow, from: usize, to: usize) {
    copy_bump(&COPY_LANDINGS, shadow, from, to);
}

fn copy_gens(copy: usize, block: usize) -> Gens {
    let slot = copy_slot(copy, block);
    Gens {
        epoch: EPOCH.load(SeqCst),
        written: COPY_WRITES[slot].load(SeqCst),
        landed: COPY_LANDINGS[slot].load(SeqCst),
    }
}

fn copy_certify(copy: usize, block: usize, read: Gens) -> Result<(), Why> {
    let now = copy_gens(copy, block);
    if now.landed != read.landed {
        Err(Why::Landed)
    } else if now.written != read.written || now.epoch != read.epoch {
        Err(Why::Written)
    } else {
        Ok(())
    }
}

/// Offsets `[lo, hi)` of a copy, inside title block `block`, taken ahead
/// under `gens`, in `ns`.
#[derive(Clone, Copy, Debug)]
struct Piece {
    lo: usize,
    hi: usize,
    gens: Gens,
    ns: u64,
}

/// What was taken ahead of a copy, and why the rest was not.
#[derive(Default)]
struct Certs {
    /// By title block.
    pieces: HashMap<usize, Vec<Piece>>,
    /// Offsets left out: an earlier submission writes them.
    earlier: Vec<(usize, usize)>,
}

impl Certs {
    fn piece(&self, block: usize, lo: usize, hi: usize) -> Option<&Piece> {
        self.pieces.get(&block)?.iter().find(|p| p.lo <= lo && hi <= p.hi)
    }
}

/// A snapshot taken ahead: the buffer becomes the copy's snapshot.
struct Taken {
    /// Held so that the copy's address is no other's meanwhile.
    copy: Arc<Shadow>,
    buf: Vec<u8>,
    certs: Certs,
    /// When it was made: the oldest go first when the budget is spent.
    made: u64,
}

type ByKey<T> = HashMap<usize, T>;

/// The snapshots taken ahead and not adopted, by copy.
static TAKEN: Mutex<Option<ByKey<Taken>>> = Mutex::new(None);
static TAKEN_BYTES: AtomicUsize = AtomicUsize::new(0);
/// The certificates of snapshots adopted, by copy, until the snapshot is
/// given back; and how many there are (none: nothing to look up).
static ADOPTED_CERTS: Mutex<Option<ByKey<Arc<Certs>>>> = Mutex::new(None);
static ADOPTED_LIVE: AtomicUsize = AtomicUsize::new(0);

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// At a copy's first range declared in a submission, with no snapshot yet:
/// the buffer taken ahead for it, if there is one (of at least `total`
/// bytes). Its certificates go along for [`snapshot_left`].
pub(crate) fn take_snapshot(shadow: &Shadow, total: usize) -> Option<Vec<u8>> {
    let copy = key(shadow);
    let taken = {
        let mut map = held(&TAKEN);
        let map = map.as_mut()?;
        let fits = map.get(&copy).is_some_and(|t| std::ptr::eq(Arc::as_ptr(&t.copy), shadow) && t.buf.capacity() >= total);
        if !fits {
            return None;
        }
        map.remove(&copy)?
    };
    TAKEN_BYTES.fetch_sub(taken.buf.capacity(), Relaxed);
    STATS[ADOPTED_COPIES].fetch_add(1, Relaxed);
    let mut certs = held(&ADOPTED_CERTS);
    if certs.get_or_insert_with(HashMap::new).insert(copy, Arc::new(taken.certs)).is_none() {
        ADOPTED_LIVE.fetch_add(1, Relaxed);
    }
    Some(taken.buf)
}

/// The copy's snapshot is given back, or the copy is gone: its certificates
/// go with it.
pub(crate) fn snapshot_gone(shadow: &Shadow) {
    if ADOPTED_LIVE.load(Relaxed) == 0 {
        return;
    }
    if held(&ADOPTED_CERTS).as_mut().and_then(|m| m.remove(&key(shadow))).is_some() {
        ADOPTED_LIVE.fetch_sub(1, Relaxed);
    }
}

/// Of `parts` (offsets) of the copy's snapshot to be taken now, what is still
/// to be taken: a part whose bytes the snapshot buffer, taken ahead, holds
/// under certificates that hold is left out. (A declared range's bytes do not
/// change until the lists go to the card: what holds now holds when the
/// snapshots are taken.) With [`verify`] those are compared with the copy's
/// bytes and taken all the same.
pub(crate) fn snapshot_left(shadow: &Shadow, parts: Vec<(usize, usize)>, snapshot: *const u8) -> Vec<(usize, usize)> {
    let certs = if ADOPTED_LIVE.load(Relaxed) == 0 {
        None
    } else {
        held(&ADOPTED_CERTS).as_ref().and_then(|m| m.get(&key(shadow)).cloned())
    };
    let Some(certs) = certs else {
        if on() {
            STATS[NOT_REACHED].fetch_add(parts.iter().map(|&(from, to)| pieces(shadow, from, to).count() as u64).sum(), Relaxed);
        }
        return parts;
    };
    let started = std::time::Instant::now();
    let copy = key(shadow);
    let (data, _, _) = shadow.bytes_at();
    let mut left: Vec<(usize, usize)> = Vec::new();
    let mut keep = |a: usize, b: usize| match left.last_mut() {
        Some(last) if last.1 == a => last.1 = b,
        _ => left.push((a, b)),
    };
    for (from, to) in parts {
        for (block, a, b) in pieces(shadow, from, to) {
            let Some(piece) = certs.piece(block, a, b) else {
                let earlier = certs.earlier.iter().any(|&(x, y)| x < b && a < y);
                STATS[if earlier { REFUSED_EARLIER } else { NOT_REACHED }].fetch_add(1, Relaxed);
                keep(a, b);
                continue;
            };
            if let Err(why) = copy_certify(copy, block, piece.gens) {
                STATS[match why {
                    Why::Written => REFUSED_WRITTEN,
                    Why::Landed => REFUSED_LANDED,
                }]
                .fetch_add(1, Relaxed);
                keep(a, b);
                continue;
            }
            STATS[ADOPTED].fetch_add(1, Relaxed);
            STATS[ADOPTED_BYTES].fetch_add((b - a) as u64, Relaxed);
            if verify() {
                // SAFETY: both hold the copy's length; nothing writes these
                // bytes of either now (a declared range, being prepared).
                let (now, ahead) = unsafe {
                    (std::slice::from_raw_parts(data.add(a), b - a), std::slice::from_raw_parts(snapshot.add(a), b - a))
                };
                if now != ahead {
                    snapshot_mismatch(copy, shadow, a, now, ahead);
                }
                // Taken the normal way all the same.
                keep(a, b);
                continue;
            }
            STATS[READ_NS_ADOPTED].fetch_add(piece.ns * (b - a) as u64 / (piece.hi - piece.lo).max(1) as u64, Relaxed);
        }
    }
    STATS[ADOPT_NS].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    left
}

/// The pieces of offsets `[from, to)` of a copy: (title block, from, to).
fn pieces(shadow: &Shadow, from: usize, to: usize) -> impl Iterator<Item = (usize, usize, usize)> {
    let (_, start, _) = shadow.bytes_at();
    let mut at = from;
    std::iter::from_fn(move || {
        if at >= to {
            return None;
        }
        let block = (start + at) / BLOCK;
        let next = ((block + 1) * BLOCK - start).min(to);
        let piece = (block, at, next);
        at = next;
        Some(piece)
    })
}

fn snapshot_mismatch(copy: usize, shadow: &Shadow, at: usize, now: &[u8], ahead: &[u8]) {
    let n = STATS[MISMATCHES].fetch_add(1, Relaxed) + 1;
    if n <= 16 || n.is_power_of_two() {
        let (_, start, _) = shadow.bytes_at();
        let first = now.iter().zip(ahead).position(|(a, b)| a != b).unwrap_or(0);
        tracing::warn!(
            n,
            copy = format_args!("{copy:#x}"),
            range = format_args!("{:#x}..{:#x}", start + at, start + at + now.len()),
            first = format_args!("{:#x}", start + at + first),
            differing = now.iter().zip(ahead).filter(|(a, b)| a != b).count(),
            "prepare ahead (verify): a certified snapshot taken ahead differs from the copy"
        );
    }
}

/// What a waiting submission's shaders write of copies in the PC's memory:
/// each copy once, with the ranges (offsets, joined) it declares.
pub(crate) type Plan = Vec<(Arc<Shadow>, Vec<(usize, usize)>)>;

// REFRESH_RANGES changes pending refreshes, not this plan of shader writes.
// Keep the declared intervals (no gap coalescing). Each refresh still calls
// changed() for only the bytes it copied; the untouched gaps retain their
// own certificates and adoption checks, on either side of an in-run flip.

/// The speculator's own state.
#[derive(Default)]
struct Speculator {
    /// Plans of the submissions in the line, by their number.
    plans: std::collections::BTreeMap<u64, Arc<Plan>>,
    /// The bumps when each plan was last walked.
    walked: HashMap<u64, u64>,
    made: u64,
    /// Buffers of snapshots that were let go of, for the next.
    pool: Vec<Vec<u8>>,
    /// When each copy was last in a plan looked at: a snapshot taken ahead of
    /// a copy none names any more goes (and the copy with it).
    seen: HashMap<usize, std::time::Instant>,
}

/// How long a snapshot taken ahead waits for its copy's declaration once no
/// waiting submission names the copy (the line's thread may be preparing the
/// one that does).
const UNNAMED: std::time::Duration = std::time::Duration::from_millis(100);

impl Speculator {
    /// One look at the line: the snapshots of the first [`depth`]
    /// submissions waiting, taken where they are not.
    fn pass(&mut self) {
        let mut window: Vec<(u64, Arc<Plan>)> = Vec::new();
        let plans = &mut self.plans;
        crate::queue::waiting(depth(), |number, lists| {
            let plan = plans.entry(number).or_insert_with(|| Arc::new(crate::host::ahead_plan(lists))).clone();
            window.push((number, plan));
        });
        self.plans.retain(|n, _| window.iter().any(|w| w.0 == *n));
        self.walked.retain(|n, _| window.iter().any(|w| w.0 == *n));
        let bumps = bumps();
        // What the submissions before each declare of the same copy.
        let mut earlier: ByKey<Vec<(usize, usize)>> = HashMap::new();
        let now = std::time::Instant::now();
        for (number, plan) in window {
            let again = self.walked.insert(number, bumps) != Some(bumps);
            for (copy, ranges) in plan.iter() {
                self.seen.insert(key(copy), now);
                let before = earlier.entry(key(copy)).or_default();
                if again {
                    self.take(copy, ranges, before);
                }
                before.extend(ranges.iter().copied());
            }
        }
        self.seen.retain(|_, at| now.duration_since(*at) < UNNAMED);
        let gone: Vec<Taken> = held(&TAKEN)
            .as_mut()
            .map(|m| {
                let keys: Vec<usize> = m.keys().copied().filter(|k| !self.seen.contains_key(k)).collect();
                keys.iter().filter_map(|k| m.remove(k)).collect()
            })
            .unwrap_or_default();
        for t in gone {
            self.let_go(t);
        }
    }

    /// Takes `ranges` (offsets) of `copy` into its snapshot taken ahead, but
    /// for those `earlier` (offsets an earlier submission declares) or a
    /// flight in the air writes, and those taken already and current.
    fn take(&mut self, copy: &Arc<Shadow>, ranges: &[(usize, usize)], earlier: &[(usize, usize)]) {
        let (data, start, len) = copy.bytes_at();
        if len > COPY_MOST || !copy.snapshotted() {
            return;
        }
        let k = key(copy);
        let found = held(&TAKEN).as_mut().and_then(|m| m.remove(&k));
        let mut taken = match found {
            Some(t) if Arc::ptr_eq(&t.copy, copy) => t,
            other => {
                if let Some(t) = other {
                    self.let_go(t);
                }
                if !self.room(len) {
                    return;
                }
                let at = self.pool.iter().position(|v| v.capacity() >= len && v.capacity() <= len.saturating_mul(4).max(1 << 20));
                let buf = at.map_or_else(|| Vec::with_capacity(len), |i| self.pool.swap_remove(i));
                TAKEN_BYTES.fetch_add(buf.capacity(), Relaxed);
                self.made += 1;
                STATS[SNAP_COPIES].fetch_add(1, Relaxed);
                Taken {
                    copy: copy.clone(),
                    buf,
                    certs: Certs::default(),
                    made: self.made,
                }
            }
        };
        let k2 = k;
        for &(from, to) in ranges {
            for (block, a, b) in pieces(copy, from, to) {
                if earlier.iter().any(|&(x, y)| x < b && a < y) || copy.writes_pending_in(start + a, start + b) {
                    if !taken.certs.earlier.iter().any(|&(x, y)| x <= a && b <= y) {
                        taken.certs.earlier.push((a, b));
                    }
                    continue;
                }
                if taken.certs.piece(block, a, b).is_some_and(|p| copy_certify(k2, block, p.gens).is_ok()) {
                    continue;
                }
                let gens = copy_gens(k2, block);
                let started = std::time::Instant::now();
                // SAFETY: the copy's mapping and the buffer both hold `len`
                // bytes and `b <= len`. The line's thread may be writing the
                // copy meanwhile: then a generation moves after its bytes
                // are in, and these are not adopted.
                unsafe { crate::shadow::copy_streaming(data.add(a), taken.buf.as_mut_ptr().add(a), b - a) };
                let ns = started.elapsed().as_nanos() as u64;
                let list = taken.certs.pieces.entry(block).or_default();
                list.retain(|p| p.hi <= a || b <= p.lo);
                list.push(Piece { lo: a, hi: b, gens, ns });
                STATS[STAGED].fetch_add(1, Relaxed);
                STATS[STAGED_BYTES].fetch_add((b - a) as u64, Relaxed);
            }
        }
        held(&TAKEN).get_or_insert_with(HashMap::new).insert(k, taken);
    }

    /// Room for a buffer of `len` bytes: the oldest snapshots taken ahead go
    /// if need be. Whether there is.
    fn room(&mut self, len: usize) -> bool {
        while TAKEN_BYTES.load(Relaxed) + len > BUDGET {
            let oldest = {
                let mut map = held(&TAKEN);
                let Some(map) = map.as_mut() else {
                    return false;
                };
                let Some(&k) = map.iter().min_by_key(|(_, t)| t.made).map(|(k, _)| k) else {
                    return false;
                };
                map.remove(&k)
            };
            if let Some(t) = oldest {
                self.let_go(t);
            }
        }
        true
    }

    fn let_go(&mut self, t: Taken) {
        TAKEN_BYTES.fetch_sub(t.buf.capacity(), Relaxed);
        if self.pool.len() < 8 {
            self.pool.push(t.buf);
        }
    }

    /// Switched off: everything taken ahead goes.
    fn clear(&mut self) {
        let all: Vec<Taken> = held(&TAKEN).as_mut().map(|m| m.drain().map(|(_, t)| t).collect()).unwrap_or_default();
        for t in all {
            self.let_go(t);
        }
        self.pool.clear();
        self.plans.clear();
        self.walked.clear();
        self.seen.clear();
    }
}

/// Something moved in the line: the speculator looks again (and is started,
/// the first time with the switch on).
pub(crate) fn wake() {
    if !on() {
        return;
    }
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        tracing::info!(
            depth = depth(),
            verify = verify(),
            "the snapshots of submissions waiting in the line are taken ahead by a thread of ours, and adopted under \
             their certificates (VICTORY_PREPARE_AHEAD)"
        );
        if let Err(e) = std::thread::Builder::new().name("victory-ahead".into()).spawn(speculate) {
            tracing::warn!(error = %e, "no thread to take snapshots ahead: they are taken as before");
        }
    });
    *held(&WAKE.0) = true;
    WAKE.1.notify_one();
}

static WAKE: (Mutex<bool>, Condvar) = (Mutex::new(false), Condvar::new());

fn speculate() {
    crate::cores::keep_helper_on_fast_cores("victory-ahead");
    let mut speculator = Speculator::default();
    loop {
        {
            let mut woken = held(&WAKE.0);
            if !*woken {
                // (The line also moves with nobody telling: a wait met.)
                woken = WAKE.1.wait_timeout(woken, std::time::Duration::from_millis(2)).unwrap_or_else(|e| e.into_inner()).0;
            }
            *woken = false;
        }
        if !on() {
            speculator.clear();
            continue;
        }
        let started = std::time::Instant::now();
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| speculator.pass())).is_err() {
            tracing::error!("prepare ahead: a look at the line panicked; what was taken ahead goes");
            speculator = Speculator::default();
            speculator.clear();
        }
        STATS[BUSY_NS].fetch_add(started.elapsed().as_nanos() as u64, Relaxed);
    }
}

/// For the frame-rate line, per frame.
pub(crate) fn line(frames: f64) {
    let s: Vec<f64> = STATS.iter().map(|s| s.swap(0, Relaxed) as f64 / frames.max(1.0)).collect();
    if !on() && s.iter().all(|&v| v == 0.0) {
        return;
    }
    let ms = |ns: f64| ns / 1e6;
    tracing::info!(
        "prepare ahead per frame (VICTORY_PREPARE_AHEAD): snapshots taken ahead {:.0} pieces of {:.0} copies, {:.1} MB; \
         adopted {:.0} pieces {:.1} MB in {:.0} buffers; refused: written since {:.0}, landed since {:.0}, earlier writer \
         {:.0}, not reached {:.0}; line's thread saved {:.2} ms (the speculator's copying of what was adopted {:.2} ms, less \
         {:.2} ms of checking); speculator busy {:.2} ms; verify mismatches {:.2} ({:.2} explained by a write after the asking); \
         epoch bumps {:.2}{}",
        s[STAGED],
        s[SNAP_COPIES],
        s[STAGED_BYTES] / 1e6,
        s[ADOPTED],
        s[ADOPTED_BYTES] / 1e6,
        s[ADOPTED_COPIES],
        s[REFUSED_WRITTEN],
        s[REFUSED_LANDED],
        s[REFUSED_EARLIER],
        s[NOT_REACHED],
        ms(s[READ_NS_ADOPTED] - s[ADOPT_NS]),
        ms(s[READ_NS_ADOPTED]),
        ms(s[ADOPT_NS]),
        ms(s[BUSY_NS]),
        s[MISMATCHES],
        s[MISMATCHES_EXPLAINED],
        s[EPOCHS],
        if verify() { " (verify: what is adopted is taken again the normal way and compared, nothing is saved)" } else { "" },
    );
}

#[cfg(test)]
pub(crate) fn mismatches() -> (u64, u64) {
    (STATS[MISMATCHES].load(Relaxed), STATS[MISMATCHES_EXPLAINED].load(Relaxed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watch::PAGE;
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE, VirtualAlloc,
    };

    const MEM_WRITE_WATCH: u32 = 0x20_0000;

    /// Write-watched memory of `len` bytes, kept for the process.
    pub(crate) fn watched(len: usize) -> usize {
        // SAFETY: a plain allocation.
        let at = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | MEM_WRITE_WATCH, PAGE_READWRITE) } as usize;
        assert_ne!(at, 0);
        at
    }

    /// A view of a section of `len` bytes, as the runtime tells of title
    /// memory; kept for the process.
    fn view(len: usize) -> usize {
        // SAFETY: a pagefile section, mapped read-write.
        let at = unsafe {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            let at = MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value as usize;
            crate::title_memory_section(section as usize, len as u64, true);
            crate::title_memory_remapped(at, len);
            crate::title_memory_view(at, len, section as usize, 0);
            at
        };
        assert_ne!(at, 0);
        at
    }

    fn poke(at: usize, v: u8) {
        // SAFETY: test memory of ours.
        unsafe { (at as *mut u8).write_volatile(v) };
    }

    /// Gens of `block` under which nothing is written meanwhile, by this
    /// test or another (other tests bump blocks, and the epoch, as they
    /// please): taken again until a certificate holds right after.
    fn quiet(block: usize) -> Gens {
        for _ in 0..1000 {
            let read = gens(block);
            if certify(block, read).is_ok() {
                return read;
            }
        }
        panic!("block {block:#x} is bumped all the time");
    }

    /// Asserts that `write`, after a read under `quiet` generations, fails
    /// the certificate, for `why`.
    fn fails(at: usize, why: Why, what: &str, write: impl FnOnce()) {
        let block = at / BLOCK;
        let read = quiet(block);
        write();
        assert_eq!(certify(block, read), Err(why), "{what}");
    }

    /// The title writes write-watched memory after the read: the asking
    /// that finds it fails the certificate. Not before: nothing told of it
    /// yet (the line's thread asks before it adopts).
    #[test]
    fn an_asking_that_finds_a_write_fails_the_certificate() {
        let p = watched(4 * PAGE);
        let end = p + 4 * PAGE;
        crate::watch::writes(p, end, false).expect("write-watched");
        // Nothing written: the asking leaves it certified.
        let mut held = false;
        for _ in 0..100 {
            let read = gens(p / BLOCK + 1);
            crate::watch::writes(p, end, false).expect("write-watched");
            held |= certify(p / BLOCK + 1, read).is_ok();
        }
        assert!(held, "an asking that finds nothing bumps nothing");
        fails(p + PAGE, Why::Written, "a write found by an asking", || {
            poke(p + PAGE + 8, 1);
            crate::watch::writes(p, end, false).expect("write-watched");
        });
        // The submission's one asking (`ask_once`), which answers the
        // refreshes from the journal.
        fails(p + 2 * PAGE, Why::Written, "a write found by the submission's one asking", || {
            poke(p + 2 * PAGE + 8, 1);
            crate::watch::ask_once(&[(p, end), (p + 2 * PAGE, p + 3 * PAGE)]);
            crate::watch::ask_once_end();
        });
        // Our own write while a submission's asking stands (`watch::wrote`).
        fails(p + 3 * PAGE, Why::Written, "our own write told to the journal", || {
            poke(p + 3 * PAGE, 2);
            crate::watch::wrote(p + 3 * PAGE, 1);
        });
        // A title buffer copy done at submission, its bytes in.
        fails(p + 3 * PAGE, Why::Written, "a copy of ours into title memory", || {
            crate::host::copy_mapped((p + 3 * PAGE) as *mut u8, [9u8; 64].as_ptr(), 64, true)
        });
    }

    /// The title writes a guarded view block: the fault fails the
    /// certificate at once, the bytes not in yet.
    #[test]
    fn a_guard_fault_fails_the_certificate() {
        let v = view(2 * BLOCK);
        // Guarded: read-only by our hand.
        crate::watch::writes(v, v + 2 * BLOCK, true).expect("a view");
        crate::watch::writes(v, v + 2 * BLOCK, true).expect("a view");
        fails(v + BLOCK, Why::Written, "a guard fault", || poke(v + BLOCK + 64, 3));
        crate::title_memory_unmapping(v, 2 * BLOCK);
    }

    /// The kernel's writes (a file read into title memory) and
    /// DirectStorage's into physical pages.
    #[test]
    fn kernel_and_direct_storage_writes_fail_the_certificate() {
        let p = watched(4 * PAGE);
        fails(p, Why::Written, "the kernel about to write", || crate::watch::writing(p + 10, 100));
        let block = (p + PAGE) / BLOCK;
        let kernel = crate::watch::kernel_writing(p + PAGE, 100);
        // Its end too: the bytes are in only then.
        let read = quiet(block);
        drop(kernel);
        assert_eq!(certify(block, read), Err(Why::Written), "the kernel's write ended");
        fails(p + 2 * PAGE, Why::Written, "DirectStorage's pages", || crate::title_memory_written(p + 2 * PAGE, 4096, true));
        fails(p + 3 * PAGE, Why::Written, "a read to a plain address ended", || {
            crate::title_memory_written(p + 3 * PAGE, 4096, false)
        });
    }

    /// What shaders wrote put into title memory: before (`landing`), beside
    /// a guard (`landed_beside`), and after the bytes are in (the writers').
    #[test]
    fn a_landing_fails_the_certificate() {
        let p = watched(4 * PAGE);
        fails(p, Why::Landed, "a landing about to write", || crate::watch::landing(p + 64, 64));
        fails(p + PAGE, Why::Landed, "a landing beside a guard", || {
            let page = (p + PAGE) / 4096;
            crate::watch::landed_beside(&[page], &[(page * 4096, 4096)]);
        });
        fails(p + 2 * PAGE, Why::Landed, "a landing's bytes in", || {
            crate::shadow::Shadow::put(p + 2 * PAGE, &[0; 64], &[5; 64]);
        });
        fails(p + 3 * PAGE, Why::Landed, "a landing's bytes in, by the kernel's write", || {
            crate::host::write_mapped((p + 3 * PAGE) as *mut u8, [9u8; 64].as_ptr(), 64)
        });
    }

    /// The title's bytes put into a copy under shader writes.
    #[test]
    fn merging_under_writes_fails_the_certificate() {
        let p = watched(4 * PAGE);
        poke(p, 1);
        let data = Box::leak(vec![0u8; 4 * PAGE].into_boxed_slice()).as_mut_ptr();
        let copy = crate::shadow::Shadow::unbacked(p as u64, data, (4 * PAGE) as u64, false);
        copy.update(p, 4 * PAGE);
        copy.writing(p, 2 * PAGE);
        crate::shadow::take_snapshots();
        poke(p + PAGE + 5, 7);
        // Found by an asking first: only the merge is left to bump.
        crate::watch::writes(p, p + 4 * PAGE, true).expect("write-watched");
        fails(p + PAGE, Why::Landed, "the title's bytes merged under shader writes", || {
            let mut runs = usize::MAX;
            assert!(!copy.merge_under_writes(p, 2 * PAGE, &mut runs), "merged, nothing left to settle");
        });
        // SAFETY: the copy's bytes.
        assert_eq!(unsafe { data.add(PAGE + 5).read() }, 7);
        copy.copy_back_done(&[(p, p + 2 * PAGE)]);
    }

    /// Mapping, unmapping, freeing, allocating, splitting.
    #[test]
    fn mapping_changes_fail_the_certificate() {
        let p = watched(8 * PAGE);
        fails(p, Why::Written, "mapped", || crate::title_memory_remapped(p, PAGE));
        fails(p + PAGE, Why::Written, "unmapped", || crate::title_memory_unmapping(p + PAGE, PAGE));
        fails(p + 2 * PAGE, Why::Written, "freed", || crate::title_memory_freed(p + 2 * PAGE, PAGE));
        fails(p + 3 * PAGE, Why::Written, "allocated", || crate::title_memory_allocated(p + 3 * PAGE, PAGE));
        fails(p + 4 * PAGE, Why::Written, "split", || crate::title_memory_splitting(p + 4 * PAGE, PAGE));
        // The whole allocation, freed with no length.
        fails(p + 7 * PAGE, Why::Written, "freed whole", || {
            crate::watch::writes(p, p + 8 * PAGE, true).expect("write-watched");
            crate::title_memory_freed(p, 0);
        });
    }

    /// A range too long to bump block by block bumps every certificate.
    #[test]
    fn a_huge_range_bumps_every_certificate() {
        let p = watched(PAGE);
        // (As `watch::writing` bumps for an `fread` of a saturated length.)
        fails(p, Why::Written, "a range of 2 GiB", || written(0x10_0000_0000, 2 << 30));
    }

    /// The ranged form: every block's generations, in order.
    #[test]
    fn a_range_is_certified_block_by_block() {
        let p = watched(3 * PAGE);
        let (from, to) = (p + 100, p + 2 * PAGE + 100);
        let mut held = false;
        for _ in 0..1000 {
            let read = gens_of(from, to);
            assert_eq!(read.len(), 3);
            if certify_range(from, to, &read).is_ok() {
                held = true;
                written(p + 2 * PAGE, 1);
                assert_eq!(certify_range(from, to, &read), Err(Why::Written));
                assert_eq!(certify_range(from, to, &read[..2]), Err(Why::Written), "too few");
                break;
            }
        }
        assert!(held);
    }

    /// A block read ahead is adopted while nothing wrote it, is refused once
    /// something did, and under `verify` the bytes read the normal way go
    /// out and a difference is counted.
    #[test]
    fn staging_is_adopted_under_its_certificate_and_verified() {
        let p = watched(2 * PAGE);
        for i in 0..2 * PAGE {
            poke(p + i, i as u8);
        }
        crate::watch::writes(p, p + 2 * PAGE, false).expect("write-watched");
        let block = p / BLOCK;
        let mut out = vec![0u8; 300];
        let mut adopted = false;
        for _ in 0..1000 {
            let staged = read_block(block).expect("no mapping changes here");
            if adopt(&staged, block, out.as_mut_ptr(), p + 1000, 300, 0).is_ok() {
                adopted = true;
                break;
            }
        }
        assert!(adopted);
        assert!(out.iter().enumerate().all(|(i, &b)| b == (1000 + i) as u8));
        // A write found by an asking: refused.
        let staged = loop {
            let staged = read_block(block).unwrap();
            if certify(block, staged.gens()).is_ok() {
                break staged;
            }
        };
        poke(p + 1000, 0xEE);
        crate::watch::writes(p, p + 2 * PAGE, false).expect("write-watched");
        assert_eq!(adopt(&staged, block, out.as_mut_ptr(), p + 1000, 300, 0), Err(Why::Written));
        // A write nobody told of (a missed bump): verify catches it, and the
        // normal bytes go out.
        let _one = crate::flip::tests::Restore::new(Vec::new());
        VERIFY_IN_TEST.store(true, Relaxed);
        let before = mismatches();
        let mut caught = false;
        for _ in 0..1000 {
            let staged = read_block(block).unwrap();
            SKIP_BUMPS.set(true);
            poke(p + 1001, staged.bytes[1001] ^ 0x5A);
            let want = staged.bytes[1001] ^ 0x5A;
            let done = adopt(&staged, block, out.as_mut_ptr(), p + 1000, 300, 0);
            SKIP_BUMPS.set(false);
            // Told now, as the next asking would.
            crate::watch::writes(p, p + 2 * PAGE, false).expect("write-watched");
            if done.is_ok() {
                assert_eq!(out[1], want, "verify gives the normal bytes");
                caught = true;
                break;
            }
        }
        VERIFY_IN_TEST.store(false, Relaxed);
        assert!(caught);
        let after = mismatches();
        assert!(after.0 + after.1 > before.0 + before.1, "the mismatch is counted");
    }

    // Step 2: snapshots taken ahead.

    const LEN: usize = 4 * PAGE;

    /// A copy in the PC's memory of write-watched title memory, brought up
    /// to date.
    fn snapshotted_copy() -> (usize, Arc<Shadow>) {
        let p = watched(LEN);
        for i in 0..LEN {
            poke(p + i, (i * 7 + 3) as u8);
        }
        let data = Box::leak(vec![0u8; LEN].into_boxed_slice()).as_mut_ptr();
        let copy = Shadow::unbacked(p as u64, data, LEN as u64, false);
        copy.update(p, LEN);
        (p, copy)
    }

    fn adopted() -> u64 {
        STATS[ADOPTED].load(Relaxed)
    }

    /// One submission's snapshot of all of `copy` with a snapshot taken ahead
    /// of it (`write` comes between the two), as the line's thread takes it:
    /// whether the snapshot holds what the copy holds, and the pieces
    /// adopted. Several tries, for other tests bump the epoch now and then.
    fn round(p: usize, copy: &Arc<Shadow>, earlier: &[(usize, usize)], write: &dyn Fn()) -> (bool, u64) {
        let mut speculator = Speculator::default();
        speculator.take(copy, &[(0, LEN)], earlier);
        write();
        copy.update(p, LEN);
        let before = adopted();
        copy.writing(p, LEN);
        crate::shadow::take_snapshots();
        let (data, _, _) = copy.bytes_at();
        // SAFETY: the copy's bytes.
        let now = unsafe { std::slice::from_raw_parts(data, LEN) }.to_vec();
        let same = copy.snapshot_of(0, LEN) == now;
        let pieces = adopted() - before;
        copy.copy_back_done(&[(p, p + LEN)]);
        speculator.clear();
        (same, pieces)
    }

    fn switched_on() -> crate::flip::tests::Restore {
        let restore = crate::flip::tests::Restore::new(vec![&victory_core::flip::PREPARE_AHEAD]);
        victory_core::flip::PREPARE_AHEAD.set(victory_core::flip::Side::B);
        restore
    }

    /// End to end: the snapshot taken through the speculator is the one
    /// taken directly, and what a refresh changed since is not adopted.
    #[test]
    fn a_snapshot_through_the_speculator_is_the_direct_one() {
        let _on = switched_on();
        let (p, copy) = snapshotted_copy();
        let mut all = 0;
        for _ in 0..20 {
            let (same, pieces) = round(p, &copy, &[], &|| {});
            assert!(same, "nothing written");
            all = all.max(pieces);
            if all == 4 {
                break;
            }
        }
        assert_eq!(all, 4, "all four pieces adopted");
        // The title writes the second piece; the refresh takes it into the
        // copy: that piece is taken again, the others adopted.
        let mut most = 0;
        for i in 0..20u8 {
            let (same, pieces) = round(p, &copy, &[], &|| poke(p + PAGE + 77, i.wrapping_mul(13) ^ 0xA5));
            assert!(same, "a piece the refresh wrote");
            most = most.max(pieces);
            if most == 3 {
                break;
            }
        }
        assert_eq!(most, 3);
    }

    /// The writers of a copy's bytes other than a refresh: the card's (the
    /// submission that declared them done) and the title's merged under
    /// shader writes.
    #[test]
    fn landings_into_the_copy_refuse_a_snapshot_taken_ahead() {
        let _on = switched_on();
        let (p, copy) = snapshotted_copy();
        let landed = STATS[REFUSED_LANDED].load(Relaxed);
        let (same, pieces) = round(p, &copy, &[], &|| {
            // As the card's write into the copy, done with its submission.
            let (data, _, _) = copy.bytes_at();
            // SAFETY: the copy's bytes.
            unsafe { (data.add(2 * PAGE + 5) as *mut u8).write_volatile(0x77) };
            copy_landed(&copy, 2 * PAGE, 2 * PAGE + 6);
        });
        assert!(same);
        assert!(pieces <= 3, "the landed piece is taken again");
        assert!(STATS[REFUSED_LANDED].load(Relaxed) > landed);
    }

    /// What an earlier submission writes is not taken ahead, and is taken as
    /// before.
    #[test]
    fn what_an_earlier_submission_writes_is_left_out() {
        let _on = switched_on();
        let (p, copy) = snapshotted_copy();
        let earlier = STATS[REFUSED_EARLIER].load(Relaxed);
        let (same, pieces) = round(p, &copy, &[(PAGE + 10, PAGE + 20)], &|| {});
        assert!(same);
        assert!(pieces <= 3);
        assert!(STATS[REFUSED_EARLIER].load(Relaxed) > earlier);
    }

    /// A missed bump (the refresh's, on purpose): the stale piece is adopted
    /// and the snapshot is wrong, which the end-to-end compare above would
    /// catch; verify finds it and takes the copy's bytes.
    #[test]
    fn a_missed_bump_is_caught() {
        let _on = switched_on();
        let (p, copy) = snapshotted_copy();
        let mut wrong = false;
        for i in 0..20u8 {
            let (same, _) = round(p, &copy, &[], &|| {
                poke(p + 3 * PAGE + 9, i ^ 0x3C);
                SKIP_BUMPS.set(true);
                copy.update(p, LEN);
                SKIP_BUMPS.set(false);
            });
            if !same {
                wrong = true;
                break;
            }
        }
        assert!(wrong, "without the bump a stale snapshot is adopted");
        VERIFY_IN_TEST.store(true, Relaxed);
        let before = mismatches().0;
        let mut caught = false;
        for i in 0..20u8 {
            let (same, _) = round(p, &copy, &[], &|| {
                poke(p + 3 * PAGE + 9, i ^ 0xC3);
                SKIP_BUMPS.set(true);
                copy.update(p, LEN);
                SKIP_BUMPS.set(false);
            });
            assert!(same, "verify takes the copy's bytes");
            if mismatches().0 > before {
                caught = true;
                break;
            }
        }
        VERIFY_IN_TEST.store(false, Relaxed);
        assert!(caught, "verify counts the mismatch");
    }
}
