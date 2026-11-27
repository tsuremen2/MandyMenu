//! Our pools of threads fitted to the processor's cores (`VICTORY_POOL_FIT=1`;
//! off by default; flippable in a run, `victory_core::flip`).
//!
//! The pools' sizes were found on an i9-12900K: 24 threads, 8 fast cores of
//! two and 8 slow ones of one. On an 8-core, 16-thread Ryzen 7 5800X3D the
//! same sizes are more threads than there are cores for. A frame there
//! (run allon2, about 100 ms) had the line's thread working 99 ms and the
//! relay's landing 50 ms, each on a core of its own (`VICTORY_STAGES_PIN`),
//! and on the six cores left: list calls translated 425 ms of the eight
//! list threads' time (8.5 us a call, 3.5 us when they were the title's),
//! the copy threads' pieces 62 ms and their refreshes 56 ms, landing's
//! merges 58 ms on four threads (19 ms of it waiting for a lock), title
//! bytes under flights' writes 15 ms on six, descriptor records 27 ms on
//! six, and the title's own threads beside all of them.
//!
//! With the switch each busy pool lets only so many of its threads work at
//! once ([`fitted`]): a thread with work to do waits for a turn
//! ([`Gate::enter`]) and keeps it until there is no more. The pools start as
//! many threads as before (each `VICTORY_*_THREADS` still says how many),
//! so the switch may change at any moment: a thread looks at it each time it
//! asks for a turn. A thread that hands a pool its work and works beside it
//! (a landing's relay, the submitting thread) needs no turn; where a pool's
//! count includes it, so does the limit.
//!
//! The per-second line ([`line`]) gives each pool's limit, the most of its
//! threads seen working at once, the time they worked and the time they
//! waited for a turn with work there, so a flip shows what fewer threads cost
//! and what they gave back.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// The pools fitted.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    /// List calls translated (`crate::list::thin`, `VICTORY_THIN_THREADS`).
    Thin,
    /// Title bytes under flights' writes (`crate::land::each_under`,
    /// `VICTORY_UNDER_THREADS`, the submitting thread counted).
    Under,
    /// Landing's merges (`crate::land::each`, `VICTORY_LAND_THREADS`, the
    /// relay's thread counted).
    Land,
    /// The copy threads (`crate::shadow::wide`): snapshots and compares,
    /// refreshes, the upload pipe's pieces (the thread that hands them out
    /// not counted).
    Wide,
    /// Views picked by index (`crate::land::each_view`, the caller counted).
    Views,
    /// Heaps' records copied as bytes (the same, for records).
    Records,
}

const KINDS: usize = 6;

impl Kind {
    const ALL: [Kind; KINDS] = [
        Kind::Thin,
        Kind::Under,
        Kind::Land,
        Kind::Wide,
        Kind::Views,
        Kind::Records,
    ];

    fn name(self) -> &'static str {
        ["thin", "under", "land", "wide", "views", "records"][self as usize]
    }

    /// The variable that sets this pool's limit by hand.
    fn variable(self) -> &'static str {
        [
            "VICTORY_POOL_FIT_THIN",
            "VICTORY_POOL_FIT_UNDER",
            "VICTORY_POOL_FIT_LAND",
            "VICTORY_POOL_FIT_WIDE",
            "VICTORY_POOL_FIT_VIEWS",
            "VICTORY_POOL_FIT_RECORDS",
        ][self as usize]
    }
}

/// See the file.
pub(crate) fn on() -> bool {
    static ENV: OnceLock<bool> = OnceLock::new();
    let env = *ENV.get_or_init(|| {
        let on = std::env::var_os("VICTORY_POOL_FIT").is_some_and(|v| v == "1");
        tracing::info!(
            on,
            "pools of our threads fitted to the cores (VICTORY_POOL_FIT)"
        );
        on
    });
    victory_core::flip::POOL_FIT.on(env)
}

