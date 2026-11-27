//! Opt-in protection transactions. GUARDS owns reservations; each reservation
//! has its own completion event. No waiter keeps GUARDS or the event mutex
//! while completing/retrying an operation. The mapping gate is acquired BEFORE
//! GUARDS; a transaction never acquires MAPPING, ASKING, JOURNAL, or a title lock.
//!
//! Mapping intents advance GENERATION before draining existing reservations. An older
//! transaction may finish its syscalls, but cannot certify clean/held state.
//! Its protected state is still committed: a page made read-only always has
//! an owner the VEH can open. Actual mapping syscalls wait for that commit.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering::SeqCst};
use std::sync::{Arc, RwLockReadGuard, RwLockWriteGuard};

pub(super) fn on() -> bool {
    static ENV: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    victory_core::flip::GUARD_TX.on(*ENV.get_or_init(|| std::env::var_os("VICTORY_GUARD_TX").is_some_and(|v| v == "1")))
}

static GATE: RwLock<()> = RwLock::new(());
static GENERATION: AtomicU64 = AtomicU64::new(0);
static MAPPERS: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static MAPPER: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static OUTSIDE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    // Ownership BEFORE this transaction: do not adopt title-owned read-only pages.
    static OWNED: std::cell::RefCell<Blocks> = const { std::cell::RefCell::new(Blocks::new()) };
}

/// Held around actual mapping/allocation/free syscalls, as well as their
/// notifications. Nested notifications on the mapper's thread do not relock.
pub struct Mapping {
    _gate: Option<RwLockReadGuard<'static, ()>>,
    _changing: Option<crate::nothing_new::Change<'static>>,
    active: bool,
    outer: bool,
}

impl Mapping {
    /// Whether the caller must invalidate guard ownership before its syscall.
    pub fn transactional(&self) -> bool {
        on()
    }
}

pub fn mapping() -> Mapping {
    if MAPPER.get() != 0 {
        MAPPER.set(MAPPER.get() + 1);
        return Mapping {
            _gate: None,
            _changing: None,
            active: true,
            outer: false,
        };
    }
    if !on() {
        // A shared lifetime pin changes no legacy mapping ordering. It lets
        // an enabling flip drain a mapping that started on the legacy side.
        let legacy = GATE.read().unwrap_or_else(|e| e.into_inner());
        if on() {
            drop(legacy);
            return mapping();
        }
        MAPPER.set(1);
        return Mapping {
            _gate: Some(legacy),
            _changing: None,
            active: true,
            outer: false,
        };
    }
    let gate = GATE.read().unwrap_or_else(|e| e.into_inner());
    if !on() {
        drop(gate);
        return mapping();
    }
    let changing = crate::nothing_new::changing();
    let pending: Vec<_> = {
        let g = guards_raw();
        // Publish the intent under the same lock that admits reservations.
        // Mappers do NOT exclude each other: their cache callbacks might
        // need locks held by another thread entering a mapping notification.
        MAPPERS.fetch_add(1, SeqCst);
        GENERATION.fetch_add(1, SeqCst);
        g.transitions.iter().map(|t| t.done.clone()).collect()
    };
    for done in pending {
        let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
        while !*finished {
            finished = done.1.wait(finished).unwrap_or_else(|e| e.into_inner());
        }
    }
    MAPPER.set(1);
    Mapping {
        _gate: Some(gate),
        _changing: Some(changing),
        active: true,
        outer: true,
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        if self.active {
            MAPPER.set(MAPPER.get() - 1);
        }
        if self.outer {
            MAPPERS.fetch_sub(1, SeqCst);
        }
    }
}

