//! The upload pipe (`VICTORY_UPLOAD_PIPE=1`; off by default, flippable
//! in-run with `VICTORY_FLIP=upload_pipe`): a submission's refreshes of host
//! copies and its ranges shaders write, off the submitting thread.
//!
//! Ported from next 6c9d6bc0 (`crate::upload` there; `crate::upload` here is
//! the upload memory of lists). What base already did, and so is not ported:
//! one write-watch asking for the whole submission (`VICTORY_ASK_ONCE`), the
//! copies of a flush spread over the kept threads (`VICTORY_WIDE_REFRESH`),
//! long runs of one copy cut into parts on those threads
//! (`Shadow::take_all`), view memory known clean by its bits with no guard
//! asked (`VICTORY_LIGHT_REFRESH`), and snapshots taken together on the kept
//! threads before the lists go to the card (`VICTORY_WIDE_BACK`). Next's
//! byte planning (`Shadow::plan_update`) and merged guarding
//! (`watch::guard_ahead`) are left out: base's refresh sends only changed
//! dwords of copies in the card's memory, skips what a landing wrote and
//! keeps the partial-page notes (`Shadow::take`, `copy_stale`), which a
//! plan of bytes would bypass; and base's guards already skip clean blocks
//! without a protection call.
//!
//! What all of that still did on the submitting thread, one step after the
//! other: the refresh ahead of the steps (the copies the submission's
//! shaders write, or everything with `VICTORY_REFRESH_FRONT`) blocked the
//! steps until its last copy was in, and every range shaders write (`Step::
//! GpuWrite`) refreshed its copy and noted its snapshot first. With the
//! pipe one thread, the walker (`victory-upload`), takes that work in the
//! order the submission's steps give it:
//! - the refresh in front of the steps (`front`: as
//!   `VICTORY_REFRESH_FRONT=1`, everything the submission refreshes up to
//!   each copy's first write by shaders): the copies told unchanged
//!   (`Shadow::nothing_new`) are left out, the rest go to the kept copy
//!   threads in pieces of a few copies each (`Shadow::update`: asking,
//!   guarding and copying, as without the pipe);
//! - a range shaders write (`writing`): once that copy's pieces are in, its
//!   pending refresh, then `Shadow::writing` (snapshot).
//!
//! The submitting thread goes on with its steps meanwhile (fills, textures,
//! the ranges shaders write). It waits for the pipe (and helps with the
//! pieces while it waits) before a step that writes title memory (the
//! title's buffer copies, our work on title memory: the refreshes before it
//! must read what was there before it), before our host work (`Step::Host`),
//! at every flush of the refreshes left, and before the lists go to the
//! card. What a later step reads that an earlier one writes is so seen: the
//! pipe keeps the steps' order per copy and waits for a copy's pieces before
//! its snapshot, title writes wait for all earlier reads, and nothing else
//! on the submitting thread reads the host copies or their notes until the
//! pipe is waited for.
//!
//! A range shaders write whose copy has nothing in the pipe and nothing to
//! refresh is noted on the submitting thread at once, as without the pipe
//! (thousands a frame, nearly all declared before).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::shadow::Shadow;
use crate::refresh_ranges::Ranges;

/// `VICTORY_UPLOAD_PIPE=1`; in-run `VICTORY_FLIP` overrides it. Read once
/// per submission (`Batch::pipe`): the pipe is idle between submissions.
pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env = *ENV.get_or_init(|| {
        let on = std::env::var_os("VICTORY_UPLOAD_PIPE").is_some_and(|v| v == "1");
        if on {
            tracing::info!(
                "refreshes of host copies and the ranges shaders write go to the upload pipe's thread (VICTORY_UPLOAD_PIPE=1)"
            );
        }
        on
    });
    victory_core::flip::UPLOAD_PIPE.on(env)
}

/// Whether the submitting thread waits, before a title buffer copy (or a copy
/// at its place done at submission), only for what the pipe has that reads
/// the pages it writes or refreshes the copies it is to refresh next
/// (`VICTORY_PIPE_WAIT_OVERLAP=1`; off by default, flippable in-run). Read
/// once per submission, with [`on`].
///
/// Without it every such step drained the whole pipe: about 261 waits a
/// frame through `Batch::title_written`, some 9 ms of the submitting thread,
/// 4 ms of it asleep (profile of the water mission). With it the pipe's
/// work names what it holds ([`Claim`]): the title pages it reads, whole
/// pages of [`crate::watch::PAGE`], and the copies it refreshes or notes. A
/// title write waits for every claim on its pages (and the pages that show
/// the same memory elsewhere), so a refresh sent before it never reads what
/// it writes, and one sent after it runs after it; the refreshes the
/// submitting thread does next wait for every claim on their copies, so no
/// two refreshes of a copy run at once. Steps of ours, host work, and the
/// end of the submission still wait for all of it.
pub(crate) fn overlap() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    victory_core::flip::PIPE_WAIT_OVERLAP.on(*ENV.get_or_init(|| crate::switch::on("VICTORY_PIPE_WAIT_OVERLAP")))
}

/// What work sent to the pipe holds until it is done ([`overlap`]): title
/// pages it reads (page numbers, `[first, last)`, in order and joined) and
/// copies (by [`key`], in order) it writes.
#[derive(Default)]
struct Claim {
    pages: Vec<(usize, usize)>,
    copies: Vec<usize>,
}

