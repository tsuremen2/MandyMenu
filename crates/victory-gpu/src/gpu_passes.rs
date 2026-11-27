//! Release-build GPU pass costs, read only at the existing list landings.
//!
//! Blocks belong to a recorded list until reset or drop, including repeat
//! submissions. No fence, wait or submission is added to the title's path.
//! Gaps include untimed work (preludes, card compare lists and present copies)
//! as well as true idle. Gaps longer than one second are counted separately.
//! Wide and paired flags describe forms allowed for a program; translation
//! decides which form is actually kept. Flags are inspected on the present
//! thread, never while recording or landing a list.
//! An entry's flags combine both stages; an uninspected shader prints `?`
//! unless the other stage already establishes that flag.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use crate::pipeline::{Shader, host::HostPipeline};

const BLOCK: u32 = 64;
// 8192 (was 2048): with ~200 lists a frame and frames in flight the pool ran out ("pool full"
// 3,800-5,600 a second, run gpusplit1, 2026-11-26), leaving those lists untimed. 4 MiB of read-back.
const BLOCKS: u32 = 8192;
const CSV_HEADER: &str = "rank,stage,shader_a,shader_b,gpu_ms_per_frame,pct_of_timed,ms_per_run,runs_per_frame,ops_per_frame,w64,wide_ok,pairs_ok,rt";
static POOL: OnceLock<Option<Pool>> = OnceLock::new();
static FRAME_STAMPS: AtomicU32 = AtomicU32::new(0);
static STAMPS_CAPPED: AtomicU64 = AtomicU64::new(0);
static POOL_FULL: AtomicU64 = AtomicU64::new(0);

fn level() -> u32 {
    static LEVEL: OnceLock<u32> = OnceLock::new();
    *LEVEL.get_or_init(|| {
        let level = match std::env::var("VICTORY_GPU_PASSES").as_deref() {
            Ok("1") => 1,
            Ok("2") => 2,
            _ => 0,
        };
        // Any presence disables late wait in this base, in all builds.
        if level != 0 && std::env::var_os("VICTORY_GPU_TIMING").is_some() {
            tracing::warn!("GPU passes: disabled while VICTORY_GPU_TIMING is set");
            return 0;
        }
        level
    })
}

fn cap() -> u32 {
    static CAP: OnceLock<u32> = OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("VICTORY_GPU_PASSES_CAP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(4096)
    })
}

/// The mapping lives as long as the owning read-back resource in `Pool`.
struct Mapped(*const u64);
// SAFETY: CPU reads occur only after the existing landing wait. Each live
// list owns disjoint blocks, protected by its state lock until reset/drop.
unsafe impl Send for Mapped {}
// SAFETY: the GPU writes disjoint owned blocks; CPU readers use the list's
// state lock and only read a completed submission's resolved query values.
unsafe impl Sync for Mapped {}

pub(crate) struct Pool {
    heap: ID3D12QueryHeap,
    readback: ID3D12Resource,
    mapped: Mapped,
    // Lists retain the recycler so local test pools have the same drop path.
    free: Arc<Mutex<Vec<u32>>>,
    frequency: u64,
}

impl Pool {
    pub(crate) fn new(device: &ID3D12Device, frequency: u64) -> windows::core::Result<Self> {
        let mut heap: Option<ID3D12QueryHeap> = None;
        let mut readback: Option<ID3D12Resource> = None;
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: u64::from(BLOCK * BLOCKS) * 8,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        // SAFETY: plain creation of a timestamp heap and correctly sized
        // READBACK buffer. The persistent mapping is owned by that resource.
        unsafe {
            device.CreateQueryHeap(
                &D3D12_QUERY_HEAP_DESC {
                    Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP,
                    Count: BLOCK * BLOCKS,
                    NodeMask: 0,
                },
                &mut heap,
            )?;
            device.CreateCommittedResource(
                &D3D12_HEAP_PROPERTIES {
                    Type: D3D12_HEAP_TYPE_READBACK,
                    ..Default::default()
                },
                D3D12_HEAP_FLAG_NONE,
                &desc,
                D3D12_RESOURCE_STATE_COPY_DEST,
                None,
                &mut readback,
            )?;
            let missing = || windows::core::Error::from_hresult(windows::Win32::Foundation::E_FAIL);
            let heap = heap.ok_or_else(missing)?;
            let readback = readback.ok_or_else(missing)?;
            let mut data = std::ptr::null_mut();
            readback.Map(0, None, Some(&mut data))?;
            if data.is_null() || frequency == 0 {
                return Err(missing());
            }
            Ok(Self {
                heap,
                readback,
                mapped: Mapped(data.cast()),
                free: Arc::new(Mutex::new((0..BLOCKS).rev().collect())),
                frequency,
            })
        }
    }

    fn stamp(&self, state: &mut State, list: &ID3D12GraphicsCommandList) -> bool {
        if state.used / BLOCK == state.blocks.len() as u32 {
            let block = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop();
            let Some(block) = block else {
                POOL_FULL.fetch_add(1, Relaxed);
                return false;
            };
            state.blocks.push(block);
        }
        let index = state.query(state.used);
        // SAFETY: the open command list owns this unused query slot until
        // its next reset; the global pool outlives every submitted list.
        unsafe { list.EndQuery(&self.heap, D3D12_QUERY_TYPE_TIMESTAMP, index) };
        state.used += 1;
        true
    }
}

fn pool() -> Option<&'static Pool> {
    if let Some(pool) = POOL.get() {
        return pool.as_ref();
    }
    // Absence is transient during host startup; only a live-host failure sticks.
    let host = crate::host::host()?;
    POOL.get_or_init(|| {
        // SAFETY: querying the live host's direct queue.
        let made = unsafe { host.queue().GetTimestampFrequency() }
            .and_then(|frequency| Pool::new(&host.device, frequency));
        match made {
            Ok(pool) => Some(pool),
            Err(error) => {
                tracing::warn!(%error, "GPU passes: timestamp pool unavailable");
                None
            }
        }
    })
    .as_ref()
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Kind {
    Graphics,
    Mesh,
    Compute,
    ListStart,
    OverCap,
}