pub(super) fn flip(apply: impl FnOnce()) -> bool {
    // Drain on either side. Off-side writers still own GUARDS, and Write::lock
    // rechecks the switch after acquiring it, closing the entry/flip race.
    let _gate = loop {
        match GATE.try_write() {
            Ok(g) => break g,
            Err(std::sync::TryLockError::Poisoned(e)) => break e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                let done = guards_raw().transitions.first().map(|t| t.done.clone());
                let Some(done) = done else {
                    // A mapper's callbacks may need the submission/cache
                    // locks held here. Leave the flip pending for next time.
                    return false;
                };
                let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
                while !*finished {
                    finished = done.1.wait(finished).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    };
    let g = guards_raw();
    debug_assert!(g.transitions.is_empty());
    apply();
    true
}

type Ranges = Vec<(usize, usize)>;
pub(super) struct Transition {
    ranges: Ranges,
    done: Arc<(Mutex<bool>, Condvar)>,
}

fn overlaps(a: &[(usize, usize)], b: &[(usize, usize)]) -> bool {
    a.iter()
        .any(|&(first, last)| b.iter().any(|&(x, y)| first < y && x < last))
}

fn normalize(ranges: &mut Ranges) {
    ranges.retain(|&(a, b)| a < b);
    ranges.sort_unstable();
    let mut out: Ranges = Vec::with_capacity(ranges.len());
    for &(a, b) in ranges.iter() {
        match out.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => out.push((a, b)),
        }
    }
    *ranges = out;
}

fn copy_blocks(source: &Blocks, ranges: &[(usize, usize)]) -> Blocks {
    let result = Blocks::new();
    for &(a, b) in ranges {
        for block in source.range(a..b) {
            result.insert(block);
        }
    }
    result
}

fn replace_blocks(target: &mut Blocks, source: &Blocks, ranges: &[(usize, usize)]) {
    for &(a, b) in ranges {
        let old: Vec<_> = target.range(a..b).collect();
        for block in old {
            target.remove(block);
        }
        for block in source.range(a..b) {
            target.insert(block);
        }
    }
}

fn snapshot(g: &Guards, ranges: &[(usize, usize)]) -> Guards {
    let contains = |b: usize| ranges.iter().any(|&(a, z)| (a..z).contains(&b));
    Guards {
        transitions: Vec::new(),
        protected: copy_blocks(&g.protected, ranges),
        clean: copy_blocks(&g.clean, ranges),
        absent: copy_blocks(&g.absent, ranges),
        held: copy_blocks(&g.held, ranges),
        aliased: copy_blocks(&g.aliased, ranges),
        foreign: g.foreign.iter().copied().filter(|&b| contains(b)).collect(),
        kernel: g.kernel.clone(),
        changing: g.changing.clone(),
        opened: Mutex::new(g
            .opened
            .lock().unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(b, _)| contains(**b))
            .map(|(&b, &t)| (b, t))
            .collect()),
    }
}

/// Exclusive metadata access, temporarily released by run(). The gate is a
/// mapping/flip lifetime pin, never the serialization point between ranges.
pub(super) struct Write {
    inner: Option<RwLockWriteGuard<'static, Guards>>,
    _gate: Option<RwLockReadGuard<'static, ()>>,
    enabled: bool,
    pinned: bool,
    #[cfg(feature = "diagnostics")]
    since: std::time::Instant,
}