/// The processor's physical cores, every group's (records of
/// `RelationProcessorCore`); 0 if they could not be read.
fn physical_cores() -> usize {
    use windows_sys::Win32::System::SystemInformation::{
        GetLogicalProcessorInformationEx, RelationProcessorCore,
    };
    let mut bytes = 0u32;
    // SAFETY: a size query (no buffer).
    unsafe {
        GetLogicalProcessorInformationEx(RelationProcessorCore, std::ptr::null_mut(), &mut bytes)
    };
    if bytes == 0 {
        return 0;
    }
    // u64s: aligned for the records.
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8)];
    let capacity = bytes;
    // SAFETY: the buffer holds `capacity` bytes; Windows writes within them.
    if unsafe {
        GetLogicalProcessorInformationEx(
            RelationProcessorCore,
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    } == 0
    {
        return 0;
    }
    let len = bytes.min(capacity) as usize;
    let (mut at, mut cores) = (0usize, 0usize);
    while at + 8 <= len {
        // SAFETY: the record's Relationship and Size fields are inside the
        // buffer; records differ in size, so the reads are unaligned.
        let (kind, size) = unsafe {
            let p = buffer.as_ptr().cast::<u8>().add(at);
            (
                p.cast::<i32>().read_unaligned(),
                p.add(4).cast::<u32>().read_unaligned() as usize,
            )
        };
        if size < 8 {
            break;
        }
        cores += usize::from(kind == RelationProcessorCore);
        at += size;
    }
    cores
}

/// The cores there are, those the stage threads keep busy, and the rest.
struct Cores {
    physical: usize,
    stage: usize,
    free: usize,
}

/// Read once. The stage threads are the line's (`VICTORY_ASYNC_SUBMIT` or
/// `VICTORY_THIN`) and the relay's: each works most of a frame, on a core
/// `VICTORY_STAGES_PIN` reserves for it, or on any while it is off. (From
/// the switches as asked, not from the threads: a pool's thread asks first.)
fn cores() -> &'static Cores {
    static CORES: OnceLock<Cores> = OnceLock::new();
    CORES.get_or_init(|| {
        let physical = match physical_cores() {
            0 => std::thread::available_parallelism()
                .map_or(4, |n| n.get())
                .div_ceil(2),
            n => n,
        };
        let line = std::env::var_os("VICTORY_ASYNC_SUBMIT").is_some_and(|v| v == "1")
            || crate::list::thin::wanted();
        let stage = usize::from(line) + usize::from(crate::host::relay());
        Cores {
            physical,
            stage,
            free: physical.saturating_sub(stage).max(2),
        }
    })
}

/// How many of a pool's threads work at once with the switch, of `free`
/// physical cores (8 cores, 2 for the stage threads: 6), counted as the
/// pool counts them (with the caller where it does):
///
/// - thin, `free - 1` (5 of 8): the one pool busy all frame long (425 ms of
///   threads' time a 100 ms frame); it follows the title's recording, and
///   one core is left for the title's own threads and the bursts below;
/// - under and records, `free - 2` (4 of 6, the submitting thread among
///   them): bursts the submitting thread waits for (15 and 27 ms a frame),
///   beside the list threads;
/// - land and views, `free / 2` (3 of 4, the relay's thread or the caller
///   among them): landing beside the next submission's preparing (merges
///   48 ms on all threads, 14 ms of the relay's; 19 ms of the threads' time
///   was waiting for a lock the submitting thread holds), views beside the
///   list threads that ask for them;
/// - wide, `free / 2` (3 of 4, the thread that hands them work besides):
///   snapshots, compares and refreshes beside the list threads.
///
/// On the 12900K (16 cores, 14 free) none of them is below the pool's size.
fn fit(kind: Kind, free: usize) -> usize {
    match kind {
        Kind::Thin => free.saturating_sub(1).max(2),
        Kind::Under | Kind::Records => free.saturating_sub(2).max(2),
        Kind::Land | Kind::Views => (free / 2).max(2),
        Kind::Wide => (free / 2).max(1),
    }
}