impl Kind {
    fn text(self) -> &'static str {
        match self {
            Self::Graphics => "vs/ps",
            Self::Mesh => "ms/ps",
            Self::Compute => "cs",
            Self::ListStart => "(list start)",
            Self::OverCap => "(over cap)",
        }
    }
}

type Shaders = [Option<Arc<Shader>>; 2];
type Key = (Kind, usize, usize);

fn key(kind: Kind, shaders: &[Option<&Arc<Shader>>; 2]) -> Key {
    let [a, b] = shaders.map(|s| s.map_or(0, |s| Arc::as_ptr(s) as usize));
    (kind, a, b)
}

#[derive(Clone)]
struct Run {
    at: u32,
    kind: Kind,
    shaders: Shaders,
    ops: u32,
}

impl Run {
    fn key(&self) -> Key {
        key(self.kind, &self.shaders.each_ref().map(Option::as_ref))
    }
}

#[derive(Default)]
struct State {
    blocks: Vec<u32>,
    used: u32,
    runs: Vec<Run>,
    valid: bool,
    ended: bool,
    recycler: Option<Arc<Mutex<Vec<u32>>>>,
}

impl State {
    fn query(&self, at: u32) -> u32 {
        self.blocks[(at / BLOCK) as usize] * BLOCK + at % BLOCK
    }

    fn give_blocks(&mut self) {
        if let Some(free) = &self.recycler {
            free.lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(self.blocks.drain(..));
        }
    }
}

/// One recording's queries, retained across all submissions until reset.
#[derive(Default)]
pub(crate) struct ListPasses(Mutex<State>);

impl Drop for ListPasses {
    fn drop(&mut self) {
        self.0
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .give_blocks();
    }
}

/// Begin already emits a timestamp; such lists cannot skip their reset.
pub(crate) fn recording() -> bool {
    level() != 0
}

pub(crate) fn begin(passes: &ListPasses, list: &ID3D12GraphicsCommandList) {
    if level() == 0 {
        return;
    }
    if let Some(pool) = pool() {
        begin_in(pool, passes, list);
    }
}

pub(crate) fn begin_in(pool: &Pool, passes: &ListPasses, list: &ID3D12GraphicsCommandList) {
    let mut state = passes.0.lock().unwrap_or_else(|e| e.into_inner());
    state.give_blocks();
    state.recycler = Some(Arc::clone(&pool.free));
    state.runs.clear();
    state.used = 0;
    state.ended = false;
    state.valid = pool.stamp(&mut state, list);
    state.runs.push(Run {
        at: 0,
        kind: Kind::ListStart,
        shaders: [None, None],
        ops: 0,
    });
}

struct Budget<'a> {
    level: u32,
    cap: u32,
    stamps: &'a AtomicU32,
    capped: &'a AtomicU64,
}

/// Pure recording decision; merging precedes the cap check at level one.
#[derive(Debug, Eq, PartialEq)]
enum Next {
    Merge,
    Run,
    OverCap,
    MergeOverCap,
}

fn next_run(last: Option<Key>, incoming: Key, level: u32, capped: bool) -> Next {
    if level == 1 && last == Some(incoming) {
        Next::Merge
    } else if capped {
        if last.is_some_and(|k| k.0 == Kind::OverCap) {
            Next::MergeOverCap
        } else {
            Next::OverCap
        }
    } else {
        Next::Run
    }
}

pub(crate) fn op(passes: &ListPasses, list: &ID3D12GraphicsCommandList, p: &HostPipeline) {
    if level() == 0 {
        return;
    }
    let Some(pool) = pool() else { return };
    let kind = if p.compute {
        Kind::Compute
    } else if p.mesh {
        Kind::Mesh
    } else {
        Kind::Graphics
    };
    let shaders = [
        p.stages.first().map(|s| &s.shader),
        p.stages.get(1).map(|s| &s.shader),
    ];
    record_run(
        pool,
        passes,
        list,
        key(kind, &shaders),
        shaders,
        &Budget {
            level: level(),
            cap: cap(),
            stamps: &FRAME_STAMPS,
            capped: &STAMPS_CAPPED,
        },
    );
}

fn record_run(
    pool: &Pool,
    passes: &ListPasses,
    list: &ID3D12GraphicsCommandList,
    incoming: Key,
    shaders: [Option<&Arc<Shader>>; 2],
    budget: &Budget<'_>,
) {
    let mut state = passes.0.lock().unwrap_or_else(|e| e.into_inner());
    if !state.valid || state.ended {
        return;
    }
    let last = state.runs.last().map(Run::key);
    if next_run(last, incoming, budget.level, false) == Next::Merge {
        if let Some(run) = state.runs.last_mut() {
            run.ops = run.ops.saturating_add(1);
        }
        return;
    }
    // Reserve a normal run stamp atomically across recording threads.
    let reserved = budget
        .stamps
        .fetch_update(Relaxed, Relaxed, |n| (n < budget.cap).then(|| n + 1))
        .is_ok();
    let next = next_run(last, incoming, budget.level, !reserved);
    if !reserved {
        budget.capped.fetch_add(1, Relaxed);
    }
    if next == Next::MergeOverCap {
        if let Some(run) = state.runs.last_mut() {
            run.ops = run.ops.saturating_add(1);
        }
        return;
    }
    let at = state.used;
    if !pool.stamp(&mut state, list) {
        if reserved {
            let _ = budget
                .stamps
                .fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)));
        }
        return;
    }
    let (kind, shaders) = if next == Next::OverCap {
        // The one transition stamp also counts as a run stamp, beyond the cap.
        let _ = budget
            .stamps
            .fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_add(1)));
        (Kind::OverCap, [None, None])
    } else {
        (incoming.0, shaders.map(|s| s.cloned()))
    };
    state.runs.push(Run {
        at,
        kind,
        shaders,
        ops: 1,
    });
}

