//! Release-build frame measurements. No GPU, title data, or diagnostics required.
//!
//! Times belong to presentation intervals, not GPU timestamp queries. Concurrent
//! workers can overlap; copies/textures are included in preparing, not additive.

use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const HEADER: &str = "frame,wall_time_s,frame_ms,preparing_ms,copies_ms,textures_ms,gpu_ms,copy_back_ms,gpu_wait_ms,draws,dropped_draws,pipelines_making,guard_faults,late_mismatches,side,window";

#[derive(Clone, Copy, Debug, Default)]
pub struct Frame {
    pub number: u64,
    /// UTC seconds since the Unix epoch; durations use the monotonic clock.
    pub wall_time_s: f64,
    pub frame_ms: f64,
    pub preparing_ms: f64,
    pub copies_ms: f64,
    pub textures_ms: f64,
    /// Historical stats-line "on the GPU": host submission/relay waits.
    pub gpu_ms: f64,
    pub copy_back_ms: f64,
    /// Submission-lock holder's waits, from the existing card clock.
    pub gpu_wait_ms: f64,
    pub draws: u64,
    pub dropped_draws: u64,
    /// A gauge at the presentation boundary, not a delta.
    pub pipelines_making: u64,
    /// Guarded write faults handled during this presentation interval.
    pub guard_faults: u64,
    /// Submissions sent ahead whose prepared title bytes a landing changed
    /// (`VICTORY_LATE_VERIFY`); 0 when it is off.
    pub late_mismatches: u64,
    /// A/B measured, S settling, or '-' (also 0) for a plain bench.
    pub side: u8,
    pub window: u32,
}

impl Frame {
    fn parts(self) -> [f64; 11] {
        [
            self.preparing_ms,
            self.copies_ms,
            self.textures_ms,
            self.gpu_ms,
            self.copy_back_ms,
            self.gpu_wait_ms,
            self.draws as f64,
            self.dropped_draws as f64,
            self.pipelines_making as f64,
            self.guard_faults as f64,
            self.late_mismatches as f64,
        ]
    }
}

pub struct Csv<W: Write>(W);

impl<W: Write> Csv<W> {
    pub fn new(mut writer: W) -> io::Result<Self> {
        writeln!(writer, "{HEADER}")?;
        writer.flush()?;
        Ok(Self(writer))
    }

    pub fn frame(&mut self, f: &Frame) -> io::Result<()> {
        writeln!(
            self.0,
            "{},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{:.6},{},{},{},{},{},{},{}",
            f.number,
            f.wall_time_s,
            f.frame_ms,
            f.preparing_ms,
            f.copies_ms,
            f.textures_ms,
            f.gpu_ms,
            f.copy_back_ms,
            f.gpu_wait_ms,
            f.draws,
            f.dropped_draws,
            f.pipelines_making,
            f.guard_faults,
            f.late_mismatches,
            if f.side == 0 { '-' } else { f.side as char },
            f.window
        )?;
        // The window-close path terminates the process without Rust destructors.
        // Keep each complete row even when a user closes the window early.
        self.0.flush()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub seconds: Duration,
    pub warmup: Duration,
}

impl Settings {
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        fn seconds(s: &str) -> Result<Duration, &'static str> {
            let n: f64 = s
                .trim()
                .parse()
                .map_err(|_| "expected seconds[:warmup seconds]")?;
            Duration::try_from_secs_f64(n).map_err(|_| "seconds must be finite and nonnegative")
        }
        let mut parts = value.split(':');
        let seconds = seconds(parts.next().unwrap_or_default())?;
        let warmup = parts
            .next()
            .map(seconds_or_error)
            .transpose()?
            .unwrap_or(Duration::from_secs(30));
        if seconds.is_zero() || parts.next().is_some() || seconds.checked_add(warmup).is_none() {
            return Err("duration must be positive; expected seconds[:warmup seconds]");
        }
        Ok(Self { seconds, warmup })
    }
}