/// Limits set by tests (0: none).
static FORCED: [AtomicUsize; KINDS] = [const { AtomicUsize::new(0) }; KINDS];

/// [`fit`] for this processor, or `VICTORY_POOL_FIT_<POOL>` (read once).
pub(crate) fn fitted(kind: Kind) -> usize {
    let forced = FORCED[kind as usize].load(Relaxed);
    if forced > 0 {
        return forced;
    }
    static ASKED: [OnceLock<Option<usize>>; KINDS] = [const { OnceLock::new() }; KINDS];
    let asked = *ASKED[kind as usize].get_or_init(|| {
        std::env::var(kind.variable())
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|&n: &usize| n > 0)
    });
    asked.unwrap_or_else(|| fit(kind, cores().free))
}

/// Since the last line, by pool: microseconds waited for a turn, worked with
/// one; the most at once. The threads of each pool (for the line).
static WAITED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static WORKED: [AtomicU64; KINDS] = [const { AtomicU64::new(0) }; KINDS];
static MOST: [AtomicUsize; KINDS] = [const { AtomicUsize::new(0) }; KINDS];
static THREADS: [AtomicUsize; KINDS] = [const { AtomicUsize::new(0) }; KINDS];

/// The turns of one pool's threads.
pub(crate) struct Gate {
    kind: Kind,
    /// The pool's threads, as its `VICTORY_*_THREADS` counts them.
    threads: usize,
    /// 1 where that count includes the thread that hands the pool its work
    /// and works beside it, without a turn.
    caller: usize,
    turns: Mutex<Turns>,
    freed: Condvar,
}

struct Turns {
    /// Threads with a turn.
    busy: usize,
    /// Threads waiting for one.
    waiting: usize,
}

impl Gate {
    pub(crate) fn new(kind: Kind, threads: usize, caller: bool) -> Gate {
        THREADS[kind as usize].store(threads, Relaxed);
        Gate {
            kind,
            threads,
            caller: usize::from(caller),
            turns: Mutex::new(Turns {
                busy: 0,
                waiting: 0,
            }),
            freed: Condvar::new(),
        }
    }

    /// The pool's threads.
    pub(crate) fn threads(&self) -> usize {
        self.threads
    }

    /// How many of the pool's threads work at once now, the caller counted
    /// where it is.
    pub(crate) fn limit(&self) -> usize {
        limit(self.kind, self.threads)
    }

    /// How many of the pool's own threads may have a turn now (one at
    /// least: a thread that waits for none would wait for ever).
    pub(crate) fn turns(&self) -> usize {
        self.limit().saturating_sub(self.caller).max(1)
    }

    fn lock(&self) -> MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Waits for a turn (none to wait for with the switch off: there are as
    /// many turns as threads). Kept until the returned value is dropped.
    pub(crate) fn enter(&self) -> Turn<'_> {
        let mut turns = self.lock();
        if turns.busy >= self.turns() {
            let began = Instant::now();
            turns.waiting += 1;
            while turns.busy >= self.turns() {
                // (Looked at again now and then: a flip that raises the
                // limit gives no turn back.)
                turns = match self.freed.wait_timeout(turns, Duration::from_millis(5)) {
                    Ok((t, _)) => t,
                    Err(e) => e.into_inner().0,
                };
            }
            turns.waiting -= 1;
            WAITED[self.kind as usize].fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        }
        turns.busy += 1;
        MOST[self.kind as usize].fetch_max(turns.busy + self.caller, Relaxed);
        // Another turn free (the limit was raised) and a thread waiting.
        let pass = turns.waiting > 0 && turns.busy < self.turns();
        drop(turns);
        if pass {
            self.freed.notify_one();
        }
        Turn {
            gate: self,
            began: Instant::now(),
        }
    }
}