pub(crate) fn close(passes: &ListPasses, list: &ID3D12GraphicsCommandList) {
    if level() == 0 {
        return;
    }
    if let Some(pool) = pool() {
        close_in(pool, passes, list);
    }
}

pub(crate) fn close_in(pool: &Pool, passes: &ListPasses, list: &ID3D12GraphicsCommandList) {
    let mut state = passes.0.lock().unwrap_or_else(|e| e.into_inner());
    if !state.valid || state.ended {
        return;
    }
    if !pool.stamp(&mut state, list) {
        state.valid = false;
        return;
    }
    for (i, &block) in state.blocks.iter().enumerate() {
        let count = (state.used - i as u32 * BLOCK).min(BLOCK);
        // SAFETY: every query in this range was ended on this list; the
        // corresponding disjoint read-back range belongs to this recording.
        unsafe {
            list.ResolveQueryData(
                &pool.heap,
                D3D12_QUERY_TYPE_TIMESTAMP,
                block * BLOCK,
                count,
                &pool.readback,
                u64::from(block * BLOCK) * 8,
            );
        }
    }
    state.ended = true;
}

struct Sample {
    begin: u64,
    end: u64,
    runs: Vec<(Run, u64)>,
}

fn split_runs(runs: &[Run], stamps: &[u64]) -> Sample {
    Sample {
        begin: stamps[0],
        end: stamps[stamps.len() - 1],
        runs: runs
            .iter()
            .enumerate()
            .map(|(i, run)| {
                let end = runs.get(i + 1).map_or(stamps.len() - 1, |r| r.at as usize);
                (
                    run.clone(),
                    stamps[end].saturating_sub(stamps[run.at as usize]),
                )
            })
            .collect(),
    }
}

fn read_stamps(pool: &Pool, state: &State) -> Vec<u64> {
    (0..state.used)
        .map(|at| {
            // SAFETY: called only at an existing completed-list landing (or
            // after the test fence); the locked state still owns these blocks.
            unsafe { pool.mapped.0.add(state.query(at) as usize).read_volatile() }
        })
        .collect()
}

fn landed_in(pool: &Pool, passes: &ListPasses) -> Option<Sample> {
    let state = passes.0.lock().unwrap_or_else(|e| e.into_inner());
    if !state.valid || !state.ended || state.used < 2 {
        return None;
    }
    Some(split_runs(&state.runs, &read_stamps(pool, &state)))
}

pub(crate) fn landed(passes: &ListPasses) {
    if level() == 0 {
        return;
    }
    let Some(pool) = pool() else { return };
    // The list lock is released before taking the aggregator lock.
    if let Some(sample) = landed_in(pool, passes) {
        agg()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .landed(sample, pool.frequency);
    }
}

#[derive(Clone, Default)]
struct Entry {
    shaders: Shaders,
    ticks: u64,
    ops: u64,
    runs: u64,
}

#[derive(Clone, Default)]
struct Window {
    entries: HashMap<Key, Entry>,
    lists: u64,
    list_ticks: u64,
    gap_ticks: u64,
    gaps: u64,
    max_gap: u64,
    long_gaps: u64,
    frames: u64,
    gpu_ms_sum: f64,
    gpu_frames: f64,
    stamps_capped: u64,
    pool_full: u64,
}

impl Window {
    fn landed(&mut self, sample: &Sample, gap: u64, frequency: u64) {
        self.lists += 1;
        self.list_ticks += sample.end.saturating_sub(sample.begin);
        if gap > frequency {
            self.long_gaps += 1;
        } else if gap > 0 {
            self.gap_ticks += gap;
            self.gaps += 1;
            self.max_gap = self.max_gap.max(gap);
        }
        for (run, ticks) in &sample.runs {
            let entry = self.entries.entry(run.key()).or_insert_with(|| Entry {
                shaders: run.shaders.clone(),
                ..Default::default()
            });
            entry.ticks += ticks;
            entry.ops += u64::from(run.ops);
            entry.runs += 1;
        }
    }

    fn sorted(&self) -> Vec<(Key, &Entry)> {
        let mut rows: Vec<_> = self
            .entries
            .iter()
            .map(|(&key, entry)| (key, entry))
            .collect();
        rows.sort_by(|a, b| b.1.ticks.cmp(&a.1.ticks).then_with(|| a.0.cmp(&b.0)));
        rows
    }

    fn divisor(&self) -> f64 {
        self.frames.max(1) as f64
    }
    fn run_ticks(&self) -> u64 {
        self.entries.values().map(|e| e.ticks).sum()
    }
    fn mean_gpu_ms(&self) -> f64 {
        self.gpu_ms_sum / self.gpu_frames.max(1.0)
    }
}

#[derive(Default)]
struct Agg {
    second: Window,
    total: Window,
    last_end: Option<u64>,
    recording: bool,
    finished: bool,
}

impl Agg {
    fn landed(&mut self, sample: Sample, frequency: u64) {
        let gap = self
            .last_end
            .map_or(0, |end| sample.begin.saturating_sub(end));
        self.last_end = Some(self.last_end.unwrap_or(0).max(sample.end));
        self.second.landed(&sample, gap, frequency);
        if !self.finished {
            self.total.landed(&sample, gap, frequency);
        }
    }

    fn counters(&mut self) {
        let capped = STAMPS_CAPPED.swap(0, Relaxed);
        let full = POOL_FULL.swap(0, Relaxed);
        self.second.stamps_capped += capped;
        self.second.pool_full += full;
        if !self.finished {
            self.total.stamps_capped += capped;
            self.total.pool_full += full;
        }
    }