fn seconds_or_error(s: &str) -> Result<Duration, &'static str> {
    let n: f64 = s.trim().parse().map_err(|_| "invalid warmup seconds")?;
    Duration::try_from_secs_f64(n).map_err(|_| "warmup must be finite and nonnegative")
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Waiting,
    Warming(Duration),
    Recording(Duration),
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Skip,
    Started,
    Record,
    RecordAndFinish,
    WorldNotReached,
}

/// CPU-only state machine; `now` and `world_at` share a monotonic origin.
pub struct Session {
    settings: Settings,
    phase: Phase,
}

impl Session {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            phase: Phase::Waiting,
        }
    }

    pub fn presented(
        &mut self,
        now: Duration,
        world_at: Option<Duration>,
        boot_ended: bool,
    ) -> Action {
        if self.phase == Phase::Waiting {
            if let Some(world) = world_at {
                self.phase = Phase::Warming(world);
            } else if boot_ended {
                self.phase = Phase::Done;
                return Action::WorldNotReached;
            }
        }
        match self.phase {
            Phase::Warming(world) if now.saturating_sub(world) >= self.settings.warmup => {
                // This boundary is the baseline: never include a partial warmup frame.
                self.phase = Phase::Recording(now);
                Action::Started
            }
            Phase::Recording(start) if now.saturating_sub(start) >= self.settings.seconds => {
                self.phase = Phase::Done;
                Action::RecordAndFinish
            }
            Phase::Recording(_) => Action::Record,
            _ => Action::Skip,
        }
    }
}

#[derive(Debug)]
pub struct Summary {
    pub frames: usize,
    pub mean_ms: f64,
    pub median_ms: f64,
    pub p90_ms: f64,
    pub p99_ms: f64,
    pub fps: f64,
    pub parts: [f64; 11],
}

/// Linear interpolation at (n - 1) * p, also used by bench-summary.py.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    let at = (sorted.len() - 1) as f64 * p;
    let low = at.floor() as usize;
    let high = at.ceil() as usize;
    sorted[low] + (sorted[high] - sorted[low]) * (at - low as f64)
}

pub fn summarize(frames: &[Frame]) -> Option<Summary> {
    if frames.is_empty() {
        return None;
    }
    let mut times: Vec<f64> = frames.iter().map(|f| f.frame_ms).collect();
    times.sort_by(f64::total_cmp);
    let n = frames.len() as f64;
    let mean_ms = times.iter().sum::<f64>() / n;
    let mut parts = [0.0; 11];
    for frame in frames {
        for (sum, value) in parts.iter_mut().zip(frame.parts()) {
            *sum += value / n;
        }
    }
    Some(Summary {
        frames: frames.len(),
        mean_ms,
        median_ms: percentile(&times, 0.5),
        p90_ms: percentile(&times, 0.9),
        p99_ms: percentile(&times, 0.99),
        fps: if mean_ms > 0.0 { 1000.0 / mean_ms } else { 0.0 },
        parts,
    })
}

#[derive(Debug)]
pub struct FlipSummary {
    pub sides: [Option<Summary>; 2],
    pub windows: [usize; 2],
    pub settling: usize,
    pub pairs: usize,
    pub difference: Option<FlipDifference>,
}

#[derive(Debug, PartialEq)]
pub struct FlipDifference {
    pub mean_ms: f64,
    pub percent: f64,
    pub median_ms: f64,
    pub ci95_ms: Option<[f64; 2]>,
    pub ci95_percent: Option<[f64; 2]>,
    pub parts: [f64; 6],
}

struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
}

/// Resample whole B-minus-neighbouring-A pairs, sharing draws for ms and percent.
fn flip_bootstrap(pairs: &[[f64; 2]]) -> Option<[[f64; 2]; 2]> {
    if pairs.len() < 2 {
        return None;
    }
    let mut rng = SplitMix64(0);
    let mut draws = [Vec::with_capacity(10000), Vec::with_capacity(10000)];
    for _ in 0..10000 {
        let mut sum = [0.0; 2];
        for _ in pairs {
            let pair = pairs[(rng.next() % pairs.len() as u64) as usize];
            for i in 0..2 {
                sum[i] += pair[i];
            }
        }
        for i in 0..2 {
            draws[i].push(sum[i] / pairs.len() as f64);
        }
    }
    Some(draws.map(|mut values| {
        values.sort_by(f64::total_cmp);
        [percentile(&values, 0.025), percentile(&values, 0.975)]
    }))
}