impl std::ops::Deref for Write {
    type Target = Guards;
    fn deref(&self) -> &Guards {
        self.inner.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for Write {
    fn deref_mut(&mut self) -> &mut Guards {
        self.inner.as_mut().unwrap()
    }
}

impl Write {
    pub(super) fn enabled(&self) -> bool {
        self.enabled
    }
    pub(super) fn can_protect(&self) -> bool {
        !self.enabled || self.pinned && MAPPERS.load(SeqCst) == 0
    }
    pub(super) fn lock() -> Self {
        loop {
            let enabled = on();
            // Mappers hold this shared too. Only flip's short apply holds it
            // alone, and that never calls cache/submission-dependent code.
            let gate = if enabled && MAPPER.get() == 0 {
                Some(GATE.read().unwrap_or_else(|e| e.into_inner()))
            } else {
                None
            };
            let pinned = gate.is_some() || MAPPER.get() != 0;
            let inner = guards_raw();
            if enabled != on() {
                drop(inner);
                drop(gate);
                continue;
            }
            return Self {
                inner: Some(inner),
                _gate: gate,
                enabled,
                pinned,
                #[cfg(feature = "diagnostics")]
                since: std::time::Instant::now(),
            };
        }
    }

    fn release(&mut self) {
        #[cfg(feature = "diagnostics")]
        count(4, self.since.elapsed().as_nanos() as u64);
        self.inner.take();
    }

    fn reacquire(&mut self) {
        self.inner = Some(guards_raw());
        #[cfg(feature = "diagnostics")]
        {
            self.since = std::time::Instant::now();
        }
    }

    pub(super) fn wait(&mut self, ranges: &[(usize, usize)]) {
        if !self.enabled {
            return;
        }
        while let Some(done) = self
            .transitions
            .iter()
            .find(|t| overlaps(&t.ranges, ranges))
            .map(|t| t.done.clone())
        {
            self.release();
            let began = std::time::Instant::now();
            let mut finished = done.0.lock().unwrap_or_else(|e| e.into_inner());
            while !*finished {
                finished = done.1.wait(finished).unwrap_or_else(|e| e.into_inner());
            }
            drop(finished);
            count(2, 1);
            count(3, began.elapsed().as_nanos() as u64);
            self.reacquire();
        }
    }

    pub(super) fn wait_all(&mut self) {
        self.wait(&[(0, usize::MAX)]);
    }

    pub(super) fn run<T>(&mut self, mut ranges: Ranges, opening: bool, f: impl FnOnce(&mut Guards) -> T) -> Option<T> {
        if !self.enabled {
            return Some(f(self));
        }
        normalize(&mut ranges);
        if ranges.is_empty() {
            return Some(f(self));
        }
        // The gate pins the alias table. Reserve ALL aliases, even when only
        // one view will be opened; every alias loses its clean certificate.
        let mut others = Vec::new();
        for &(a, b) in &ranges {
            for (_, shown) in elsewhere(a * BLOCK, b.saturating_mul(BLOCK).saturating_sub(a * BLOCK)) {
                others.extend(shown.into_iter().map(|v| (v / BLOCK, v / BLOCK + 1)));
            }
            for block in self.aliased.range(a..b) {
                others.extend(
                    crate::inplace::pages_of(block * BLOCK)
                        .into_iter()
                        .map(|v| (v / BLOCK, v / BLOCK + 1)),
                );
            }
        }
        ranges.extend(others);
        normalize(&mut ranges);
        self.wait(&ranges);
        if !opening && MAPPERS.load(SeqCst) != 0 {
            skipped();
            return None;
        }
        let generation = GENERATION.load(SeqCst);
        let mut local = snapshot(self, &ranges);
        let published: Vec<_> = local
            .clean
            .range(..)
            .chain(local.held.range(..))
            .filter(|&b| PUBLISHED.any(b, b + 1))
            .collect();
        // Readers need no wait: while transitioning their answer is conservative.
        replace_blocks(&mut self.clean, &Blocks::new(), &ranges);
        replace_blocks(&mut self.held, &Blocks::new(), &ranges);
        for &b in &published {
            unpublish(b);
        }
        let done = Arc::new((Mutex::new(false), Condvar::new()));
        self.transitions.push(Transition {
            ranges: ranges.clone(),
            done: done.clone(),
        });
        OWNED.with(|owned| *owned.borrow_mut() = copy_blocks(&local.protected, &ranges));
        count(0, 1);
        self.release();
        OUTSIDE.set(true);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut local)));
        OUTSIDE.set(false);
        self.reacquire();
        if generation != GENERATION.load(SeqCst) || result.is_err() {
            // The mapping intent drains this reservation before changing its
            // view. Keep ownership of every successful protection and abandon
            // certification; a mapping-only generation change cannot orphan RO.
            local.clean = Blocks::new();
            local.held = Blocks::new();
            count(5, 1);
        }
        replace_blocks(&mut self.protected, &local.protected, &ranges);
        replace_blocks(&mut self.clean, &local.clean, &ranges);
        replace_blocks(&mut self.absent, &local.absent, &ranges);
        replace_blocks(&mut self.held, &local.held, &ranges);
        replace_blocks(&mut self.aliased, &local.aliased, &ranges);
        for b in published {
            if self.clean.contains(b) || self.held.contains(b) {
                PUBLISHED.set(b);
                if BESIDE.any(b, b + 1) {
                    unpublish(b);
                }
            }
        }
        let at = self
            .transitions
            .iter()
            .position(|t| Arc::ptr_eq(&t.done, &done))
            .unwrap();
        self.transitions.swap_remove(at);
        *done.0.lock().unwrap_or_else(|e| e.into_inner()) = true;
        done.1.notify_all();
        match result {
            Ok(value) => Some(value),
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }
}