    fn frame(&mut self, recording: bool, finished: bool) -> bool {
        self.counters();
        if recording && !self.recording {
            self.total = Window::default();
            self.recording = true;
        }
        self.second.frames += 1;
        if !self.finished {
            self.total.frames += 1;
        }
        let final_report = finished && !self.finished;
        self.finished |= finished;
        final_report
    }

    fn second(&mut self, frames: f64, gpu_ms: f64) -> Window {
        self.counters();
        self.second.gpu_ms_sum += gpu_ms * frames;
        self.second.gpu_frames += frames;
        if !self.finished {
            // A bench reset can bisect this second. Weight only frames in
            // the new window, using the host's measured mean for this interval.
            let n = (self.total.frames as f64 - self.total.gpu_frames)
                .max(0.0)
                .min(frames);
            self.total.gpu_ms_sum += gpu_ms * n;
            self.total.gpu_frames += n;
        }
        std::mem::take(&mut self.second)
    }
}

fn agg() -> &'static Mutex<Agg> {
    static AGG: OnceLock<Mutex<Agg>> = OnceLock::new();
    AGG.get_or_init(Mutex::default)
}

#[derive(Clone, Copy, Default)]
struct Flags([Option<bool>; 4]);

fn shader_flags(shader: &Shader) -> Flags {
    use victory_shader::{Container, FourCC, emit};
    let container = shader.container();
    // Same wave64 retry eligibility, through this base's native-program and
    // host-settings readers; it has no per-program switch helper.
    let w64 = emit::host_settings()[0] == 32
        && shader.programs().and_then(|programs| {
            use victory_shader::HwStage;
            programs.into_iter().find(|p| {
                matches!(p.stage, HwStage::Vs | HwStage::Ps | HwStage::Cs | HwStage::Ms)
            })
        }).is_some_and(|p| p.stage == victory_shader::HwStage::Cs && p.wave64);
    let wide = w64 && std::env::var_os("VICTORY_WAVE_WIDE").is_some_and(|v| v == "1");
    // VICTORY_FIRST_HALF pairs interpolation operands, not host waves.
    // This base has no equivalent of VICTORY_WAVE_PAIRS: report unknown.
    let pairs = None;
    let rt = Container::parse(container)
        .ok()
        .and_then(|c| {
            c.part(FourCC::DXIL)
                .and_then(|p| victory_shader::native_programs(p.data).ok())
        })
        .is_some_and(|programs| {
            programs.iter().any(|program| {
                victory_shader::gfx10::decode(&program.code)
                    .ok()
                    .is_some_and(|instructions| {
                        instructions
                            .iter()
                            .any(|i| i.name().is_some_and(|name| name.starts_with("image_bvh")))
                    })
            })
        });
    Flags([Some(w64), Some(wide), pairs, Some(rt)])
}

// Retaining the Arc also prevents a stale flag if an address were reused
// after a bench reset released the last window holding that shader.
type FlagCache = HashMap<usize, (Arc<Shader>, Flags)>;

fn flags(entry: &Entry, cache: &FlagCache) -> [Option<bool>; 4] {
    let mut result = [Some(false); 4];
    for shader in entry.shaders.iter().flatten() {
        let found = cache.get(&(Arc::as_ptr(shader) as usize));
        for (i, value) in result.iter_mut().enumerate() {
            *value = match (*value, found) {
                (Some(true), _) => Some(true),
                (_, Some((_, Flags(f)))) if f[i] == Some(true) => Some(true),
                (Some(false), Some((_, Flags(f)))) if f[i] == Some(false) => Some(false),
                _ => None,
            };
        }
    }
    result
}

fn flag_text(flags: [Option<bool>; 4], letters: bool) -> String {
    flags
        .iter()
        .enumerate()
        .map(|(i, flag)| match flag {
            Some(true) => {
                if letters {
                    ['w', 'W', 'p', 'r'][i]
                } else {
                    '1'
                }
            }
            Some(false) => {
                if letters {
                    '-'
                } else {
                    '0'
                }
            }
            None => '?',
        })
        .collect()
}

fn hashes(entry: &Entry) -> [&str; 2] {
    entry
        .shaders
        .each_ref()
        .map(|s| s.as_ref().map_or("", |s| s.hash.as_str()))
}

fn ms(ticks: u64, frequency: u64) -> f64 {
    ticks as f64 * 1000.0 / frequency.max(1) as f64
}
fn percent(value: f64, of: f64) -> f64 {
    if of > 0.0 { value * 100.0 / of } else { 0.0 }
}