/// Windows have equal weight; only B windows with both measured A neighbours pair.
pub fn summarize_flip(frames: &[Frame]) -> FlipSummary {
    let sides = (*b"AB").map(|side| {
        summarize(
            &frames
                .iter()
                .copied()
                .filter(|f| f.side == side)
                .collect::<Vec<_>>(),
        )
    });
    let mut groups = std::collections::BTreeMap::<u32, Vec<Frame>>::new();
    for frame in frames.iter().filter(|f| matches!(f.side, b'A' | b'B')) {
        groups.entry(frame.window).or_default().push(*frame);
    }
    let means: std::collections::BTreeMap<_, _> = groups
        .iter()
        .map(|(&w, frames)| (w, summarize(frames).expect("measured window")))
        .collect();
    let mut windows = [0; 2];
    for &w in means.keys() {
        windows[(w % 2) as usize] += 1;
    }
    let mut pairs = Vec::new();
    let mut parts = [0.0; 6];
    for (&w, b) in means.iter().filter(|(w, _)| *w % 2 == 1) {
        let Some(a0) = means.get(&(w - 1)) else {
            continue;
        };
        let Some(a1) = w.checked_add(1).and_then(|next| means.get(&next)) else {
            continue;
        };
        let baseline = (a0.mean_ms + a1.mean_ms) / 2.0;
        let diff = b.mean_ms - baseline;
        pairs.push([diff, 100.0 * diff / baseline]);
        for (i, part) in parts.iter_mut().enumerate() {
            *part += b.parts[i] - (a0.parts[i] + a1.parts[i]) / 2.0;
        }
    }
    let difference = if pairs.is_empty() {
        None
    } else {
        let n = pairs.len() as f64;
        let ci = flip_bootstrap(&pairs);
        let mut diffs: Vec<_> = pairs.iter().map(|p| p[0]).collect();
        diffs.sort_by(f64::total_cmp);
        Some(FlipDifference {
            mean_ms: pairs.iter().map(|p| p[0]).sum::<f64>() / n,
            percent: pairs.iter().map(|p| p[1]).sum::<f64>() / n,
            median_ms: percentile(&diffs, 0.5),
            ci95_ms: ci.map(|c| c[0]),
            ci95_percent: ci.map(|c| c[1]),
            parts: parts.map(|p| p / n),
        })
    };
    FlipSummary {
        sides,
        windows,
        settling: frames.iter().filter(|f| f.side == b'S').count(),
        pairs: pairs.len(),
        difference,
    }
}

fn flip_parts(parts: &[f64]) -> String {
    [
        "preparing",
        "copies",
        "textures",
        "gpu",
        "copy_back",
        "gpu_wait",
    ]
    .iter()
    .zip(parts)
    .map(|(name, value)| format!("{name}={value:.3}"))
    .collect::<Vec<_>>()
    .join(" ")
}

fn flip_interval(ci: Option<[f64; 2]>) -> String {
    ci.map_or_else(
        || "[unavailable: need >=2 pairs]".into(),
        |[lo, hi]| format!("[95% {lo:.3}, {hi:.3}]"),
    )
}