impl Claim {
    fn of<'a>(spans: impl Iterator<Item = (&'a Arc<Shadow>, usize, usize)>) -> Claim {
        let mut claim = Claim::default();
        for (shadow, from, to) in spans {
            claim.pages.push(pages(from, to));
            claim.copies.push(key(shadow));
        }
        claim.pages = joined(std::mem::take(&mut claim.pages));
        claim.copies.sort_unstable();
        claim
    }

    fn meets(&self, pages: &[(usize, usize)], copies: &[usize]) -> bool {
        let page = |r: &(usize, usize)| {
            let at = self.pages.partition_point(|c| c.1 <= r.0);
            self.pages.get(at).is_some_and(|c| c.0 < r.1)
        };
        pages.iter().any(page) || copies.iter().any(|c| self.copies.binary_search(c).is_ok())
    }
}

/// The whole pages of title memory `[from, to)` lies in.
fn pages(from: usize, to: usize) -> (usize, usize) {
    use crate::watch::PAGE;
    (from / PAGE, to.max(from + 1).div_ceil(PAGE))
}

/// Ranges in order, those that overlap or touch as one.
fn joined(mut ranges: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    ranges.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (a, b) in ranges {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    out
}

/// A claim held until dropped (also when its work panics).
struct Held(&'static Pipe, u64);

impl Drop for Held {
    fn drop(&mut self) {
        let mut s = self.0.lock();
        s.claims.remove(&self.1);
        s.idle_now();
        drop(s);
        self.0.done.notify_all();
    }
}

/// Copies to a piece of work on the copy threads, for a big front: most of
/// them are told unchanged in a moment, and a piece costs a wake-up.
const PIECE_COPIES: usize = 32;
/// Fronts of more copies than this are told unchanged on the copy threads,
/// not by the walker (`Batch::refresh_front`'s `FEW`).
const FEW: usize = 256;

/// Work for the walker, run in the order sent.
type Work = Box<dyn FnOnce(&'static Pipe) + Send>;

struct State {
    queue: VecDeque<Work>,
    /// The walker holds work it took.
    walking: bool,
    /// Pieces sent to the copy threads and not done, in all and by copy.
    pieces: usize,
    by_copy: HashMap<usize, usize>,
    /// When work was first sent since the sender last waited: the pipe's
    /// busy time, what the sender would have waited without it.
    since: Option<std::time::Instant>,
    /// What work under way holds ([`overlap`]), by number.
    claims: HashMap<u64, Claim>,
    claimed: u64,
    /// Since when the sender went on while the pipe was busy ([`wait_for`]),
    /// until the pipe was idle or waited for whole.
    ahead: Option<std::time::Instant>,
    /// Tests: the walker ends once the queue is empty.
    stop: bool,
}

impl State {
    fn idle(&self) -> bool {
        self.queue.is_empty() && !self.walking && self.pieces == 0
    }

    /// Ends the time the sender was ahead of the pipe, if it is idle.
    fn idle_now(&mut self) {
        if self.idle()
            && let Some(ahead) = self.ahead.take()
        {
            add(U::AheadUs, ahead.elapsed().as_micros() as u64);
        }
    }
}

/// The walker's queue and what is under way.
pub(crate) struct Pipe {
    state: Mutex<State>,
    /// Work was sent.
    more: Condvar,
    /// A piece ended or the walker went idle.
    done: Condvar,
    /// No walker thread could be made: work runs on the sender.
    inline: bool,
}

impl Pipe {
    fn new(inline: bool) -> Pipe {
        Pipe {
            state: Mutex::new(State {
                queue: VecDeque::new(),
                walking: false,
                pieces: 0,
                by_copy: HashMap::new(),
                since: None,
                claims: HashMap::new(),
                claimed: 0,
                ahead: None,
                stop: false,
            }),
            more: Condvar::new(),
            done: Condvar::new(),
            inline,
        }
    }

    /// A pipe and its walker thread, kept for the rest of the process.
    fn start(name: &str) -> &'static Pipe {
        let pipe: &'static Pipe = Box::leak(Box::new(Pipe::new(false)));
        match std::thread::Builder::new().name(name.into()).spawn(move || pipe.walk()) {
            Ok(_) => pipe,
            Err(e) => {
                tracing::warn!(error = %e, "upload pipe: no walker thread, the submitting thread does its work");
                Box::leak(Box::new(Pipe::new(true)))
            }
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn walk(&'static self) {
        crate::cores::keep_helper_on_fast_cores("victory-upload");
        loop {
            let work = {
                let mut s = self.lock();
                loop {
                    if let Some(work) = s.queue.pop_front() {
                        s.walking = true;
                        break work;
                    }
                    if s.walking {
                        s.walking = false;
                        s.idle_now();
                        self.done.notify_all();
                    }
                    if s.stop {
                        return;
                    }
                    s = self.more.wait(s).unwrap_or_else(|e| e.into_inner());
                }
            };
            let started = std::time::Instant::now();
            let _walking = crate::timeline::span("the upload pipe's walker");
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(self))).is_err() {
                tracing::error!("upload pipe: a piece of the walker's work panicked");
            }
            add(U::WalkUs, started.elapsed().as_micros() as u64);
        }
    }

    /// Runs `work` on the walker after what was sent before.
    fn send(&'static self, work: Work) {
        if self.inline {
            self.lock().since.get_or_insert_with(std::time::Instant::now);
            work(self);
            return;
        }
        {
            let mut s = self.lock();
            s.since.get_or_insert_with(std::time::Instant::now);
            s.queue.push_back(work);
        }
        self.more.notify_one();
    }

    /// From the walker: `job` (a refresh of `copies`, by [`key`]) on a copy
    /// thread. (Next: one copy's bytes to a piece; here a piece refreshes a
    /// few copies whole, `Shadow::update` cutting long runs itself.)
    fn piece(&'static self, copies: Vec<usize>, job: impl FnOnce() + Send + 'static) {
        {
            let mut s = self.lock();
            s.pieces += 1;
            for &copy in &copies {
                *s.by_copy.entry(copy).or_insert(0) += 1;
            }
        }
        // Counted down even if the job panics.
        struct Done(&'static Pipe, Vec<usize>);
        impl Drop for Done {
            fn drop(&mut self) {
                let mut s = self.0.lock();
                s.pieces -= 1;
                for copy in &self.1 {
                    if let Some(n) = s.by_copy.get_mut(copy) {
                        *n -= 1;
                        if *n == 0 {
                            s.by_copy.remove(copy);
                        }
                    }
                }
                s.idle_now();
                self.0.done.notify_all();
            }
        }
        crate::shadow::wide_spawn(Box::new(move || {
            let _done = Done(self, copies);
            let started = std::time::Instant::now();
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)).is_err() {
                tracing::error!("upload pipe: a copy panicked");
            }
            add(U::PieceUs, started.elapsed().as_micros() as u64);
        }));
    }

    /// Returns once `ready` holds, running the copy threads' queued work
    /// meanwhile; the microseconds spent on that work.
    fn until(&self, ready: impl Fn(&State) -> bool) -> u64 {
        let mut helped = 0;
        loop {
            if ready(&self.lock()) {
                return helped;
            }
            let started = std::time::Instant::now();
            if crate::shadow::wide_help() {
                helped += started.elapsed().as_micros() as u64;
                continue;
            }
            let s = self.lock();
            if ready(&s) {
                return helped;
            }
            // Woken by a piece's end or the walker going idle; a short
            // sleep at most, to help with pieces sent meanwhile.
            let _ = self
                .done
                .wait_timeout(s, std::time::Duration::from_millis(1))
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Whether nothing is queued or walked and none of `copy`'s pieces is
    /// under way. Only the sender queues work, so it stays so until it
    /// sends again.
    fn idle_for(&self, copy: usize) -> bool {
        let s = self.lock();
        s.queue.is_empty() && !s.walking && !s.by_copy.contains_key(&copy)
    }

    /// Waits until all that was sent is done, pieces included: the
    /// microseconds waited, of them those spent helping, and the pipe's
    /// busy time since the sender last waited.
    fn wait(&self) -> (u64, u64, u64) {
        let started = std::time::Instant::now();
        if let Some(ahead) = self.lock().ahead.take() {
            add(U::AheadUs, ahead.elapsed().as_micros() as u64);
        }
        let helped = self.until(|s| s.queue.is_empty() && !s.walking && s.pieces == 0);
        let busy = self.lock().since.take().map_or(0, |since| since.elapsed().as_micros() as u64);
        (started.elapsed().as_micros() as u64, helped, busy)
    }

    /// Holds `claim` until what is returned is dropped.
    fn claim(&'static self, claim: Claim) -> Held {
        let mut s = self.lock();
        s.claimed += 1;
        let id = s.claimed;
        s.claims.insert(id, claim);
        Held(self, id)
    }

    /// Waits until no claim meets `pages` or `copies`: the microseconds
    /// waited, of them those spent helping, and whether the pipe was busy
    /// when this went on.
    fn wait_for(&self, pages: &[(usize, usize)], copies: &[usize]) -> (u64, u64, bool) {
        let started = std::time::Instant::now();
        let meets = |s: &State| s.claims.values().any(|c| c.meets(pages, copies));
        let helped = self.until(|s| !meets(s));
        let mut s = self.lock();
        let busy = !s.idle();
        if busy {
            s.ahead.get_or_insert(std::time::Instant::now());
        }
        (started.elapsed().as_micros() as u64, helped, busy)
    }

    /// From the walker: waits until `copy`'s pieces are in.
    fn wait_copy(&self, copy: usize) {
        self.until(|s| !s.by_copy.contains_key(&copy));
    }

    #[cfg(test)]
    fn stop(&self) {
        self.lock().stop = true;
        self.more.notify_all();
    }
}

fn pipe() -> &'static Pipe {
    static PIPE: OnceLock<&'static Pipe> = OnceLock::new();
    PIPE.get_or_init(|| Pipe::start("victory-upload"))
}

fn key(shadow: &Arc<Shadow>) -> usize {
    Arc::as_ptr(shadow) as usize
}

/// Copies and the range of each to refresh (title addresses, from, to).
pub(crate) type Spans = Vec<(Arc<Shadow>, Ranges)>;

/// The refresh in front of a submission's steps (`Batch::refresh_front`):
/// done by the walker and the copy threads after what was sent before.
/// `claim`: its work names what it holds ([`overlap`]).
pub(crate) fn front(spans: Spans, claim: bool) {
    if spans.is_empty() {
        return;
    }
    add(U::Fronts, 1);
    for (_, ranges) in &spans { ranges.note(); }
    let p = pipe();
    let held = claim.then(|| p.claim(Claim::of(spans.iter().flat_map(|(s, rs)| rs.iter().map(move |&(a, b)| (s, a, b))))));
    p.send(Box::new(move |p| front_now(p, spans, held)));
}

/// Shaders write `[address, address + len)` of `shadow`'s copy: its
/// pending refresh (`range`, from, to) first, then `Shadow::writing`.
/// `claim`: its work names what it holds ([`overlap`]).
pub(crate) fn writing(shadow: &Arc<Shadow>, range: Option<Ranges>, address: usize, len: usize, claim: bool) {
    let p = pipe();
    if range.is_none() && p.idle_for(key(shadow)) {
        add(U::WritesHere, 1);
        writing_now(shadow, address, len);
        return;
    }
    add(U::Writes, 1);
    if let Some(ranges) = &range { ranges.note(); }
    let held = claim.then(|| {
        p.claim(Claim {
            pages: range.as_ref().map(|rs| joined(rs.iter().map(|&(from, to)| pages(from, to)).collect())).unwrap_or_default(),
            copies: vec![key(shadow)],
        })
    });
    let shadow = shadow.clone();
    p.send(Box::new(move |p| {
        let _held = held;
        // The front's pieces of this copy first: its refresh and snapshot
        // see their bytes, and no two refreshes of one copy run at once.
        p.wait_copy(key(&shadow));
        if let Some(ranges) = range {
            for &(from, to) in ranges.iter() {
                if !(crate::watch::light() && shadow.nothing_new(from, to - from)) {
                    update(&shadow, from, to);
                }
            }
        }
        writing_now(&shadow, address, len);
    }));
}

/// Waits until all that was sent is done (before a step that writes title
/// memory or runs host work, at a flush, and before the lists go to the
/// card): the microseconds the submitting thread waited.
pub(crate) fn wait() -> u64 {
    let (waited, helped, busy) = pipe().wait();
    add(U::Waits, 1);
    add(U::WaitUs, waited);
    add(U::HelpUs, helped);
    add(U::BusyUs, busy);
    waited
}

/// With [`overlap`], before a step that writes title memory `written`
/// (address ranges; the pages that show the same memory at other addresses
/// are added here) and then refreshes `copies` (by address of the host copy)
/// on the submitting thread: waits for the work of the pipe that reads those
/// pages or holds those copies, not for the rest. The microseconds waited.
pub(crate) fn wait_for(written: &[(usize, usize)], copies: &[usize]) -> u64 {
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for &(from, to) in written {
        ranges.push(pages(from, to));
        for (_, others) in crate::inplace::shown_elsewhere(from, to) {
            for other in others {
                ranges.push(pages(other, other + 1));
            }
        }
    }
    wait_for_pages(&joined(ranges), copies)
}

/// As `wait_for`, when the caller already expanded every physical alias.
/// Keep a single page range inline and do not enumerate aliases again.
pub(crate) fn wait_for_aliases(written: &[(usize, usize)], copies: &[usize]) -> u64 {
    let mut ranges = Ranges::default();
    for &(from, to) in written {
        if from < to {
            let (first, last) = pages(from, to);
            ranges.push(first, last, 0);
        }
    }
    wait_for_pages(ranges.as_slice(), copies)
}

/// Hold a real pipe claim while an isolated host test exercises its waits.
#[cfg(test)]
pub(crate) fn hold_for_test(written: &[(usize, usize)], copies: &[usize]) -> impl Drop {
    pipe().claim(Claim {
        pages: written.iter().map(|&(a, b)| pages(a, b)).collect(),
        copies: copies.to_vec(),
    })
}

fn wait_for_pages(pages: &[(usize, usize)], copies: &[usize]) -> u64 {
    let (waited, helped, busy) = pipe().wait_for(pages, copies);
    add(U::OverlapWaits, 1);
    add(U::OverlapUs, waited);
    add(U::HelpUs, helped);
    if busy {
        add(U::WentOn, 1);
    }
    waited
}

fn writing_now(shadow: &Shadow, address: usize, len: usize) {
    #[cfg(feature = "diagnostics")]
    let snapshot = std::time::Instant::now();
    shadow.writing(address, len);
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::GpuWrites, 1);
        add(C::SnapshotUs, snapshot.elapsed().as_micros() as u64);
    }
}