impl Drop for Write {
    fn drop(&mut self) {
        if self.inner.is_some() {
            self.release();
        }
    }
}

pub(super) fn outside() -> bool {
    OUTSIDE.get()
}

pub(super) fn mapping_active() -> bool {
    on() && MAPPERS.load(SeqCst) != 0
}

pub(super) fn skipped() {
    count(6, 1);
}

#[cfg(test)]
thread_local! {
    static AFTER_CHANGE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static FAIL_OPEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
#[cfg(test)]
pub(super) fn after_change() {
    let hook = AFTER_CHANGE.with(|h| h.borrow_mut().take());
    if let Some(hook) = hook {
        hook();
    }
}

pub(super) fn syscall<T>(f: impl FnOnce() -> T) -> T {
    if !outside() {
        return f();
    }
    let began = std::time::Instant::now();
    let result = f();
    count(1, began.elapsed().as_nanos() as u64);
    result
}

fn query(at: usize) -> Option<windows_sys::Win32::System::Memory::MEMORY_BASIC_INFORMATION> {
    use windows_sys::Win32::System::Memory::*;
    // SAFETY: initialized output of the required size.
    let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
    (syscall(|| unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) }) != 0)
        .then_some(info)
}

pub(super) fn may_protect(block: usize, n: usize) -> bool {
    use windows_sys::Win32::System::Memory::*;
    let Some(info) = query(block * BLOCK) else {
        return false;
    };
    info.State == MEM_COMMIT
        && (info.BaseAddress as usize).saturating_add(info.RegionSize) >= (block + n) * BLOCK
        && (info.Protect == PAGE_READWRITE
            || info.Protect == PAGE_READONLY && OWNED.with(|o| (block..block + n).all(|b| o.borrow().contains(b))))
}

pub(super) fn protect(g: &mut Guards, from: usize, to: usize) {
    if !outside() && mapping_active() {
        return;
    }
    // A waiter rechecks metadata: the preceding owner may have opened a
    // kernel-write interval, or the fault may have started a rest period.
    let mut run = None;
    for b in from..to {
        let eligible = !g.protected.contains(b) && !g.foreign.contains(&b) && !g.left_alone(b) && !g.rests(b, rest());
        if eligible {
            run.get_or_insert(b);
        } else if let Some(first) = run.take() {
            protect_here(g, first, b);
        }
    }
    if let Some(first) = run {
        protect_here(g, first, to);
    }
    if cover_inner(g, from, to) {
        for b in from..to {
            if g.protected.contains(b) && !g.left_alone(b) {
                g.clean.insert(b);
            }
        }
    }
}

/// Open only plain pages, preserving title protections and ownership on a
/// failed syscall. Mixed blocks are handled a kernel page at a time; otherwise
/// the existing view/region run boundaries are retained.
pub(super) fn unguard(g: &Guards, blocks: &[usize]) {
    use windows_sys::Win32::System::Memory::*;
    #[cfg(feature = "diagnostics")]
    let began = std::time::Instant::now();
    let mut sorted = blocks.to_vec();
    sorted.retain(|&b| g.protected.contains(b));
    sorted.sort_unstable();
    sorted.dedup();
    for &block in &sorted {
        crate::ahead::written_blocks(block, block + 1);
        g.clean.remove(block);
        unpublish(block);
    }
    #[cfg(test)]
    if FAIL_OPEN.get() {
        return;
    }
    let mut i = 0;
    while i < sorted.len() {
        let first = sorted[i];
        let mut last = first + 1;
        i += 1;
        while guard_runs() && i < sorted.len() && sorted[i] == last {
            last += 1;
            i += 1;
        }
        for (mut at, to) in view_pieces(first, last) {
            while at < to {
                let n = alike(at, to);
                let mut old = 0;
                if n > 0 && change(OPENING, at, n, PAGE_READWRITE, &mut old) {
                    for b in at..at + n {
                        g.protected.remove(b);
                        PROTECTED.clear(b);
                    }
                    at += n;
                    continue;
                }
                let mut resolved = true;
                for page in (at * BLOCK..(at + 1) * BLOCK).step_by(KERNEL_PAGE) {
                    let Some(info) = query(page) else {
                        resolved = false;
                        continue;
                    };
                    if info.State == MEM_COMMIT && info.Protect == PAGE_READONLY {
                        // SAFETY: an owned page; do not overwrite mixed title protections.
                        resolved &= syscall(|| unsafe {
                            VirtualProtect(page as *const _, KERNEL_PAGE, PAGE_READWRITE, &mut old)
                        }) != 0;
                    }
                }
                if resolved {
                    g.protected.remove(at);
                    PROTECTED.clear(at);
                }
                at += 1;
            }
        }
    }
    #[cfg(feature = "diagnostics")]
    tally(8, began.elapsed().as_nanos() as u64);
}