fn csv_text(window: &Window, frequency: u64, cache: &FlagCache) -> String {
    let mut text = format!("{CSV_HEADER}\n");
    let frames = window.divisor();
    for (i, (key, entry)) in window.sorted().iter().enumerate() {
        let [a, b] = hashes(entry);
        let f = flag_text(flags(entry, cache), false)
            .chars()
            .map(|c| c.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let _ = writeln!(
            text,
            "{},{},{a},{b},{:.6},{:.6},{:.6},{:.6},{:.6},{f}",
            i + 1,
            key.0.text(),
            ms(entry.ticks, frequency) / frames,
            percent(entry.ticks as f64, window.list_ticks as f64),
            ms(entry.ticks, frequency) / entry.runs.max(1) as f64,
            entry.runs as f64 / frames,
            entry.ops as f64 / frames
        );
    }
    text
}

fn summary_text(window: &Window, frequency: u64, level: u32, cap: u32) -> String {
    let n = window.divisor();
    let timed = ms(window.list_ticks, frequency) / n;
    format!(
        "frames: {}\nlists/frame: {:.6}\ntimed list ms/frame: {timed:.6}\nrun ms/frame: {:.6}\ngap ms/frame: {:.6}\ngaps/frame: {:.6}\nlargest gap ms: {:.6}\nlong gaps: {}\nmean gpu_ms: {:.6}\ncoverage vs gpu_ms: {:.6}%\nstamps capped: {}\npool full: {}\nVICTORY_GPU_PASSES: {level}\nVICTORY_GPU_PASSES_CAP: {cap}\n",
        window.frames,
        window.lists as f64 / n,
        ms(window.run_ticks(), frequency) / n,
        ms(window.gap_ticks, frequency) / n,
        window.gaps as f64 / n,
        ms(window.max_gap, frequency),
        window.long_gaps,
        window.mean_gpu_ms(),
        percent(timed, window.mean_gpu_ms()),
        window.stamps_capped,
        window.pool_full,
    )
}

fn table(window: &Window, frequency: u64, cache: &FlagCache) {
    let n = window.divisor();
    let timed = ms(window.list_ticks, frequency) / n;
    let mut text = format!(
        "GPU passes total: {} frames, timed list {timed:.6} ms/frame, run {:.6} ms/frame, gap {:.6} ms/frame, coverage {:.2}% of mean gpu_ms {:.6}\nrank  ms/frame  % timed  runs/frame  ops/frame  stage  hashes  flags(w64 wide pairs rt)\n",
        window.frames,
        ms(window.run_ticks(), frequency) / n,
        ms(window.gap_ticks, frequency) / n,
        percent(timed, window.mean_gpu_ms()),
        window.mean_gpu_ms(),
    );
    for (i, (key, entry)) in window.sorted().iter().take(30).enumerate() {
        let [a, b] = hashes(entry);
        let _ = writeln!(
            text,
            "{:>2}  {:>9.6}  {:>7.2}  {:>10.3}  {:>9.3}  {}  {a}/{b}  {}",
            i + 1,
            ms(entry.ticks, frequency) / n,
            percent(entry.ticks as f64, window.list_ticks as f64),
            entry.runs as f64 / n,
            entry.ops as f64 / n,
            key.0.text(),
            flag_text(flags(entry, cache), true)
        );
    }
    println!("{text}");
}

fn csv_path() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        std::env::var_os("VICTORY_GPU_PASSES_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                let frames = PathBuf::from(std::env::var_os("VICTORY_FRAMES_FILE")?);
                let mut name = frames.file_stem()?.to_os_string();
                name.push("-gpu-passes.csv");
                Some(frames.with_file_name(name))
            })
    })
    .as_deref()
}

fn write_atomic(path: &Path, text: &str) -> std::io::Result<()> {
    let mut temporary = path.as_os_str().to_os_string();
    temporary.push(".tmp");
    std::fs::write(&temporary, text)?;
    std::fs::rename(&temporary, path)
}

fn write_report(window: &Window, frequency: u64, cache: &FlagCache) {
    let Some(path) = csv_path() else { return };
    let result = (|| {
        write_atomic(path, &csv_text(window, frequency, cache))?;
        let mut name = path.file_stem().unwrap_or_default().to_os_string();
        name.push("-summary.txt");
        write_atomic(
            &path.with_file_name(name),
            &summary_text(window, frequency, level(), cap()),
        )
    })();
    if let Err(error) = result {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Relaxed) {
            tracing::warn!(%error, path = %path.display(), "GPU passes: report write failed");
        }
    }
}

struct Reporter {
    cache: FlagCache,
    table_at: Instant,
    csv_at: Instant,
}

impl Reporter {
    fn new() -> Self {
        Self {
            cache: HashMap::new(),
            table_at: Instant::now(),
            csv_at: Instant::now(),
        }
    }

    /// Flags for the window's shaders not inspected yet, most costly first.
    /// On the present thread: per second at most 64 shaders and about 4 ms
    /// (a frame hitch otherwise); at the final report every one of the top
    /// 30 and about 200 ms for the rest.
    fn inspect(&mut self, window: &Window, final_report: bool) {
        let mut remaining = 64;
        let started = Instant::now();
        let mut others_at = None;
        for (rank, (_, entry)) in window.sorted().iter().enumerate() {
            if final_report && rank >= 30 {
                let start = others_at.get_or_insert_with(Instant::now);
                if start.elapsed() >= Duration::from_millis(200) {
                    return;
                }
            }
            for shader in entry.shaders.iter().flatten() {
                let pointer = Arc::as_ptr(shader) as usize;
                if let std::collections::hash_map::Entry::Vacant(slot) = self.cache.entry(pointer) {
                    if !final_report
                        && (remaining == 0 || started.elapsed() >= Duration::from_millis(4))
                    {
                        return;
                    }
                    if others_at.is_some_and(|start| start.elapsed() >= Duration::from_millis(200))
                    {
                        return;
                    }
                    slot.insert((Arc::clone(shader), shader_flags(shader)));
                    remaining -= usize::from(!final_report);
                }
            }
        }
    }
}

fn reporter() -> &'static Mutex<Reporter> {
    static REPORTER: OnceLock<Mutex<Reporter>> = OnceLock::new();
    REPORTER.get_or_init(|| Mutex::new(Reporter::new()))
}

pub(crate) fn frame() {
    if level() == 0 {
        return;
    }
    FRAME_STAMPS.store(0, Relaxed);
    let frequency = pool().map_or(1, |pool| pool.frequency);
    let recording = victory_core::bench::recording();
    let finished = victory_core::bench::finished();
    let mut reporter = reporter().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let print = now.duration_since(reporter.table_at) >= Duration::from_secs(10);
    let csv = now.duration_since(reporter.csv_at) >= Duration::from_secs(5);
    let (window, final_report) = {
        let mut agg = agg().lock().unwrap_or_else(|e| e.into_inner());
        let final_report = agg.frame(recording, finished);
        let window = (final_report || (!agg.finished && (print || csv))).then(|| agg.total.clone());
        (window, final_report)
    };
    let Some(window) = window else { return };
    if final_report {
        reporter.inspect(&window, true);
    }
    if print || final_report {
        table(&window, frequency, &reporter.cache);
        reporter.table_at = now;
    }
    if csv || final_report {
        write_report(&window, frequency, &reporter.cache);
        reporter.csv_at = now;
    }
}