/// [`Gate::limit`] of a pool of `threads`.
fn limit(kind: Kind, threads: usize) -> usize {
    if on() {
        fitted(kind).min(threads)
    } else {
        threads
    }
}

/// A turn of a pool's thread, given back when dropped.
pub(crate) struct Turn<'a> {
    gate: &'a Gate,
    began: Instant,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        WORKED[self.gate.kind as usize].fetch_add(self.began.elapsed().as_micros() as u64, Relaxed);
        let mut turns = self.gate.lock();
        turns.busy -= 1;
        let waiting = turns.waiting > 0;
        drop(turns);
        if waiting {
            self.gate.freed.notify_one();
        }
    }
}

/// For the frame-rate line: by pool, its limit, the most of its threads
/// seen working at once (the caller counted where the pool counts it), the
/// milliseconds they worked with a turn and waited for one, per frame.
pub(crate) fn line(frames: f64) {
    let pools: Vec<String> = Kind::ALL
        .iter()
        .filter_map(|&kind| {
            let k = kind as usize;
            let threads = THREADS[k].load(Relaxed);
            let worked = WORKED[k].swap(0, Relaxed) as f64 / 1000.0;
            let waited = WAITED[k].swap(0, Relaxed) as f64 / 1000.0;
            let most = MOST[k].swap(0, Relaxed);
            (threads > 0 && frames > 0.0).then(|| {
                format!(
                    "{} {} of {} at once (seen {most}), worked {:.1} ms, waited for a turn {:.2} ms",
                    kind.name(),
                    limit(kind, threads),
                    threads,
                    worked / frames,
                    waited / frames,
                )
            })
        })
        .collect();
    if pools.is_empty() {
        return;
    }
    let c = cores();
    tracing::info!(
        "pools of our threads per frame (VICTORY_POOL_FIT {}; {} physical cores, {} for the stage threads, {} left): {}",
        if on() { "on" } else { "off" },
        c.physical,
        c.stage,
        c.free,
        pools.join("; "),
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use victory_core::flip::{self, Side};

    /// Holds the switch on with `kind` limited to `n` while it lives (the
    /// flip tests' lock held).
    pub(crate) struct Fitted {
        kind: Kind,
        _restore: crate::flip::tests::Restore,
    }
    impl Fitted {
        pub(crate) fn new(kind: Kind, n: usize) -> Fitted {
            let restore = crate::flip::tests::Restore::new(vec![&flip::POOL_FIT]);
            FORCED[kind as usize].store(n, Relaxed);
            flip::POOL_FIT.set(Side::B);
            Fitted {
                kind,
                _restore: restore,
            }
        }
    }
    impl Drop for Fitted {
        fn drop(&mut self) {
            FORCED[self.kind as usize].store(0, Relaxed);
        }
    }

    /// Counts the jobs at once and the most of them.
    #[derive(Default)]
    pub(crate) struct Count {
        now: AtomicUsize,
        pub(crate) most: AtomicUsize,
        pub(crate) done: AtomicUsize,
    }
    impl Count {
        pub(crate) fn job(&self) {
            let now = self.now.fetch_add(1, Relaxed) + 1;
            self.most.fetch_max(now, Relaxed);
            std::thread::sleep(Duration::from_micros(300));
            self.now.fetch_sub(1, Relaxed);
            self.done.fetch_add(1, Relaxed);
        }
    }

    #[test]
    fn the_limits_follow_the_free_cores() {
        // A 5800X3D: 8 cores, 2 for the stage threads.
        let six: Vec<usize> = Kind::ALL.iter().map(|&k| fit(k, 6)).collect();
        assert_eq!(six, [5, 4, 3, 3, 3, 4]);
        // A 12900K: none below the pools' sizes (8, 6, 4, 4 at most, 4, 6).
        let fourteen: Vec<usize> = Kind::ALL.iter().map(|&k| fit(k, 14)).collect();
        assert_eq!(fourteen, [13, 12, 7, 7, 7, 12]);
        // Few cores: the caller and one more at least.
        assert!(Kind::ALL.iter().all(|&k| fit(k, 2) >= 1));
        assert_eq!(fit(Kind::Under, 2), 2);
        assert!(physical_cores() >= 1);
        assert!(cores().free >= 2);
    }

    #[test]
    fn a_gate_lets_as_many_threads_work_as_the_switch_says() {
        let gate = Gate::new(Kind::Records, 6, true);
        {
            let _fitted = Fitted::new(Kind::Records, 3);
            assert_eq!((gate.limit(), gate.turns()), (3, 2));
            FORCED[Kind::Records as usize].store(20, Relaxed);
            assert_eq!((gate.limit(), gate.turns()), (6, 5));
            flip::POOL_FIT.set(Side::A);
            assert_eq!((gate.limit(), gate.turns()), (6, 5));
        }
        let lone = Gate::new(Kind::Records, 1, true);
        assert_eq!(lone.turns(), 1);
    }

    /// Eight threads that take jobs from a queue, a turn each while they
    /// do: never more than the limit at once, and every job done.
    #[test]
    fn workers_never_run_more_jobs_at_once_than_the_limit() {
        let _fitted = Fitted::new(Kind::Thin, 3);
        let gate = Arc::new(Gate::new(Kind::Thin, 8, false));
        let queue = Arc::new(Mutex::new((0..400).collect::<Vec<usize>>()));
        let count = Arc::new(Count::default());
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let (gate, queue, count) = (gate.clone(), queue.clone(), count.clone());
                std::thread::spawn(move || {
                    loop {
                        if queue.lock().unwrap().is_empty() {
                            return;
                        }
                        let _turn = gate.enter();
                        while queue.lock().unwrap().pop().is_some() {
                            count.job();
                        }
                    }
                })
            })
            .collect();
        threads.into_iter().for_each(|t| t.join().unwrap());
        assert_eq!(count.done.load(Relaxed), 400);
        assert!(
            count.most.load(Relaxed) <= 3,
            "{}",
            count.most.load(Relaxed)
        );
        assert!(MOST[Kind::Thin as usize].load(Relaxed) <= 8);
    }

    /// The copy threads with the switch on and two turns: two of them at
    /// once at most (the callers, which may run any job of the queue, apart),
    /// and every piece done.
    #[test]
    fn the_copy_threads_take_no_more_turns_than_the_limit() {
        let _fitted = Fitted::new(Kind::Wide, 2);
        let (kept, callers) = (Arc::new(Count::default()), Arc::new(Count::default()));
        for _ in 0..10 {
            let (kept, callers) = (kept.clone(), callers.clone());
            crate::shadow::wide_each(40, move |_| {
                if std::thread::current()
                    .name()
                    .is_some_and(|n| n.starts_with("victory-wide"))
                {
                    kept.job();
                } else {
                    callers.job();
                }
            });
        }
        assert_eq!(kept.done.load(Relaxed) + callers.done.load(Relaxed), 400);
        assert!(kept.most.load(Relaxed) <= 2, "{}", kept.most.load(Relaxed));
    }

    /// Threads waiting for a turn get one when a flip raises the limit,
    /// without one given back.
    #[test]
    fn a_raised_limit_lets_the_waiting_in() {
        let fitted = Fitted::new(Kind::Land, 2);
        let gate = Arc::new(Gate::new(Kind::Land, 4, true));
        let held = gate.enter();
        let went = Arc::new(AtomicBool::new(false));
        let waiter = {
            let (gate, went) = (gate.clone(), went.clone());
            std::thread::spawn(move || {
                let _turn = gate.enter();
                went.store(true, Relaxed);
            })
        };
        std::thread::sleep(Duration::from_millis(20));
        assert!(!went.load(Relaxed));
        drop(fitted);
        waiter.join().unwrap();
        assert!(went.load(Relaxed));
        drop(held);
    }
}