#[cfg(feature = "diagnostics")]
static COUNTS: [AtomicU64; 7] = [const { AtomicU64::new(0) }; 7];
fn count(which: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    COUNTS[which].fetch_add(n, std::sync::atomic::Ordering::Relaxed);
    let _ = (which, n);
}

#[cfg(feature = "diagnostics")]
pub(super) fn line() {
    let c = COUNTS
        .each_ref()
        .map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed));
    tracing::info!(target: "victory_gpu::host", "guard transactions: {} transitions, {:.3} ms syscalls outside lock, {} waits / {:.3} ms, {} redo/abandon, {:.3} ms global write lock held, {} mapping skips",
        c[0], c[1] as f64 / 1e6, c[2], c[3] as f64 / 1e6, c[5], c[4] as f64 / 1e6, c[6]);
}

#[cfg(test)]
mod tests {
    use super::super::tests::{drop_views, two_views};
    use super::*;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    fn child(name: &str) -> bool {
        if std::env::var_os("VICTORY_GUARD_TX_TEST_CHILD").is_some() {
            assert!(on());
            return false;
        }
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("watch::tx::tests::{name}"), "--nocapture"])
            .env("VICTORY_GUARD_TX_TEST_CHILD", "1")
            .env("VICTORY_GUARD_TX", "1")
            .env("VICTORY_GUARD_REST", "0")
            .env("VICTORY_FLIP", "")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        true
    }

    fn receive<T>(rx: &Receiver<T>) -> T {
        rx.recv_timeout(Duration::from_secs(10))
            .expect("transaction did not make progress")
    }

    fn paused_guard(at: usize) -> (Receiver<()>, std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let (ready, arrived) = channel();
        let (resume, go) = channel();
        let thread = std::thread::spawn(move || {
            AFTER_CHANGE.with(|h| {
                *h.borrow_mut() = Some(Box::new(move || {
                    ready.send(()).unwrap();
                    receive(&go);
                }))
            });
            assert!(guard(at, at + BLOCK).is_some());
        });
        (arrived, resume, thread)
    }

    #[test]
    fn overlapping_aliases_wait_while_unrelated_blocks_progress() {
        if child("overlapping_aliases_wait_while_unrelated_blocks_progress") {
            return;
        }
        let (section, one, two) = two_views(2 * BLOCK);
        let (arrived, resume, first) = paused_guard(one);
        receive(&arrived);
        let g = GUARDS.try_read().expect("syscall must not hold GUARDS");
        assert!(!g.clean.contains(one / BLOCK));
        assert_eq!(g.transitions.len(), 1);
        // A second read lock proves lookups are genuinely shared with GUARDS_RWLOCK off.
        let shared = guards_read();
        drop(shared);
        drop(g);
        let (started, starting) = channel();
        let (done, finished) = channel();
        let alias = std::thread::spawn(move || {
            started.send(()).unwrap();
            guard(two, two + BLOCK).unwrap();
            done.send(()).unwrap();
        });
        receive(&starting);
        assert!(finished.recv_timeout(Duration::from_millis(40)).is_err());
        let (done, independent) = channel();
        let other = std::thread::spawn(move || {
            guard(one + BLOCK, one + 2 * BLOCK).unwrap();
            done.send(()).unwrap();
        });
        receive(&independent);
        resume.send(()).unwrap();
        receive(&finished);
        first.join().unwrap();
        alias.join().unwrap();
        other.join().unwrap();
        assert!(!writable(one) && !writable(two));
        drop_views(section, &[one, two], 2 * BLOCK);
    }

    #[test]
    fn veh_fault_waits_without_blocking_transition_completion() {
        if child("veh_fault_waits_without_blocking_transition_completion") {
            return;
        }
        let (section, one, two) = two_views(BLOCK);
        let (arrived, resume, first) = paused_guard(one);
        receive(&arrived);
        assert!(!writable(one));
        let (started, starting) = channel();
        let (done, finished) = channel();
        let writer = std::thread::spawn(move || {
            let _reading = title_memory_reading();
            started.send(()).unwrap();
            // SAFETY: mapped test page. This executes the actual VEH while
            // the title thread owns MAPPING shared, as an in-place user can.
            unsafe {
                (one as *mut u32).write_volatile(0x12345678);
            }
            done.send(()).unwrap();
        });
        receive(&starting);
        assert!(finished.recv_timeout(Duration::from_millis(40)).is_err());
        resume.send(()).unwrap();
        receive(&finished);
        first.join().unwrap();
        writer.join().unwrap();
        // SAFETY: the alias of the same mapped page, with the writer joined.
        assert_eq!(unsafe { (two as *const u32).read_volatile() }, 0x12345678);
        let (_, written) = writes(two, two + BLOCK, true).unwrap();
        assert!(written.iter().any(|w| w.0 == two / BLOCK));
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn remap_intent_abandons_clean_state_and_drains_before_unmapping() {
        if child("remap_intent_abandons_clean_state_and_drains_before_unmapping") {
            return;
        }
        use windows_sys::Win32::System::Memory::*;
        let (section, one, two) = two_views(BLOCK);
        let (arrived, resume, first) = paused_guard(one);
        receive(&arrived);
        let before = GENERATION.load(SeqCst);
        let (done, finished) = channel();
        let mapper = std::thread::spawn(move || {
            let _mapping = title_memory_remapping();
            assert!(!guards_read().clean.contains(one / BLOCK));
            title_memory_unmapping(one, BLOCK);
            // SAFETY: replace the test's own mapping at the same address.
            unsafe {
                assert_ne!(UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: one as *mut _ }), 0);
                let mapped = MapViewOfFileEx(section as _, FILE_MAP_WRITE, 0, 0, BLOCK, one as *const _);
                assert_eq!(mapped.Value as usize, one);
            }
            title_memory_remapped(one, BLOCK);
            crate::inplace::title_memory_view(one, BLOCK, section, 0);
            done.send(()).unwrap();
        });
        let began = std::time::Instant::now();
        while GENERATION.load(SeqCst) == before {
            assert!(began.elapsed() < Duration::from_secs(10));
            std::thread::yield_now();
        }
        assert!(finished.try_recv().is_err());
        let began = std::time::Instant::now();
        drop(GUARDS.read().unwrap());
        assert!(
            began.elapsed() < Duration::from_secs(1),
            "mapper retained GUARDS while draining"
        );
        resume.send(()).unwrap();
        receive(&finished);
        first.join().unwrap();
        mapper.join().unwrap();
        assert!(writable(one) && writable(two));
        assert!(!PROTECTED.any(one / BLOCK, one / BLOCK + 1));
        guard(one, one + BLOCK).unwrap();
        assert!(!writable(one) && !writable(two));
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn flip_drains_and_legacy_handler_keeps_protection_ownership() {
        if child("flip_drains_and_legacy_handler_keeps_protection_ownership") {
            return;
        }
        let (section, one, two) = two_views(BLOCK);
        let (arrived, resume, first) = paused_guard(one);
        receive(&arrived);
        let (started, starting) = channel();
        let (done, finished) = channel();
        let controller = std::thread::spawn(move || {
            started.send(()).unwrap();
            while !flip(|| victory_core::flip::GUARD_TX.set(victory_core::flip::Side::A)) {
                std::thread::yield_now();
            }
            done.send(()).unwrap();
        });
        receive(&starting);
        assert!(finished.recv_timeout(Duration::from_millis(40)).is_err());
        resume.send(()).unwrap();
        receive(&finished);
        first.join().unwrap();
        controller.join().unwrap();
        assert!(!on());
        writing(one, BLOCK);
        assert!(writable(one));
        assert!(!guards_read().clean.contains(two / BLOCK));
        assert!(flip(|| victory_core::flip::GUARD_TX.set(victory_core::flip::Side::B)));
        guard(one, one + BLOCK).unwrap();
        assert!(!writable(one) && !writable(two));
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn title_owned_readonly_protection_is_never_adopted_or_opened() {
        if child("title_owned_readonly_protection_is_never_adopted_or_opened") {
            return;
        }
        use windows_sys::Win32::System::Memory::*;
        let (section, one, two) = two_views(BLOCK);
        let mut old = 0;
        // SAFETY: deliberately protect our own test view as the title would.
        assert_ne!(
            unsafe { VirtualProtect(one as *const _, BLOCK, PAGE_READONLY, &mut old) },
            0
        );
        guard(one, one + BLOCK).unwrap();
        assert!(!PROTECTED.any(one / BLOCK, one / BLOCK + 1));
        writing(one, BLOCK);
        assert!(!writable(one) && writable(two));
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn failed_open_keeps_handler_ownership_and_invalidates_every_alias() {
        if child("failed_open_keeps_handler_ownership_and_invalidates_every_alias") {
            return;
        }
        let (section, one, two) = two_views(BLOCK);
        writes(one, one + BLOCK, true).unwrap();
        writes(two, two + BLOCK, true).unwrap();
        assert!(published(one, one + BLOCK) && published(two, two + BLOCK));
        FAIL_OPEN.set(true);
        writing(one, BLOCK);
        assert!(!writable(one));
        assert!(PROTECTED.any(one / BLOCK, one / BLOCK + 1));
        assert!(guards_read().protected.contains(one / BLOCK));
        assert!(!published(one, one + BLOCK) && !published(two, two + BLOCK));
        FAIL_OPEN.set(false);
        writing(one, BLOCK);
        assert!(writable(one));
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn mapper_callback_can_wait_for_a_refresh_owning_a_cache_lock() {
        if child("mapper_callback_can_wait_for_a_refresh_owning_a_cache_lock") {
            return;
        }
        let (section, one, two) = two_views(BLOCK);
        writes(one, one + BLOCK, true).unwrap();
        let cache = Arc::new(Mutex::new(()));
        let held = cache.lock().unwrap();
        let other = cache.clone();
        let (ready, entered) = channel();
        let mapper = std::thread::spawn(move || {
            let _mapping = mapping();
            ready.send(()).unwrap();
            let _cache = other.lock().unwrap();
        });
        receive(&entered);
        // The mapper now needs our cache. A new guard must return a dirty
        // answer without waiting on its gate, and an existing guard can open.
        assert_eq!(guard(one, one + BLOCK), Some(vec![one / BLOCK]));
        writing(one, BLOCK);
        assert!(writable(one));
        drop(held);
        mapper.join().unwrap();
        drop_views(section, &[one, two], BLOCK);
    }

    #[test]
    fn flip_defers_instead_of_waiting_for_a_mapper_callback() {
        if child("flip_defers_instead_of_waiting_for_a_mapper_callback") {
            return;
        }
        let _mapping = mapping();
        assert!(!flip(|| panic!("must remain pending")));
    }

    #[test]
    fn submission_flip_uses_the_registry_and_restores_the_environment() {
        if child("submission_flip_uses_the_registry_and_restores_the_environment") {
            return;
        }
        use victory_core::flip::{self, Side};
        flip::configure_for_tests(&[&flip::GUARD_TX], Duration::from_secs(3), Duration::ZERO);
        for (side, expected) in [(Side::A, false), (Side::B, true), (Side::Env, true)] {
            flip::request(side);
            crate::flip::at_submission(|| {}, || {});
            assert!(flip::pending().is_none());
            assert_eq!(on(), expected);
        }
    }
}