pub(crate) fn second_line(frames: f64, gpu_ms: f64, frame_ms: f64) {
    if level() == 0 {
        return;
    }
    let frequency = pool().map_or(1, |pool| pool.frequency);
    let window = agg()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .second(frames, gpu_ms);
    reporter()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .inspect(&window, false);
    let n = window.divisor();
    let timed = ms(window.list_ticks, frequency) / n;
    let runs: u64 = window.entries.values().map(|e| e.runs).sum();
    let ops: u64 = window.entries.values().map(|e| e.ops).sum();
    let mut top = String::new();
    for (key, entry) in window.sorted().iter().take(8) {
        if !top.is_empty() {
            top.push_str(", ");
        }
        let [a, b] = hashes(entry);
        let _ = write!(
            top,
            "{} {a}/{b} {:.3} ms ({:.2} runs, {:.2} ops)",
            key.0.text(),
            ms(entry.ticks, frequency) / n,
            entry.runs as f64 / n,
            entry.ops as f64 / n
        );
    }
    tracing::info!(
        "GPU passes per frame (VICTORY_GPU_PASSES={}): {:.2} lists timed {timed:.3} ms ({:.1}% of gpu_ms {gpu_ms:.3}, frame {frame_ms:.3} ms), {:.2} runs / {:.2} draws+dispatches, idle gaps {:.3} ms in {:.2} (largest {:.3} ms), stamps capped {:.2}, pool full {:.2}; top: {top}",
        level(),
        window.lists as f64 / n,
        percent(timed, gpu_ms),
        runs as f64 / n,
        ops as f64 / n,
        ms(window.gap_ticks, frequency) / n,
        window.gaps as f64 / n,
        ms(window.max_gap, frequency),
        window.stamps_capped as f64 / n,
        window.pool_full as f64 / n,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::Interface;

    fn run(at: u32, kind: Kind, ops: u32) -> Run {
        Run {
            at,
            kind,
            shaders: [None, None],
            ops,
        }
    }

    fn sample(begin: u64, end: u64) -> Sample {
        split_runs(&[run(0, Kind::ListStart, 0)], &[begin, end])
    }

    #[test]
    fn duration_splitting_includes_list_start_and_saturates() {
        let runs = [
            run(0, Kind::ListStart, 0),
            run(1, Kind::Graphics, 3),
            run(2, Kind::Compute, 1),
        ];
        let split = split_runs(&runs, &[100, 110, 135, 150]);
        assert_eq!((split.begin, split.end), (100, 150));
        assert_eq!(
            split
                .runs
                .iter()
                .map(|(_, ticks)| *ticks)
                .collect::<Vec<_>>(),
            [10, 25, 15]
        );
        assert_eq!(split.runs.iter().map(|(run, _)| run.ops).sum::<u32>(), 4);
        assert_eq!(split_runs(&runs, &[100, 110, 105, 150]).runs[1].1, 0);
    }

    #[test]
    fn gaps_ignore_overlap_and_separate_pauses() {
        let mut agg = Agg::default();
        for (begin, end) in [
            (100, 200),
            (150, 180),
            (200, 250),
            (260, 300),
            (1300, 1400),
            (2401, 2450),
        ] {
            agg.landed(sample(begin, end), 1000);
        }
        for window in [&agg.second, &agg.total] {
            assert_eq!(window.lists, 6);
            assert_eq!(window.gap_ticks, 1010);
            assert_eq!(window.gaps, 2);
            assert_eq!(window.max_gap, 1000);
            assert_eq!(window.long_gaps, 1);
            assert_eq!(window.list_ticks, window.run_ticks());
        }
        assert_eq!(agg.last_end, Some(2450));
    }

    fn simulate(level: u32, cap: u32, kinds: &[Kind]) -> (Vec<Run>, u32) {
        let mut runs = vec![run(0, Kind::ListStart, 0)];
        let mut stamps = 0;
        let mut capped = 0;
        for &kind in kinds {
            match next_run(
                runs.last().map(Run::key),
                (kind, 0, 0),
                level,
                stamps >= cap,
            ) {
                Next::Merge => runs.last_mut().unwrap().ops += 1,
                Next::MergeOverCap => {
                    runs.last_mut().unwrap().ops += 1;
                    capped += 1;
                }
                next => {
                    let kind = if next == Next::OverCap {
                        capped += 1;
                        Kind::OverCap
                    } else {
                        kind
                    };
                    stamps += 1;
                    runs.push(run(stamps, kind, 1));
                }
            }
        }
        (runs, capped)
    }

    #[test]
    fn level_one_merges_and_level_two_splits() {
        let kinds = [Kind::Graphics, Kind::Graphics, Kind::Compute, Kind::Compute];
        let (one, _) = simulate(1, 20, &kinds);
        let (two, _) = simulate(2, 20, &kinds);
        assert_eq!(one.len(), 3);
        assert_eq!((one[1].ops, one[2].ops), (2, 2));
        assert_eq!(two.len(), 5);
        assert!(two[1..].iter().all(|r| r.ops == 1));
        assert_eq!(
            next_run(
                Some((Kind::Graphics, 1, 2)),
                (Kind::Graphics, 1, 3),
                1,
                false
            ),
            Next::Run
        );
        assert_eq!(
            next_run(Some((Kind::Graphics, 1, 2)), (Kind::Mesh, 1, 2), 1, false),
            Next::Run
        );
    }

    #[test]
    fn cap_has_one_over_cap_run_and_preserves_merged_ops() {
        for level in [1, 2] {
            let (runs, capped) = simulate(
                level,
                1,
                &[Kind::Graphics, Kind::Compute, Kind::Mesh, Kind::Compute],
            );
            assert_eq!(runs.len(), 3);
            assert_eq!(runs[2].kind, Kind::OverCap);
            assert_eq!(runs[2].ops, 3);
            assert_eq!(capped, 3);
        }
        let (runs, capped) = simulate(1, 1, &[Kind::Graphics, Kind::Graphics, Kind::Compute]);
        assert_eq!(runs[1].ops, 2);
        assert_eq!(capped, 1);
        let (runs, capped) = simulate(2, 0, &[Kind::Graphics, Kind::Compute]);
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[1].ops, 2);
        assert_eq!(capped, 2);
    }

    #[test]
    fn csv_has_exact_columns_sorted_rows_and_no_footer() {
        let mut agg = Agg::default();
        agg.landed(
            split_runs(
                &[
                    run(0, Kind::ListStart, 0),
                    run(1, Kind::Graphics, 4),
                    run(2, Kind::Compute, 2),
                ],
                &[100, 110, 140, 200],
            ),
            1000,
        );
        agg.total.frames = 2;
        let csv = csv_text(&agg.total, 1000, &HashMap::new());
        let lines: Vec<_> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "rank,stage,shader_a,shader_b,gpu_ms_per_frame,pct_of_timed,ms_per_run,runs_per_frame,ops_per_frame,w64,wide_ok,pairs_ok,rt"
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(
            lines[1],
            "1,cs,,,30.000000,60.000000,60.000000,0.500000,1.000000,0,0,0,0"
        );
        assert!(lines[2].starts_with("2,vs/ps,"));
        assert!(lines[3].starts_with("3,(list start),"));
        assert!(lines.iter().all(|line| line.split(',').count() == 13));
        assert_eq!(flag_text([None; 4], false), "????");
        assert_eq!(
            flag_text([Some(true), Some(false), None, Some(true)], true),
            "w-?r"
        );
    }

    #[test]
    fn bench_window_resets_once_and_finishes_once() {
        let mut agg = Agg::default();
        agg.frame(false, false);
        agg.landed(sample(1, 11), 1000);
        agg.second(1.0, 8.0);
        assert_eq!(agg.total.gpu_ms_sum, 8.0);
        assert!(!agg.frame(true, false));
        assert_eq!(agg.total.frames, 1);
        assert_eq!(agg.total.lists, 0);
        assert_eq!(agg.total.gpu_ms_sum, 0.0);
        agg.landed(sample(11, 31), 1000);
        agg.frame(true, false);
        agg.second(10.0, 3.0);
        assert_eq!(agg.total.gpu_ms_sum, 6.0);
        assert_eq!(agg.total.mean_gpu_ms(), 3.0);
        assert!(agg.frame(true, true));
        let finished_frames = agg.total.frames;
        assert!(!agg.frame(true, true));
        agg.landed(sample(31, 41), 1000);
        assert_eq!(agg.total.frames, finished_frames);
        assert_eq!(agg.total.lists, 1);
    }

    #[test]
    fn report_replaces_whole_files_and_summary_uses_own_frames() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passes.csv");
        write_atomic(&path, "old longer contents\nmore rows\n").unwrap();
        write_atomic(&path, CSV_HEADER).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), CSV_HEADER);
        let window = Window {
            frames: 2,
            lists: 6,
            list_ticks: 10,
            gap_ticks: 4,
            gaps: 2,
            max_gap: 3,
            long_gaps: 1,
            gpu_ms_sum: 20.0,
            gpu_frames: 2.0,
            stamps_capped: 7,
            pool_full: 8,
            ..Default::default()
        };
        let text = summary_text(&window, 1000, 2, 123);
        for expected in [
            "frames: 2\n",
            "lists/frame: 3.000000",
            "timed list ms/frame: 5.000000",
            "gap ms/frame: 2.000000",
            "gaps/frame: 1.000000",
            "largest gap ms: 3.000000",
            "long gaps: 1",
            "coverage vs gpu_ms: 50.000000%",
            "stamps capped: 7",
            "pool full: 8",
            "VICTORY_GPU_PASSES: 2",
            "VICTORY_GPU_PASSES_CAP: 123",
        ] {
            assert!(text.contains(expected), "missing {expected}: {text}");
        }
    }

    // `inplace::tests` is private, so use the same software-only helper here.
    fn warp() -> Option<ID3D12Device> {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_12_0;
        use windows::Win32::Graphics::Dxgi::*;
        // SAFETY: plain DXGI queries and creation on the verified software
        // adapter. This helper never opens a physical GPU.
        unsafe {
            let factory: IDXGIFactory4 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0)).ok()?;
            let adapter: IDXGIAdapter = factory.EnumWarpAdapter().ok()?;
            let desc = adapter.cast::<IDXGIAdapter1>().ok()?.GetDesc1().ok()?;
            if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0 {
                return None;
            }
            let mut device = None;
            D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_12_0, &mut device).ok()?;
            device
        }
    }

    #[test]
    fn warp_timestamps_resolve_and_aggregate() {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
        let _turn = crate::indirect::tests::warp_turn();
        let Some(device) = warp() else { return };
        // SAFETY: test-owned direct queue, allocator, command lists, fence
        // and event. Every submitted list completes before reset or drop.
        unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })
                .unwrap();
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)
                .unwrap();
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            let event = CreateEventW(None, false, false, None).unwrap();
            let pool = Pool::new(&device, queue.GetTimestampFrequency().unwrap()).unwrap();
            let passes = ListPasses::default();
            let stamps = AtomicU32::new(0);
            let capped = AtomicU64::new(0);
            let budget = Budget {
                level: 1,
                cap: 4096,
                stamps: &stamps,
                capped: &capped,
            };
            begin_in(&pool, &passes, &list);
            record_run(
                &pool,
                &passes,
                &list,
                (Kind::Graphics, 0, 0),
                [None, None],
                &budget,
            );
            record_run(
                &pool,
                &passes,
                &list,
                (Kind::Graphics, 0, 0),
                [None, None],
                &budget,
            );
            record_run(
                &pool,
                &passes,
                &list,
                (Kind::Compute, 0, 0),
                [None, None],
                &budget,
            );
            close_in(&pool, &passes, &list);
            close_in(&pool, &passes, &list);
            record_run(
                &pool,
                &passes,
                &list,
                (Kind::Mesh, 0, 0),
                [None, None],
                &budget,
            );
            list.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            queue.Signal(&fence, 1).unwrap();
            fence.SetEventOnCompletion(1, event).unwrap();
            assert_eq!(WaitForSingleObject(event, 30_000), WAIT_OBJECT_0);
            let values = read_stamps(&pool, &passes.0.lock().unwrap_or_else(|e| e.into_inner()));
            assert_eq!(values.len(), 4);
            assert!(values.iter().all(|&v| v != 0));
            assert!(values.windows(2).all(|v| v[0] <= v[1]));
            assert_eq!(stamps.load(Relaxed), 2);
            let mut agg = Agg::default();
            agg.landed(landed_in(&pool, &passes).unwrap(), pool.frequency);
            assert_eq!(agg.total.lists, 1);
            assert_eq!(agg.total.entries.len(), 3);
            assert_eq!(agg.total.entries[&(Kind::Graphics, 0, 0)].ops, 2);
            assert_eq!(agg.total.entries[&(Kind::Compute, 0, 0)].ops, 1);
            assert_eq!(agg.total.entries[&(Kind::ListStart, 0, 0)].ops, 0);
            assert_eq!(agg.total.list_ticks, agg.total.run_ticks());
            let csv = csv_text(&agg.total, pool.frequency, &HashMap::new());
            assert!(csv.starts_with(CSV_HEADER));
            assert_eq!(csv.lines().count(), 4);

            // Re-submit the same recording: landing does not free or clear it.
            queue.ExecuteCommandLists(&[Some(list.cast().unwrap())]);
            queue.Signal(&fence, 2).unwrap();
            fence.SetEventOnCompletion(2, event).unwrap();
            assert_eq!(WaitForSingleObject(event, 30_000), WAIT_OBJECT_0);
            agg.landed(landed_in(&pool, &passes).unwrap(), pool.frequency);
            assert_eq!(agg.total.lists, 2);
            assert_eq!(agg.total.entries[&(Kind::Graphics, 0, 0)].ops, 4);
            assert_eq!(
                pool.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
                BLOCKS as usize - 1
            );

            // A second list on the same queue, crossing the block boundary.
            let second: ID3D12GraphicsCommandList = device
                .CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)
                .unwrap();
            let more = ListPasses::default();
            begin_in(&pool, &more, &second);
            let per_op = Budget { level: 2, ..budget };
            for _ in 0..70 {
                record_run(
                    &pool,
                    &more,
                    &second,
                    (Kind::Mesh, 0, 0),
                    [None, None],
                    &per_op,
                );
            }
            close_in(&pool, &more, &second);
            second.Close().unwrap();
            queue.ExecuteCommandLists(&[Some(second.cast().unwrap())]);
            queue.Signal(&fence, 3).unwrap();
            fence.SetEventOnCompletion(3, event).unwrap();
            assert_eq!(WaitForSingleObject(event, 30_000), WAIT_OBJECT_0);
            let sample = landed_in(&pool, &more).unwrap();
            let gap = sample.begin.saturating_sub(agg.last_end.unwrap());
            let prior = (agg.total.gap_ticks, agg.total.gaps, agg.total.long_gaps);
            agg.landed(sample, pool.frequency);
            assert_eq!(agg.total.lists, 3);
            assert_eq!(agg.total.list_ticks, agg.total.run_ticks());
            assert_eq!(agg.total.entries[&(Kind::Mesh, 0, 0)].runs, 70);
            assert_eq!(
                agg.total.gap_ticks - prior.0,
                if gap <= pool.frequency { gap } else { 0 }
            );
            assert_eq!(
                agg.total.gaps - prior.1,
                u64::from(gap > 0 && gap <= pool.frequency)
            );
            assert_eq!(
                agg.total.long_gaps - prior.2,
                u64::from(gap > pool.frequency)
            );
            drop(more);
            assert_eq!(
                pool.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
                BLOCKS as usize - 1
            );
            allocator.Reset().unwrap();
            list.Reset(&allocator, None).unwrap();
            begin_in(&pool, &passes, &list);
            assert_eq!(passes.0.lock().unwrap_or_else(|e| e.into_inner()).used, 1);
            assert_eq!(
                pool.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
                BLOCKS as usize - 1
            );
            // Exhaustion at the end stamp invalidates the sample. Hold the
            // other blocks aside so no GPU work or large recording is needed.
            let held = std::mem::take(&mut *pool.free.lock().unwrap_or_else(|e| e.into_inner()));
            for _ in 0..BLOCK - 1 {
                record_run(
                    &pool,
                    &passes,
                    &list,
                    (Kind::Compute, 0, 0),
                    [None, None],
                    &per_op,
                );
            }
            close_in(&pool, &passes, &list);
            assert!(!passes.0.lock().unwrap_or_else(|e| e.into_inner()).valid);
            assert!(landed_in(&pool, &passes).is_none());
            list.Close().unwrap();
            pool.free
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(held);
            drop(passes);
            assert_eq!(
                pool.free.lock().unwrap_or_else(|e| e.into_inner()).len(),
                BLOCKS as usize
            );
            CloseHandle(event).unwrap();
        }
    }
}