/// `Batch::update` on the pipe's threads: brings `[from, to)` of a copy up
/// to date. Its bytes count on the frame line's copies, its time not (the
/// submitting thread's waits for the pipe do).
fn update(shadow: &Shadow, from: usize, to: usize) {
    let started = std::time::Instant::now();
    let _one = crate::timeline::span("a copy's refresh");
    let copied = shadow.update(from, to - from);
    #[cfg(feature = "diagnostics")]
    crate::copystat::range(from, to - from, started.elapsed().as_micros() as u64, 0);
    crate::host::PREPARING[1].fetch_add(copied as u64, Relaxed);
    add(U::Copies, 1);
    add(U::CopyBytes, copied as u64);
    add(U::CopyUs, started.elapsed().as_micros() as u64);
}

/// On the walker: the front's copies, the unchanged left out (here if they
/// are few, on the copy threads beside the others if many), asked about
/// together, refreshed in pieces on the copy threads.
fn front_now(p: &'static Pipe, mut spans: Spans, held: Option<Held>) {
    let many = spans.len() > FEW;
    if !many {
        let all = spans.len();
        spans.retain(|(shadow, ranges)| !ranges.iter().all(|&(from, to)| shadow.nothing_new(from, to - from)));
        add(U::Unchanged, (all - spans.len()) as u64);
    }
    let ahead = spans.len() > 1;
    if ahead {
        let ranges: Vec<(usize, usize)> = spans.iter().filter(|r| r.0.asked_ahead()).flat_map(|r| r.1.iter().copied()).collect();
        let started = std::time::Instant::now();
        crate::watch::ask_ahead(&ranges);
        add(U::AskUs, started.elapsed().as_micros() as u64);
    }
    let per = spans.len().div_ceil(64).clamp(1, PIECE_COPIES);
    let mut spans = spans.into_iter().peekable();
    while spans.peek().is_some() {
        let group: Spans = spans.by_ref().take(per).collect();
        let copies = group.iter().map(|(shadow, ..)| key(shadow)).collect();
        add(U::Pieces, 1);
        // Each piece holds its own spans from here on ([`overlap`]).
        let piece = held.is_some().then(|| p.claim(Claim::of(group.iter().flat_map(|(s, rs)| rs.iter().map(move |&(a, b)| (s, a, b))))));
        p.piece(copies, move || {
            let _piece = piece;
            for (shadow, ranges) in group {
                // A copy stays in one piece: its disjoint ranges must not
                // race each other's dirty-page notes or snapshot.
                for &(from, to) in ranges.iter() {
                    if many && shadow.nothing_new(from, to - from) {
                        add(U::Unchanged, 1);
                        continue;
                    }
                    update(&shadow, from, to);
                }
            }
        });
    }
    // The pieces hold what they refresh: the front as a whole holds
    // nothing more.
    drop(held);
    // The ahead asking answers the pieces' refreshes from the journal: it
    // ends once they are in (with the submission's one asking standing,
    // `VICTORY_ASK_ONCE`, both are nothing).
    if ahead {
        p.until(|s| s.pieces == 0);
        crate::watch::ask_ahead_done();
    }
}