fn print_flip_summary(s: &FlipSummary, config: &crate::flip::Settings) {
    println!(
        "flip complete: switches={} window={:.3} s settle={:.3} s/3 frames; windows A={} B={}, frames A={} B={} settling={}, pairs={}",
        crate::flip::names(config),
        config.window.as_secs_f64(),
        config.settle.as_secs_f64(),
        s.windows[0],
        s.windows[1],
        s.sides[0].as_ref().map_or(0, |s| s.frames),
        s.sides[1].as_ref().map_or(0, |s| s.frames),
        s.settling,
        s.pairs
    );
    for (side, summary) in ['A', 'B'].into_iter().zip(&s.sides) {
        if let Some(summary) = summary {
            println!(
                "flip {side}: frames={} mean={:.3} median={:.3} ms; means: {} ms",
                summary.frames,
                summary.mean_ms,
                summary.median_ms,
                flip_parts(&summary.parts)
            );
        } else {
            println!("flip {side}: frames=0; unavailable: no measured frames");
        }
    }
    if let Some(d) = &s.difference {
        println!(
            "flip B-A: mean_ms={:.3} {} ({:.2}% {}); median pair diff {:.3}; parts: {}",
            d.mean_ms,
            flip_interval(d.ci95_ms),
            d.percent,
            flip_interval(d.ci95_percent),
            d.median_ms,
            flip_parts(&d.parts)
        );
    } else {
        println!("flip B-A: unavailable: need >=2 pairs");
    }
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static RECORDER: OnceLock<Mutex<Recorder>> = OnceLock::new();
/// Frames recorded so far in this run (0 before the recording starts).
static RECORDED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `VICTORY_BENCH_SHOT=<s>[,<s>...]`: pictures of a bench run taken the given
/// seconds after its recording started (cutscenes follow time, not frames, so
/// runs at different frame rates show the same moment), saved beside the run's
/// frame log (`<log stem>-shot-<s>s.png`, through the capture code of
/// diagnostics builds). Each shot is taken once, on the first frame past its time.
static RECORDING_START: OnceLock<Instant> = OnceLock::new();
static SHOTS_TAKEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn shot_seconds() -> &'static [f64] {
    static SHOTS: OnceLock<Vec<f64>> = OnceLock::new();
    SHOTS.get_or_init(|| {
        let mut v: Vec<f64> = std::env::var_os("VICTORY_BENCH_SHOT")
            .and_then(|v| v.to_str().map(str::to_owned))
            .unwrap_or_default()
            .split(',')
            .filter_map(|s| s.trim().parse::<f64>().ok())
            .filter(|s| s.is_finite() && *s >= 0.0)
            .take(32)
            .collect();
        v.sort_by(f64::total_cmp);
        v
    })
}

/// The seconds of the shot due now, if one is: claims it, so it is taken once.
pub fn shot_due() -> Option<f64> {
    if !enabled() {
        return None;
    }
    let start = RECORDING_START.get()?;
    let elapsed = start.elapsed().as_secs_f64();
    let taken = SHOTS_TAKEN.load(Ordering::Relaxed) as usize;
    let next = *shot_seconds().get(taken)?;
    (elapsed >= next
        && SHOTS_TAKEN.compare_exchange(taken as u64, taken as u64 + 1, Ordering::Relaxed, Ordering::Relaxed).is_ok())
    .then_some(next)
}

/// Where the bench shot goes: the frame log's folder and stem.
pub fn shot_path(seconds: f64) -> Option<std::path::PathBuf> {
    let log = std::path::PathBuf::from(std::env::var_os("VICTORY_FRAMES_FILE")?);
    let stem = log.file_stem()?.to_string_lossy().into_owned();
    Some(log.with_file_name(format!("{stem}-shot-{seconds}s.png")))
}