/// Counters since the last line.
#[derive(Clone, Copy)]
enum U {
    /// Fronts sent; ranges shaders write sent, and noted at once.
    Fronts,
    Writes,
    WritesHere,
    /// The walker's time; its write-watch asking ahead.
    WalkUs,
    AskUs,
    /// Pieces sent to the copy threads and their time; copies refreshed,
    /// their bytes and time; copies told unchanged.
    Pieces,
    PieceUs,
    Copies,
    CopyBytes,
    CopyUs,
    Unchanged,
    /// The submitting thread's waits, their time, of it its help with
    /// pieces, and the pipe's busy time before each wait.
    Waits,
    WaitUs,
    HelpUs,
    BusyUs,
    /// With [`overlap`]: the waits for what meets a title write, their time,
    /// those that went on with the pipe busy, and the time the submitting
    /// thread was ahead of the pipe (until it was idle or waited for whole).
    OverlapWaits,
    OverlapUs,
    WentOn,
    AheadUs,
}
const COUNTERS: usize = 19;
static COUNT: [AtomicU64; COUNTERS] = [const { AtomicU64::new(0) }; COUNTERS];

fn add(u: U, n: u64) {
    COUNT[u as usize].fetch_add(n, Relaxed);
}

/// Logs the counters per frame, once a second (after the frame-rate line),
/// while the pipe has done anything.
pub(crate) fn log(frames: f64) {
    let c: Vec<f64> = COUNT
        .iter()
        .map(|a| a.swap(0, Relaxed) as f64 / frames.max(1.0))
        .collect();
    let g = |u: U| c[u as usize];
    if g(U::Waits) + g(U::Fronts) + g(U::Writes) + g(U::WritesHere) + g(U::OverlapWaits) == 0.0 {
        return;
    }
    if g(U::OverlapWaits) > 0.0 {
        tracing::info!(
            "upload pipe waits per frame (VICTORY_PIPE_WAIT_OVERLAP): {:.0} for title writes, only for what they meet, {:.2} ms; \
             went on {:.0} times with the pipe busy, {:.2} ms ahead of it; {:.0} waits for all of it, {:.2} ms",
            g(U::OverlapWaits),
            g(U::OverlapUs) / 1e3,
            g(U::WentOn),
            g(U::AheadUs) / 1e3,
            g(U::Waits),
            g(U::WaitUs) / 1e3,
        );
    }
    tracing::info!(
        "upload pipe per frame (VICTORY_UPLOAD_PIPE): submitting thread saved {:.2} ms (pipe busy {:.2} ms before its \
         {:.0} waits, waited {:.2} ms, of it {:.2} ms copying itself); walker {:.2} ms (asking ahead {:.2}) for {:.0} \
         fronts and {:.0} ranges shaders write ({:.0} more noted on the submitting thread); {:.0} pieces {:.2} ms on the \
         copy threads; {:.0} copies refreshed {:.1} MB {:.2} ms, {:.0} told unchanged",
        (g(U::BusyUs) - g(U::WaitUs)) / 1e3,
        g(U::BusyUs) / 1e3,
        g(U::Waits),
        g(U::WaitUs) / 1e3,
        g(U::HelpUs) / 1e3,
        g(U::WalkUs) / 1e3,
        g(U::AskUs) / 1e3,
        g(U::Fronts),
        g(U::Writes),
        g(U::WritesHere),
        g(U::Pieces),
        g(U::PieceUs) / 1e3,
        g(U::Copies),
        g(U::CopyBytes) / 1e6,
        g(U::CopyUs) / 1e3,
        g(U::Unchanged),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};

    fn test_pipe() -> &'static Pipe {
        Pipe::start("victory-upload-test")
    }

    /// A short sleep for the tests' waits: spinning took the CPU from
    /// tests that time their own threads (timeline's real waits).
    fn nap() {
        std::thread::sleep(std::time::Duration::from_micros(200));
    }

    #[test]
    fn work_runs_in_the_order_sent() {
        let p = test_pipe();
        let seen = Arc::new(Mutex::new(Vec::new()));
        for i in 0..50 {
            let seen = seen.clone();
            p.send(Box::new(move |_| {
                if i % 7 == 0 {
                    std::thread::sleep(std::time::Duration::from_micros(300));
                }
                seen.lock().unwrap().push(i);
            }));
        }
        p.wait();
        assert_eq!(*seen.lock().unwrap(), (0..50).collect::<Vec<_>>());
        p.stop();
    }

    /// A copy's pieces are in before later work on that copy reads it, and
    /// the sender's wait sees every piece done.
    #[test]
    fn later_work_and_the_wait_see_the_pieces() {
        let p = test_pipe();
        const N: usize = 64;
        let copy: Arc<Vec<AtomicUsize>> = Arc::new((0..N).map(|_| AtomicUsize::new(0)).collect());
        let other: Arc<Vec<AtomicUsize>> = Arc::new((0..N).map(|_| AtomicUsize::new(0)).collect());
        let read = Arc::new(AtomicUsize::new(0));
        for round in 1..=3 {
            let (c, o) = (copy.clone(), other.clone());
            p.send(Box::new(move |p| {
                for i in 0..N {
                    let (c, o) = (c.clone(), o.clone());
                    p.piece(vec![1], move || {
                        std::thread::sleep(std::time::Duration::from_micros(50 * (i % 5) as u64));
                        c[i].store(round, SeqCst);
                    });
                    p.piece(vec![2], move || {
                        std::thread::sleep(std::time::Duration::from_micros(400));
                        o[i].store(round, SeqCst);
                    });
                }
            }));
            // As a snapshot after a refresh: reads copy 1 after its pieces.
            let (c, r) = (copy.clone(), read.clone());
            p.send(Box::new(move |p| {
                p.wait_copy(1);
                assert!(c.iter().all(|x| x.load(SeqCst) == round), "round {round}: a piece not in");
                r.fetch_add(1, SeqCst);
            }));
        }
        p.wait();
        assert_eq!(read.load(SeqCst), 3, "every reader ran, none panicked");
        assert!(copy.iter().all(|x| x.load(SeqCst) == 3));
        assert!(other.iter().all(|x| x.load(SeqCst) == 3), "the wait covers all copies' pieces");
        let s = p.lock();
        assert!(s.queue.is_empty() && !s.walking && s.pieces == 0 && s.by_copy.is_empty());
        drop(s);
        p.stop();
    }

    /// A piece of several copies holds each of them until it ends.
    #[test]
    fn a_piece_of_several_copies_holds_each() {
        let p = test_pipe();
        let go = Arc::new(AtomicBool::new(false));
        let g = go.clone();
        p.send(Box::new(move |p| {
            p.piece(vec![4, 5, 6], move || {
                while !g.load(SeqCst) {
                    nap();
                }
            });
        }));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !p.lock().by_copy.contains_key(&6) && std::time::Instant::now() < deadline {
            nap();
        }
        while (p.lock().walking || !p.lock().queue.is_empty()) && std::time::Instant::now() < deadline {
            nap();
        }
        assert!(!p.idle_for(4) && !p.idle_for(5) && !p.idle_for(6));
        assert!(p.idle_for(7));
        go.store(true, SeqCst);
        p.wait();
        assert!(p.idle_for(4) && p.idle_for(5) && p.idle_for(6));
        assert!(p.lock().by_copy.is_empty());
        p.stop();
    }

    #[test]
    fn a_copy_is_idle_only_with_nothing_of_its_own_under_way() {
        let p = test_pipe();
        let go = Arc::new(AtomicBool::new(false));
        let g = go.clone();
        p.send(Box::new(move |p| {
            p.piece(vec![7], move || {
                while !g.load(SeqCst) {
                    nap();
                }
            });
        }));
        // The walker has taken it or is about to: not idle for copy 7
        // until its piece ends.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !p.lock().by_copy.contains_key(&7) && std::time::Instant::now() < deadline {
            nap();
        }
        assert!(!p.idle_for(7));
        // Another copy is idle once the walker is.
        while (p.lock().walking || !p.lock().queue.is_empty()) && std::time::Instant::now() < deadline {
            nap();
        }
        assert!(p.idle_for(8));
        go.store(true, SeqCst);
        p.wait();
        assert!(p.idle_for(7));
        p.stop();
    }

    #[test]
    fn a_panicking_piece_or_work_does_not_stop_the_pipe() {
        let p = test_pipe();
        let after = Arc::new(AtomicBool::new(false));
        p.send(Box::new(|p| {
            p.piece(vec![3], || panic!("a test piece panics"));
        }));
        p.send(Box::new(|_| panic!("a test walk panics")));
        let a = after.clone();
        p.send(Box::new(move |p| {
            p.wait_copy(3);
            a.store(true, SeqCst);
        }));
        p.wait();
        assert!(after.load(SeqCst));
        assert_eq!(p.lock().pieces, 0);
        p.stop();
    }

    /// Host copies refreshed through the pipe (`front`, then `writing` with
    /// a pending refresh) hold the same bytes, and the same ranges declared,
    /// as copies of the same write-watched memory refreshed on the spot.
    #[test]
    fn the_pipe_refreshes_as_the_submitting_thread_does() {
        use crate::watch::PAGE;
        use windows_sys::Win32::System::Memory as mem;
        const LEN: usize = 4 * PAGE;
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        // SAFETY: a plain allocation of our own, kept for the process.
        let p = unsafe { mem::VirtualAlloc(std::ptr::null(), LEN, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE) } as usize;
        assert_ne!(p, 0);
        let copy = || Shadow::unbacked(p as u64, Box::leak(vec![0u8; LEN].into_boxed_slice()).as_mut_ptr(), LEN as u64, false);
        let (here, piped) = (copy(), copy());
        let title = |at: usize, v: u8| {
            // SAFETY: a byte of our allocation.
            unsafe { ((p + at) as *mut u8).write_volatile(v) }
        };
        let same = |what: &str| {
            // SAFETY: both copies' memory holds `LEN` bytes.
            let bytes = |c: &Shadow| unsafe { std::slice::from_raw_parts(c.card_data(), LEN) }.to_vec();
            assert!(bytes(&here) == bytes(&piped), "{what}: the copies' bytes differ");
            // SAFETY: as above, title memory.
            let t = unsafe { std::slice::from_raw_parts(p as *const u8, LEN) };
            assert!(bytes(&piped) == t, "{what}: the piped copy is not the title's bytes");
        };
        for i in 0..LEN {
            title(i, (i * 7 + 1) as u8);
        }
        front(vec![(piped.clone(), Ranges::Many(vec![(p, p + PAGE), (p + 3 * PAGE, p + LEN)]))], true);
        wait();
        // SAFETY: the pipe is idle, and this test owns the copy's memory.
        unsafe {
            assert_eq!(piped.card_data().read(), 1);
            assert_eq!(piped.card_data().add(3 * PAGE).read(), 1);
            assert!(std::slice::from_raw_parts(piped.card_data().add(PAGE), 2 * PAGE).iter().all(|&b| b == 0));
        }
        here.update(p, LEN);
        front(vec![(piped.clone(), Ranges::One((p, p + LEN)))], false);
        wait();
        same("whole");
        // Writes in two pages; a front of part of it.
        title(PAGE + 3, 0x99);
        title(3 * PAGE + 9, 0x98);
        here.update(p + PAGE, 3 * PAGE);
        front(vec![(piped.clone(), Ranges::One((p + PAGE, p + LEN)))], false);
        wait();
        same("written");
        // A range shaders write, its copy's pending refresh first; then a
        // title write under it is not taken by later refreshes.
        title(5, 0x42);
        here.update(p, LEN);
        here.writing(p, PAGE);
        writing(&piped, Some(Ranges::Many(vec![(p, p + PAGE), (p + 3 * PAGE, p + LEN)])), p, PAGE, true);
        wait();
        same("before the shaders' range");
        assert!(here.writes_pending_in(p, p + PAGE) && piped.writes_pending_in(p, p + PAGE));
        title(6, 0x43);
        here.update(p, LEN);
        front(vec![(piped.clone(), Ranges::One((p, p + LEN)))], false);
        wait();
        // SAFETY: the copies' first bytes.
        let at6 = |c: &Shadow| unsafe { c.card_data().add(6).read() };
        assert_eq!((at6(&here), at6(&piped)), (7 * 6 + 1, 7 * 6 + 1), "a declared range is left alone");
        crate::shadow::take_snapshots();
        here.copy_back_done(&[(p, p + PAGE)]);
        piped.copy_back_done(&[(p, p + PAGE)]);
    }

    /// With claims ([`overlap`]): a wait for title pages or copies returns
    /// only once every piece of work sent before it that reads those pages
    /// or holds those copies is done (a title write is never overtaken by a
    /// refresh of its bytes sent before it), and at once while only other
    /// work is under way. Work sent after it runs after it.
    #[test]
    fn a_wait_for_a_title_write_waits_for_what_meets_it_only() {
        use crate::watch::PAGE;
        let p = test_pipe();
        let go = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        // A refresh of pages 4 to 6 of copy 7, held up until `go`.
        let held = p.claim(Claim::of(std::iter::empty()));
        drop(held);
        let claim = Claim {
            pages: vec![pages(4 * PAGE + 10, 6 * PAGE)],
            copies: vec![7],
        };
        assert_eq!(claim.pages, vec![(4, 6)]);
        let held = p.claim(claim);
        let (g, d) = (go.clone(), done.clone());
        p.send(Box::new(move |_| {
            let _held = held;
            while !g.load(SeqCst) {
                nap();
            }
            d.store(true, SeqCst);
        }));
        // Elsewhere: on at once, the pipe busy.
        let (_, _, busy) = p.wait_for(&[(6, 7), (0, 4)], &[8, 9]);
        assert!(busy && !done.load(SeqCst));
        assert!(p.lock().ahead.is_some(), "ahead of the pipe from here");
        // Its pages, or its copy: not before it is done.
        for (pages, copies) in [(vec![(5, 6)], vec![]), (vec![], vec![7])] {
            let returned = Arc::new(AtomicBool::new(false));
            let r = returned.clone();
            let waiter = std::thread::spawn(move || {
                p.wait_for(&pages, &copies);
                r.store(true, SeqCst);
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            assert!(!returned.load(SeqCst), "returned before the work it meets was done");
            if !go.load(SeqCst) {
                go.store(true, SeqCst);
            }
            waiter.join().unwrap();
            assert!(done.load(SeqCst));
            // Again, held up, for the copy.
            go.store(false, SeqCst);
            done.store(false, SeqCst);
            let held = p.claim(Claim {
                pages: vec![(4, 6)],
                copies: vec![7],
            });
            let (g, d) = (go.clone(), done.clone());
            p.send(Box::new(move |_| {
                let _held = held;
                while !g.load(SeqCst) {
                    nap();
                }
                d.store(true, SeqCst);
            }));
        }
        go.store(true, SeqCst);
        // A panicking piece of work lets go of what it held.
        let held = p.claim(Claim {
            pages: vec![(9, 10)],
            copies: vec![],
        });
        p.send(Box::new(move |_| {
            let _held = held;
            panic!("a test walk panics holding a claim");
        }));
        p.wait_for(&[(9, 10)], &[]);
        p.wait();
        assert!(p.lock().claims.is_empty());
        assert!(p.lock().ahead.is_none(), "waited for whole: no longer ahead");
        p.stop();
    }

    /// Host copies refreshed through the pipe with claims, a title write in
    /// the middle waiting only for what meets it: the refresh sent before
    /// the write holds the bytes from before it, the one sent after holds
    /// the write, and both copies end as the title's bytes.
    #[test]
    fn a_title_write_is_not_overtaken_by_a_refresh_of_its_bytes() {
        use crate::watch::PAGE;
        use windows_sys::Win32::System::Memory as mem;
        const LEN: usize = 4 * PAGE;
        const MEM_WRITE_WATCH: u32 = 0x20_0000;
        let alloc = || {
            // SAFETY: a plain allocation of our own, kept for the process.
            let at = unsafe { mem::VirtualAlloc(std::ptr::null(), LEN, mem::MEM_RESERVE | mem::MEM_COMMIT | MEM_WRITE_WATCH, mem::PAGE_READWRITE) } as usize;
            assert_ne!(at, 0);
            at
        };
        let (a, b) = (alloc(), alloc());
        let copy = |at: usize| Shadow::unbacked(at as u64, Box::leak(vec![0u8; LEN].into_boxed_slice()).as_mut_ptr(), LEN as u64, false);
        let (ca, cb) = (copy(a), copy(b));
        let title = |at: usize, v: u8| {
            // SAFETY: a byte of our allocations.
            unsafe { (at as *mut u8).write_volatile(v) }
        };
        let held = |c: &Shadow, at: usize| {
            // SAFETY: inside the copy's memory.
            unsafe { c.card_data().add(at).read() }
        };
        for round in 0..20u8 {
            for i in (0..LEN).step_by(4093) {
                title(a + i, round.wrapping_mul(3).wrapping_add(i as u8));
                title(b + i, round.wrapping_mul(5).wrapping_add(i as u8));
            }
            let before = round.wrapping_mul(3).wrapping_add(0);
            front(vec![(ca.clone(), Ranges::One((a, a + LEN))), (cb.clone(), Ranges::One((b, b + LEN)))], true);
            // A buffer copy over a's first bytes.
            wait_for(&[(a, a + 1)], &[]);
            assert_eq!(held(&ca, 0), before, "round {round}: the refresh sent before the write holds what was there");
            title(a, 0xee);
            front(vec![(ca.clone(), Ranges::One((a, a + PAGE)))], true);
            // Copy b is refreshed here next: its work first.
            wait_for(&[], &[key(&cb)]);
            assert_eq!(held(&cb, 0), round.wrapping_mul(5), "round {round}: b's refresh is in");
            wait();
            assert_eq!(held(&ca, 0), 0xee, "round {round}: the refresh sent after the write holds it");
            // SAFETY: both copies and allocations hold `LEN` bytes.
            let same = |c: &Shadow, at: usize| unsafe { std::slice::from_raw_parts(c.card_data(), LEN) == std::slice::from_raw_parts(at as *const u8, LEN) };
            assert!(same(&ca, a) && same(&cb, b), "round {round}: the copies are the title's bytes");
        }
    }

    /// The busy time is counted from the first sending after a wait, once.
    #[test]
    fn busy_time_runs_from_the_first_sending_to_the_wait() {
        let p = test_pipe();
        assert_eq!(p.wait().2, 0, "nothing sent: not busy");
        p.send(Box::new(|_| std::thread::sleep(std::time::Duration::from_millis(5))));
        p.send(Box::new(|_| {}));
        let (waited, _, busy) = p.wait();
        assert!(busy >= 5_000 && busy >= waited, "busy {busy} us, waited {waited} us");
        assert_eq!(p.wait().2, 0, "counted once");
        p.stop();
    }
}