struct Recorder {
    csv: Csv<BufWriter<std::fs::File>>,
    session: Option<Session>,
    start: Instant,
    frames: Vec<Frame>,
    finished: bool,
    end_title: fn(&'static str),
    flip: Option<(Instant, crate::flip::Controller)>,
}

/// Called before the title starts. Exclusive creation protects earlier results.
pub fn initialize(end_title: fn(&'static str)) -> io::Result<()> {
    let settings = std::env::var("VICTORY_BENCH").ok()
        .map(|s| Settings::parse(&s).map_err(io::Error::other))
        .transpose()?;
    let path = std::env::var_os("VICTORY_FRAMES_FILE");
    if settings.is_some() {
        crate::flip::configure();
    } else if std::env::var_os("VICTORY_FLIP").is_some() {
        println!("flip: VICTORY_FLIP needs VICTORY_BENCH; ignored");
        tracing::warn!("flip: VICTORY_FLIP needs VICTORY_BENCH; ignored");
    }
    if settings.is_some() && (!crate::fastboot::enabled() || path.is_none()) {
        return Err(io::Error::other(
            "VICTORY_BENCH needs VICTORY_FAST_BOOT=1 and VICTORY_FRAMES_FILE",
        ));
    }
    let Some(path) = path else { return Ok(()) };
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(Path::new(&path))?;
    let recorder = Recorder {
        csv: Csv::new(BufWriter::new(file))?,
        session: settings.map(Session::new),
        start: Instant::now(),
        frames: Vec::new(),
        finished: false,
        end_title,
        flip: None,
    };
    RECORDER
        .set(Mutex::new(recorder))
        .map_err(|_| io::Error::other("frame recorder already initialized"))?;
    ENABLED.store(true, Ordering::Relaxed);
    Ok(())
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// Whether the frame recorder has begun recording.
pub fn recording() -> bool {
    RECORDING_START.get().is_some()
}

/// Whether the frame recorder has finished its window.
pub fn finished() -> bool {
    RECORDER.get().is_some_and(|r| r.lock().unwrap_or_else(|e| e.into_inner()).finished)
}

/// Only called when enabled, once per successful host presentation.
pub fn presented(mut frame: Frame, now: Instant) {
    let Some(recorder) = RECORDER.get() else {
        return;
    };
    let mut recorder = recorder.lock().unwrap_or_else(|e| e.into_inner());
    if recorder.finished {
        return;
    }
    frame.wall_time_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let elapsed = now.saturating_duration_since(recorder.start);
    let world =
        crate::fastboot::world_reached().map(|t| t.saturating_duration_since(recorder.start));
    let action = recorder.session.as_mut().map_or(Action::Record, |s| {
        s.presented(elapsed, world, !crate::fastboot::active())
    });
    if action == Action::Started {
        recorder.flip = crate::flip::start().map(|controller| (now, controller));
        tracing::info!("bench: recording started after world warmup");
    }
    let mut end = None;
    if matches!(action, Action::Record | Action::RecordAndFinish) {
        frame.side = b'-';
        frame.window = 0;
        if let Some((start, controller)) = recorder.flip.as_mut() {
            let row = crate::flip::frame(controller, *start, now);
            frame.side = row.side;
            frame.window = row.window;
        }
        RECORDED.fetch_add(1, Ordering::Relaxed);
        let _ = RECORDING_START.set(now);
        if let Err(error) = recorder.csv.frame(&frame) {
            tracing::error!(%error, "bench: frame CSV write failed; results incomplete");
            recorder.finished = true;
            crate::flip::request(crate::flip::Side::Env);
            if recorder.session.is_some() {
                end = Some("benchmark write failed");
            }
        } else if recorder.session.is_some() {
            recorder.frames.push(frame);
        }
    }
    if action == Action::RecordAndFinish && !recorder.finished {
        if let Some(s) = summarize(&recorder.frames) {
            let [
                preparing,
                copies,
                textures,
                gpu,
                back,
                wait,
                draws,
                dropped,
                making,
                faults,
                late_mismatches,
            ] = s.parts;
            // Results must survive VICTORY_LOG=warn/off as well.
            println!(
                "bench complete: frames={} mean={:.6} median={:.6} p90={:.6} p99={:.6} ms fps={:.6}; means: preparing={preparing:.6} copies={copies:.6} textures={textures:.6} gpu={gpu:.6} copy_back={back:.6} gpu_wait={wait:.6} ms draws={draws:.3} dropped={dropped:.3} pipelines_making={making:.3} guard_faults={faults:.3} late_mismatches={late_mismatches:.3}",
                s.frames, s.mean_ms, s.median_ms, s.p90_ms, s.p99_ms, s.fps
            );
        }
        if recorder.flip.is_some() {
            if let Some(config) = crate::flip::config() {
                print_flip_summary(&summarize_flip(&recorder.frames), config);
            }
            crate::flip::request(crate::flip::Side::Env);
        }
        recorder.finished = true;
        end = Some("benchmark complete");
    } else if action == Action::WorldNotReached {
        tracing::error!("bench: fastboot ended without detecting the world; no benchmark recorded");
        recorder.finished = true;
        end = Some("benchmark world not reached");
    }
    let end_title = recorder.end_title;
    drop(recorder);
    if let Some(reason) = end {
        end_title(reason);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_appends_flip_side_and_window() {
        let mut bytes = Vec::new();
        Csv::new(&mut bytes)
            .unwrap()
            .frame(&Frame {
                side: b'B',
                window: 7,
                ..Frame::default()
            })
            .unwrap();
        assert!(String::from_utf8(bytes).unwrap().ends_with(",B,7\n"));
    }

    fn flip_frames() -> Vec<Frame> {
        [
            (0, b'A', 8.0),
            (0, b'A', 12.0),
            (1, b'B', 8.0),
            (2, b'A', 14.0),
            (3, b'B', 16.0),
            (4, b'A', 22.0),
            (5, b'S', 1000.0),
            (6, b'A', 40.0),
            (7, b'B', 50.0),
        ]
        .into_iter()
        .map(|(window, side, frame_ms)| Frame {
            window,
            side,
            frame_ms,
            preparing_ms: frame_ms / 2.0,
            copies_ms: frame_ms,
            ..Frame::default()
        })
        .collect()
    }

    #[test]
    fn flip_summary_pairs_neighbours_skips_empty_windows_and_excludes_settling() {
        let s = summarize_flip(&flip_frames());
        assert_eq!(s.windows, [4, 3]);
        assert_eq!(s.settling, 1);
        assert_eq!(s.pairs, 2);
        let a = s.sides[0].as_ref().unwrap();
        assert_eq!(a.frames, 5);
        assert_eq!(a.mean_ms, 19.2);
        assert_eq!(a.median_ms, 14.0);
        assert_eq!(s.sides[1].as_ref().unwrap().frames, 3);
        let d = s.difference.unwrap();
        assert_eq!(d.mean_ms, -3.0);
        assert_eq!(d.median_ms, -3.0);
        assert!((d.percent + 200.0 / 9.0).abs() < 1e-10);
        assert_eq!(d.parts, [-1.5, -3.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(d.ci95_ms, Some([-4.0, -2.0]));
    }

    #[test]
    fn flip_bootstrap_is_deterministic_and_needs_two_pairs() {
        let a = summarize_flip(&flip_frames()).difference.unwrap();
        let b = summarize_flip(&flip_frames()).difference.unwrap();
        assert_eq!(a, b);
        for (estimate, ci) in [(a.mean_ms, a.ci95_ms), (a.percent, a.ci95_percent)] {
            let [low, high] = ci.unwrap();
            assert!(low <= estimate && estimate <= high);
        }
        let one = summarize_flip(&flip_frames()[..4]);
        assert_eq!(one.pairs, 1);
        let d = one.difference.unwrap();
        assert_eq!(d.mean_ms, -4.0);
        assert_eq!(d.ci95_ms, None);
        assert!(flip_interval(d.ci95_ms).contains("unavailable: need >=2 pairs"));
        assert!(summarize_flip(&[]).difference.is_none());
    }

    #[test]
    fn csv_has_stable_columns_and_flushes_each_row() {
        let mut bytes = Vec::new();
        let mut csv = Csv::new(&mut bytes).unwrap();
        csv.frame(&Frame {
            number: 42,
            wall_time_s: 1700000000.25,
            frame_ms: 16.5,
            draws: 12,
            dropped_draws: 2,
            pipelines_making: 3,
            guard_faults: 17,
            late_mismatches: 5,
            ..Frame::default()
        })
        .unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], HEADER);
        assert_eq!(
            lines[1],
            "42,1700000000.250000,16.500000,0.000000,0.000000,0.000000,0.000000,0.000000,0.000000,12,2,3,17,5,-,0"
        );
    }

    #[test]
    fn csv_reports_write_and_flush_errors() {
        struct Broken(bool);
        impl Write for Broken {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 {
                    Ok(bytes.len())
                } else {
                    Err(io::Error::other("full"))
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("flush"))
            }
        }
        for writes_work in [false, true] {
            assert!(Csv::new(Broken(writes_work)).is_err());
            assert!(Csv(Broken(writes_work)).frame(&Frame::default()).is_err());
        }
    }

    #[test]
    fn parses_and_rejects_invalid_durations() {
        assert_eq!(
            Settings::parse("2.5:0").unwrap().seconds,
            Duration::from_millis(2500)
        );
        assert_eq!(
            Settings::parse("10").unwrap().warmup,
            Duration::from_secs(30)
        );
        for s in [
            "", "0", "-1", "NaN", "inf", "1:-2", "1:NaN", "1:", "1:2:3", "1e100",
        ] {
            assert!(Settings::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn waits_for_world_then_full_warmup_and_records_terminal_frame_once() {
        let mut s = Session::new(Settings::parse("2:3").unwrap());
        let t = Duration::from_secs;
        assert_eq!(s.presented(t(50), None, false), Action::Skip);
        assert_eq!(s.presented(t(51), Some(t(51)), false), Action::Skip);
        assert_eq!(s.presented(t(53), Some(t(51)), true), Action::Skip);
        assert_eq!(s.presented(t(54), Some(t(51)), true), Action::Started);
        assert_eq!(s.presented(t(55), Some(t(51)), true), Action::Record);
        assert_eq!(
            s.presented(t(57), Some(t(51)), true),
            Action::RecordAndFinish
        );
        assert_eq!(s.presented(t(58), Some(t(51)), true), Action::Skip);
    }

    #[test]
    fn zero_warmup_still_excludes_first_boundary_and_fallback_is_not_world() {
        let mut s = Session::new(Settings::parse("1:0").unwrap());
        assert_eq!(
            s.presented(Duration::ZERO, Some(Duration::ZERO), true),
            Action::Started
        );
        assert_eq!(
            s.presented(Duration::from_secs(1), Some(Duration::ZERO), true),
            Action::RecordAndFinish
        );
        let mut s = Session::new(Settings::parse("1:0").unwrap());
        assert_eq!(
            s.presented(Duration::ZERO, None, true),
            Action::WorldNotReached
        );
        assert_eq!(
            s.presented(Duration::from_secs(1), None, true),
            Action::Skip
        );
    }

    #[test]
    fn summary_uses_elapsed_fps_interpolated_quantiles_and_all_parts() {
        assert!(summarize(&[]).is_none());
        let frames: Vec<_> = [10.0, 20.0, 30.0, 40.0]
            .into_iter()
            .map(|ms| Frame {
                frame_ms: ms,
                preparing_ms: ms / 2.0,
                draws: 8,
                guard_faults: 7,
                late_mismatches: 3,
                ..Frame::default()
            })
            .collect();
        let s = summarize(&frames).unwrap();
        assert_eq!(s.frames, 4);
        assert_eq!(s.mean_ms, 25.0);
        assert_eq!(s.median_ms, 25.0);
        assert_eq!(s.p90_ms, 37.0);
        assert!((s.p99_ms - 39.7).abs() < 1e-10);
        assert_eq!(s.fps, 40.0);
        assert_eq!(s.parts[0], 12.5);
        assert_eq!(s.parts[6], 8.0);
        assert_eq!(s.parts[9], 7.0);
        assert_eq!(s.parts[10], 3.0);
        assert_eq!(summarize(&frames[..1]).unwrap().p99_ms, 10.0);
    }
}
