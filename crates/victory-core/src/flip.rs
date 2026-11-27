//! Switches alternated during one benchmark recording.
//!
//! To make another switch flippable, add one line to `flippable!` below. At its read site
//! keep the OnceLock env read, but return `victory_core::flip::NAME.on(env_value)`;
//! never cache the final value. HOST_QUERIES is sampled for each new resolve;
//! begin/end recording and already deferred answers do not change across a flip.
//! NOTHING_NEW_FAST reads its override at each check; invalidation runs on
//! both sides, so there is no cache to drain when it changes.
//! If switching needs work (draining a thread or
//! dropping a cache), add it to `victory-gpu/src/flip.rs` `at_submission`, which
//! runs under the submission lock with no flights in the air.

use std::sync::atomic::{AtomicU8, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Side {
    Env,
    A,
    B,
}

impl Side {
    fn from_byte(value: u8) -> Self {
        match value {
            1 => Self::A,
            2 => Self::B,
            _ => Self::Env,
        }
    }
}

#[derive(Debug)]
pub struct Flip {
    name: &'static str,
    side: AtomicU8,
}

impl Flip {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            side: AtomicU8::new(0),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The switch's own cached env value, unless VICTORY_FLIP overrides it.
    /// One relaxed load; the caller must not cache the returned value.
    #[inline]
    pub fn on(&self, env: bool) -> bool {
        match self.side.load(Relaxed) {
            1 => false,
            2 => true,
            _ => env,
        }
    }

    pub fn side(&self) -> Side {
        Side::from_byte(self.side.load(Relaxed))
    }

    /// Sets the override (the controller at a flip; tests).
    pub fn set(&self, side: Side) {
        self.side.store(side as u8, Relaxed);
    }
}

type Check = fn() -> Result<(), String>;
macro_rules! flippable {
    ($($id:ident = $name:literal, $check:ident;)*) => {
        $(pub static $id: Flip = Flip::new($name);)*
        static FLIPPABLE: &[(&Flip, Check)] = &[$((&$id, $check)),*];
    };
}

// CARD_STEPS changes only with every flight landed: no copy done on the card
// is in the air and line.landing is empty. A list recorded under the other
// side only makes a fill/copy that plan() refuses (the old wait path), or a
// CPU fill into a shared buffer, as with a refused stage-2 submission.
flippable! {
    // Marks on already-open lists are consumed on either side of a flip.
    FRESH_OPEN = "VICTORY_FRESH_OPEN", none;
    // Only empty storage is kept; modes and certificates are resampled.
    BATCH_REUSE = "VICTORY_BATCH_REUSE", none;
    // Notifications only; all jobs and completion counters stay shared.
    WAKE_NEEDED = "VICTORY_WAKE_NEEDED", none;
    // Per-submission timing; waits supersede early tickets.
    HEAP_SYNC_FIRST = "VICTORY_HEAP_SYNC_FIRST", none;
    // Shared round floor is raised after either side changes.
    HEAP_SYNC_AT_SUBMIT = "VICTORY_HEAP_SYNC_AT_SUBMIT", none;
    // Refreshes finish all compare jobs before returning; no retained state.
    REFRESH_COMPARE = "VICTORY_REFRESH_COMPARE", none;
    WIDE_COMPARE = "VICTORY_WIDE_COMPARE", none;
    // Pending unmap observations are discarded at either drained boundary.
    TEXTURE_UNMAP_EVICT = "VICTORY_TEXTURE_UNMAP_EVICT", none;
    // Only idle/unreferenced caches are released; future uses recreate them.
    IDLE_MEMORY_PRESSURE = "VICTORY_IDLE_MEMORY_PRESSURE", none;
    // The next once-per-second pool sample chooses the spare limit.
    POOL_HEADROOM_SPARES = "VICTORY_POOL_HEADROOM_SPARES", none;
    // Retry scheduling only; a flip leaves already chosen deadlines intact.
    TEXTURE_RETRY_DEADLINES = "VICTORY_TEXTURE_RETRY_DEADLINES", none;
    // Copy commands capture the mapped locations; existing tiled copies have base 0.
    TEXTURE_COPY_LEVELS = "VICTORY_TEXTURE_COPY_LEVELS", none;
    // Draw classification only; uploads retain their captured modes.
    BAKE_DETECT_WIDE = "VICTORY_BAKE_DETECT_WIDE", none;
    // Each new upload captures its mode and key; queued flips keep that capture.
    TEXTURE_FLIP_RECORD = "VICTORY_TEXTURE_FLIP_RECORD", none;
    // Sampled at job start; existing finished/failed pipelines stay finished.
    PIPELINE_PANIC_FINISH = "VICTORY_PIPELINE_PANIC_FINISH", none;
    // Submission lock + landed flights: no old range index survives the flip.
    TEXTURE_READBACK_PENDING = "VICTORY_TEXTURE_READBACK_PENDING", none;
    // Heap identities are always recorded; only stale releases are gated.
    DESCRIPTOR_HEAP_ID = "VICTORY_DESCRIPTOR_HEAP_ID", none;
    PORT_JOURNAL = "VICTORY_PORT_JOURNAL", none;
    // Shared state and GUARDS synchronize old and new holders across a flip.
    PORT_GUARD = "VICTORY_PORT_GUARD", none;
    // Helpers join before the submission proceeds; independent of PORT_GUARD.
    PORT_GUARD_PLAN = "VICTORY_PORT_GUARD_PLAN", none;
    GUARD_TX = "VICTORY_GUARD_TX", none;
    GUARDS_RWLOCK = "VICTORY_GUARDS_RWLOCK", none;
    WATCH_REFUSED_MEMO = "VICTORY_WATCH_REFUSED_MEMO", none;
    WATCH_RESERVATION = "VICTORY_WATCH_RESERVATION", none;
    ASK_HALVING = "VICTORY_ASK_HALVING", none;
    REFRESH_RANGES = "VICTORY_REFRESH_RANGES", none;
    NOTHING_NEW_FAST = "VICTORY_NOTHING_NEW_FAST", none;
    JOIN_PARTS = "VICTORY_JOIN_PARTS", join_parts_check;
    UPLOAD_AHEAD = "VICTORY_UPLOAD_AHEAD", none;
    CARD_STEPS = "VICTORY_CARD_STEPS", card_steps_check;
    LAND_ECHO = "VICTORY_LAND_ECHO", none;
    UNDER_WIDE = "VICTORY_UNDER_WIDE", none;
    // Sampled once per submission; every under batch finishes before it proceeds.
    UNDER_BATCH = "VICTORY_UNDER_BATCH", none;
    POOLED_STAGING = "VICTORY_POOLED_STAGING", none;
    DRAW_FAST = "VICTORY_DRAW_FAST", none;
    STAGES_SPLIT = "VICTORY_STAGES_SPLIT", stages_split_check;
    STAGES_PIN = "VICTORY_STAGES_PIN", none;
    HEAP_TEX_LEAN = "VICTORY_HEAP_TEX_LEAN", none;
    HEAP_SYNC_CUT = "VICTORY_HEAP_SYNC_CUT", none;
    RELEASE_LATER = "VICTORY_RELEASE_LATER", none;
    // Only already-landed/eligible work is sent; queued ownership survives a flip.
    REAPER = "VICTORY_REAPER", none;
    // Both paths share tickets and invalidations; no ticket mode is cached.
    TEXBACK_FREE = "VICTORY_TEXBACK_FREE", none;
    // Sampled per indirect execution; ordering closes both clamp caches.
    PORT_CONSTANTS_ORDER = "VICTORY_PORT_CONSTANTS_ORDER", none;
    // Submission-scoped rewrites are restored; no pointer survives a flip.
    FILL_FORWARD = "VICTORY_FILL_FORWARD", fill_forward_check;
    UPLOAD_PIPE = "VICTORY_UPLOAD_PIPE", none;
    // Set at every bind of a trace program: nothing to drain.
    RT_HIT_FALLBACK = "VICTORY_RT_HIT_FALLBACK", none;
    // Sampled per dispatch before recording: an omitted dispatch retains no work.
    RAY_ONLY_SKIP = "VICTORY_RAY_ONLY_SKIP", none;
    // Read each time a pool's thread asks for a turn: nothing to drain.
    POOL_FIT = "VICTORY_POOL_FIT", none;
    // Read at each snapshot and by the speculator's thread: what it read
    // ahead is adopted only under its certificate, so nothing to drain.
    PREPARE_AHEAD = "VICTORY_PREPARE_AHEAD", none;
    // Read at every wide() call and every help: nothing to drain.
    WIDE_OWN = "VICTORY_WIDE_OWN", none;
    // Read under the submission lock, where flips are applied with every flight landed.
    CARD_STEPS_SELF = "VICTORY_CARD_STEPS_SELF", none;
    // Read once per submission, as UPLOAD_PIPE: the pipe is drained at its end.
    PIPE_WAIT_OVERLAP = "VICTORY_PIPE_WAIT_OVERLAP", none;
    // Read at each texture refresh; kept ranges are forgotten by remaps either way.
    TEXTURE_COMMITTED_CACHE = "VICTORY_TEXTURE_COMMITTED_CACHE", none;
    // Read once per submission, under the submission lock.
    HEAP_SYNC_AHEAD = "VICTORY_HEAP_SYNC_AHEAD", none;
    // Sampled per preparation group; the emitter drains before flip's settle.
    EMIT_WORKER = "VICTORY_EMIT_WORKER", none;
    // Read at each rest check (watch::rest): the long rest instead of VICTORY_GUARD_REST.
    GUARD_REST_LONG = "VICTORY_GUARD_REST_LONG", none;
    // Read at each shadow::wide_each: its work on the calling thread alone, no helpers.
    WIDE_SOLO = "VICTORY_WIDE_SOLO", none;
    // Begin/end always record; each new resolve captures its answer source.
    HOST_QUERIES = "VICTORY_HOST_QUERIES", none;
    // Seed touched card copies after applying B at the drained boundary.
    CARD_DIRTY_QUEUE = "VICTORY_CARD_DIRTY_QUEUE", none;
    // Sampled at Batch construction; no persistent coverage crosses submissions.
    REFRESH_LOCAL_INVALIDATE = "VICTORY_REFRESH_LOCAL_INVALIDATE", none;
}

fn none() -> Result<(), String> {
    Ok(())
}

fn fill_forward_value(placed_order: Option<&str>) -> Result<(), String> {
    if placed_order.is_some_and(|v| v != "0") {
        Ok(())
    } else {
        Err("needs VICTORY_PLACED_ORDER=1 so fills ahead of a placed copy keep their order".into())
    }
}

fn fill_forward_check() -> Result<(), String> {
    fill_forward_value(std::env::var("VICTORY_PLACED_ORDER").ok().as_deref())
}

fn join_parts_value(refresh_ahead: Option<&str>) -> Result<(), String> {
    if refresh_ahead == Some("0") {
        Err("joining needs refreshes ahead of writes (VICTORY_REFRESH_AHEAD not 0): side B could not join".into())
    } else {
        Ok(())
    }
}

fn join_parts_check() -> Result<(), String> {
    join_parts_value(
        std::env::var_os("VICTORY_REFRESH_AHEAD")
            .as_deref()
            .and_then(|v| v.to_str()),
    )
}

fn card_steps_value(mode: Option<&str>) -> Result<(), String> {
    if matches!(mode, Some("1" | "2")) {
        Ok(())
    } else {
        Err("needs VICTORY_CARD_STEPS=1 or 2 set: side B uses that value, side A is 0".into())
    }
}

fn card_steps_check() -> Result<(), String> {
    card_steps_value(std::env::var("VICTORY_CARD_STEPS").ok().as_deref())
}

/// `VICTORY_STAGES_SPLIT` holds a submission's send until the flights before
/// it have landed: it needs flights, i.e. late wait (victory-gpu's
/// `host::late`: `VICTORY_LATE_WAIT` 1-3, or unset with the relay on, which it
/// is unless `VICTORY_RELAY` says otherwise; never with `VICTORY_GPU_TIMING`).
fn stages_split_value(late_wait: Option<&str>, relay: Option<&str>, timing: bool) -> Result<(), String> {
    let relay_on = relay.is_none_or(|v| v == "1" || v == "2");
    let late = !timing && (matches!(late_wait, Some("1" | "2" | "3")) || (late_wait.is_none() && relay_on));
    if late {
        Ok(())
    } else {
        Err("needs flights in the air (VICTORY_LATE_WAIT 1-3, or the relay on; not with VICTORY_GPU_TIMING): side B would hold nothing".into())
    }
}

fn stages_split_check() -> Result<(), String> {
    stages_split_value(
        std::env::var("VICTORY_LATE_WAIT").ok().as_deref(),
        std::env::var("VICTORY_RELAY").ok().as_deref(),
        std::env::var_os("VICTORY_GPU_TIMING").is_some(),
    )
}

fn rejected(name: &str) -> &'static str {
    match name {
        "VICTORY_BAKE_BY_NAME" => {
            "startup-only: bake classification for upload budgets and named-slot scans is cached for the run"
        }
        "VICTORY_CHANGE_COMPACT" => {
            "startup-only: the change-list retention policy and capacity are cached for the run"
        }
        "VICTORY_PIPELINE_STACK_MB" => {
            "startup-only: pipeline worker stacks are fixed when their threads are created"
        }
        "VICTORY_LEAVE_OUT" => {
            "startup-only: named/hash exclusions are cached in pipelines before translation and loading; recorded lists may retain those decisions"
        }
        "VICTORY_LAZY_COPYBACK" => {
            "startup-only: demand-fault protections and deferred baselines can outlive submissions; requires a global drain before switching"
        }
        "VICTORY_BAKE_FLUSH" => {
            "startup-only: tracks open-list descriptor flips from creation and changes upload completion ordering"
        }
        "VICTORY_PLACED_VIEW_KEYS" | "VICTORY_OWNERLESS_VIEWS" => {
            "startup-only: descriptor shape IDs and the key representation live for the run"
        }
        "VICTORY_LATE_WAIT"
        | "VICTORY_LATE_FRAMES"
        | "VICTORY_RELAY"
        | "VICTORY_RELAY_OWNED"
        | "VICTORY_RELAY_COPY" => {
            "flights in the air and the relay thread are set up once; switching them mid-run is not safe"
        }
        "VICTORY_STAGES"
        | "VICTORY_STAGES_DEPTH"
        | "VICTORY_STAGES_RESOLVE"
        | "VICTORY_STAGES_FRAMES" => {
            "the stage threads take title queue calls in order and are started once; switching mid-run would let calls pass queued work"
        }
        "VICTORY_THIN" | "VICTORY_THIN_THREADS" => {
            "list calls are written down and translated by threads set up once; a list would be recorded half one way, half the other"
        }
        "VICTORY_DLSS" | "VICTORY_DLSS_MODE" | "VICTORY_DLSS_PRESET"
        | "VICTORY_DLSS_JITTER" | "VICTORY_DLSS_MV" | "VICTORY_DLSS_REACTIVE"
        | "VICTORY_STREAMLINE_DIR" | "VICTORY_STREAMLINE_LOG" | "VICTORY_STREAMLINE_PRESENT"
        | "VICTORY_FSR_PATH" | "VICTORY_NATIVE_1440P" | "VICTORY_RENDER_1080P" => {
            "startup-only: DLSS options, imports, image patches and optional present bookkeeping are fixed before title execution"
        }
        "VICTORY_ASYNC_SUBMIT" => {
            "the thread that prepares submissions is left at a present, which itself needs submissions: it cannot change under the submission lock"
        }
        "VICTORY_INPLACE" | "VICTORY_INPLACE_VIEWS" => {
            "title memory opened in place is mapped once at startup"
        }
        "VICTORY_STRETCH" => {
            "a window put in place stays so until its memory changes, and copies stay copies: switching mid-run changes only windows made after it"
        }
        "VICTORY_WATCH_UNWATCHED" => {
            "MEM_WRITE_WATCH is fixed when reserving memory; existing allocations cannot switch in-run"
        }
        "VICTORY_PRESENT_PACE" => {
            "changes the swap chain's flags and the present thread at creation"
        }
        "VICTORY_OPT" | "VICTORY_FAST_HASH" => {
            "changes shader translation and the pipeline cache key"
        }
        _ if ["VICTORY_WAVE", "VICTORY_DXIL", "VICTORY_SHADER"]
            .iter()
            .any(|p| name.starts_with(p)) =>
        {
            "changes shader translation and the pipeline cache key"
        }
        _ => "not registered as flippable (see victory_core::flip)",
    }
}

#[derive(Debug)]
pub struct Settings {
    pub flips: Vec<&'static Flip>,
    pub window: Duration,
    pub settle: Duration,
}

pub type Rejections = Vec<(String, String)>;

/// Parses names and durations without changing any switch. Only prerequisite
/// checks consult the environment; the parser itself takes an injected check.
pub fn parse(spec: &str) -> Result<(Settings, Rejections), String> {
    parse_checked(spec, |_, check| check())
}

fn parse_checked(
    spec: &str,
    check: impl Fn(&Flip, Check) -> Result<(), String>,
) -> Result<(Settings, Rejections), String> {
    let mut fields = spec.split(':');
    let names = fields.next().unwrap_or_default();
    let seconds = |s: &str| -> Result<Duration, String> {
        let value = s
            .trim()
            .parse::<f64>()
            .map_err(|_| "invalid flip seconds")?;
        Duration::try_from_secs_f64(value)
            .map_err(|_| "flip seconds must be finite and nonnegative".into())
    };
    let window = fields
        .next()
        .map(seconds)
        .transpose()?
        .unwrap_or(Duration::from_secs(3));
    let settle = fields
        .next()
        .map(seconds)
        .transpose()?
        .unwrap_or(Duration::from_millis(500));
    if fields.next().is_some() || window < Duration::from_millis(500) || settle >= window {
        return Err(
            "expected names[:window[:settle]]; window must be >=0.5 s and 0 <= settle < window"
                .into(),
        );
    }
    let mut seen = std::collections::HashSet::new();
    let mut flips = Vec::new();
    let mut rejects = Vec::new();
    for name in names.split(',') {
        let name = name.trim().to_ascii_uppercase();
        if name.is_empty() {
            return Err("flip needs a nonempty switch name list".into());
        }
        let name = if name.starts_with("VICTORY_") {
            name
        } else {
            format!("VICTORY_{name}")
        };
        if !seen.insert(name.clone()) {
            continue;
        }
        if let Some(&(flip, prerequisite)) = FLIPPABLE.iter().find(|(f, _)| f.name() == name) {
            match check(flip, prerequisite) {
                Ok(()) => flips.push(flip),
                Err(reason) => rejects.push((name, reason)),
            }
        } else {
            let reason = rejected(&name).to_owned();
            rejects.push((name, reason));
        }
    }
    Ok((
        Settings {
            flips,
            window,
            settle,
        },
        rejects,
    ))
}

pub const SETTLE_FRAMES: u8 = 3;

/// CPU-only controller. Times are relative to the recording boundary.
pub struct Controller {
    window: Duration,
    settle: Duration,
    applied: Option<(Side, Duration)>,
    frames_after_apply: u8,
}

#[derive(Debug, PartialEq)]
pub struct Row {
    pub side: u8,
    pub window: u32,
    pub requested: Side,
}

impl Controller {
    pub fn new(window: Duration, settle: Duration) -> Self {
        Self {
            window,
            settle,
            applied: None,
            frames_after_apply: 0,
        }
    }

    pub fn frame(&mut self, now: Duration, applied: Option<(Side, Duration)>) -> Row {
        let window = (now.as_nanos() / self.window.as_nanos()).min(u32::MAX as u128) as u32;
        let requested = if window.is_multiple_of(2) {
            Side::A
        } else {
            Side::B
        };
        if applied != self.applied {
            self.applied = applied;
            self.frames_after_apply = 0;
        }
        let mut side = b'S';
        if let Some((current, at)) = applied {
            if now > at {
                self.frames_after_apply = self.frames_after_apply.saturating_add(1);
            }
            if current == requested
                && now >= at
                && now - at >= self.settle
                && self.frames_after_apply > SETTLE_FRAMES
            {
                side = if requested == Side::A { b'A' } else { b'B' };
            }
        }
        Row {
            side,
            window,
            requested,
        }
    }
}

type Config = Settings;
static CONFIG: OnceLock<Config> = OnceLock::new();
static REQUESTED: AtomicU8 = AtomicU8::new(0);
static APPLIED: AtomicU8 = AtomicU8::new(0);
static APPLIED_AT: Mutex<Option<Instant>> = Mutex::new(None);

fn warning(message: &str) {
    println!("{message}");
    tracing::warn!("{message}");
}

pub fn configure() -> bool {
    let Some(spec) = std::env::var("VICTORY_FLIP").ok() else {
        return false;
    };
    let settings = match parse(&spec) {
        Ok((settings, rejects)) => {
            for (name, reason) in rejects {
                warning(&format!("flip: {name} rejected: {reason}"));
            }
            Some(settings)
        }
        Err(reason) => {
            warning(&format!("flip: VICTORY_FLIP rejected: {reason}"));
            None
        }
    };
    let Some(settings) = settings.filter(|s| !s.flips.is_empty()) else {
        warning("flip: no flippable switch accepted; running a plain bench");
        return false;
    };
    let message = format!(
        "flip: {} alternate off (A) / on (B) every {:.3} s during recording; {:.3} s / 3 frames after each flip excluded",
        names(&settings),
        settings.window.as_secs_f64(),
        settings.settle.as_secs_f64()
    );
    let _ = CONFIG.set(settings);
    println!("{message}");
    tracing::info!("{message}");
    true
}

pub(crate) fn names(settings: &Settings) -> String {
    settings
        .flips
        .iter()
        .map(|f| f.name())
        .collect::<Vec<_>>()
        .join(",")
}

pub(crate) fn config() -> Option<&'static Settings> {
    CONFIG.get()
}

pub(crate) fn start() -> Option<Controller> {
    let config = CONFIG.get()?;
    request(Side::A);
    Some(Controller::new(config.window, config.settle))
}

pub(crate) fn frame(controller: &mut Controller, start: Instant, now: Instant) -> Row {
    // Take the side and timestamp together, including when apply races a present.
    let at = APPLIED_AT.lock().unwrap_or_else(|e| e.into_inner());
    let applied = at.map(|t| {
        (
            Side::from_byte(APPLIED.load(Relaxed)),
            t.saturating_duration_since(start),
        )
    });
    let row = controller.frame(now.saturating_duration_since(start), applied);
    if REQUESTED.load(Relaxed) != row.requested as u8 {
        request(row.requested);
    }
    row
}

#[derive(Clone, Copy, Debug)]
pub struct Change {
    pub from: Side,
    pub to: Side,
}

impl Change {
    pub fn involves(&self, flip: &Flip) -> bool {
        CONFIG
            .get()
            .is_some_and(|c| c.flips.iter().any(|f| std::ptr::eq(*f, flip)))
    }
}

#[inline]
pub fn pending() -> Option<Change> {
    let requested = REQUESTED.load(Relaxed);
    let applied = APPLIED.load(Relaxed);
    (requested != applied).then(|| Change {
        from: Side::from_byte(applied),
        to: Side::from_byte(requested),
    })
}

/// Called under the submission lock after every flight has landed.
pub fn apply(change: Change) {
    let mut at = APPLIED_AT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(config) = CONFIG.get() {
        for flip in &config.flips {
            flip.set(change.to);
        }
    }
    APPLIED.store(change.to as u8, Relaxed);
    *at = Some(Instant::now());
}

#[doc(hidden)]
pub fn request(side: Side) {
    REQUESTED.store(side as u8, Relaxed);
}

#[doc(hidden)]
pub fn configure_for_tests(flips: &[&'static Flip], window: Duration, settle: Duration) {
    let _ = CONFIG.set(Config {
        flips: flips.to_vec(),
        window,
        settle,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submit_cpu_ports_flip_but_pipeline_exclusion_is_startup_only() {
        let (settings, rejected) = parse("FRESH_OPEN,BATCH_REUSE,WAKE_NEEDED,HEAP_SYNC_FIRST,HEAP_SYNC_AT_SUBMIT,LEAVE_OUT").unwrap();
        assert_eq!(settings.flips.len(), 5);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].0, "VICTORY_LEAVE_OUT");
        assert!(rejected[0].1.contains("startup-only"));
    }
    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn correctness_ports_accept_safe_flips_and_explain_bake_startup_only() {
        let (settings, rejected) = parse("BAKE_DETECT_WIDE,DESCRIPTOR_HEAP_ID,TEXTURE_FLIP_RECORD,TEXTURE_READBACK_PENDING,PIPELINE_PANIC_FINISH").unwrap();
        assert_eq!(settings.flips.len(), 5);
        assert!(rejected.is_empty());
        let (settings, rejected) = parse("BAKE_FLUSH").unwrap();
        assert!(settings.flips.is_empty());
        assert!(rejected[0].1.contains("startup-only"));
    }

    #[test]
    fn switch_uses_env_or_the_forced_side() {
        let f = Flip::new("test");
        assert!(!f.on(false));
        assert!(f.on(true));
        f.set(Side::A);
        assert!(!f.on(true));
        assert_eq!(f.side(), Side::A);
        f.set(Side::B);
        assert!(f.on(false));
        f.set(Side::Env);
        assert!(!f.on(false));
    }

    #[test]
    fn fill_forward_requires_placed_order() {
        assert!(fill_forward_value(None).is_err());
        assert!(fill_forward_value(Some("0")).is_err());
        assert!(fill_forward_value(Some("1")).is_ok());
        let (settings, rejected) = parse_checked("REAPER,TEXBACK_FREE,PORT_CONSTANTS_ORDER,FILL_FORWARD", |_, _| Ok(())).unwrap();
        assert!(rejected.is_empty());
        assert_eq!(names(&settings), "VICTORY_REAPER,VICTORY_TEXBACK_FREE,VICTORY_PORT_CONSTANTS_ORDER,VICTORY_FILL_FORWARD");
    }

    #[test]
    fn under_batch_is_flippable_without_prerequisites() {
        let (settings, rejected) = parse("UNDER_BATCH:3:0.5").unwrap();
        assert!(rejected.is_empty());
        assert_eq!(names(&settings), "VICTORY_UNDER_BATCH");
        assert!(std::ptr::eq(settings.flips[0], &UNDER_BATCH));
    }

    #[test]
    fn parsing_normalizes_deduplicates_and_checks_durations() {
        let (s, r) = parse("upload_ahead,VICTORY_upload_AHEAD,land_echo:2.5:0.25").unwrap();
        assert_eq!(names(&s), "VICTORY_UPLOAD_AHEAD,VICTORY_LAND_ECHO");
        assert!(r.is_empty());
        assert_eq!(s.window, ms(2500));
        assert_eq!(s.settle, ms(250));
        let (s, _) = parse("UPLOAD_AHEAD").unwrap();
        assert_eq!((s.window, s.settle), (ms(3000), ms(500)));
        assert!(parse("UPLOAD_AHEAD:0.5:0").is_ok());
        for spec in [
            "",
            " ",
            ",",
            "upload_ahead,",
            "upload_ahead:0.4:0",
            "upload_ahead:3:3",
            "upload_ahead:NaN",
            "upload_ahead:inf",
            "upload_ahead:1:-1",
            "upload_ahead:1:NaN",
            "upload_ahead:1:0:2",
            "upload_ahead:",
            "upload_ahead:1:inf",
            "upload_ahead:1e100",
        ] {
            assert!(parse(spec).is_err(), "{spec}");
        }
    }

    #[test]
    fn emit_worker_is_registered_without_startup_prerequisites() {
        let (settings, rejected) = parse("emit_worker:1:0").unwrap();
        assert!(rejected.is_empty());
        assert_eq!(names(&settings), "VICTORY_EMIT_WORKER");
        assert!(std::ptr::eq(settings.flips[0], &EMIT_WORKER));
    }

    #[test]
    fn copyback_ports_distinguish_stateless_compares_from_protected_pages() {
        let (settings, rejected) = parse("REFRESH_COMPARE,WIDE_COMPARE,LAZY_COPYBACK").unwrap();
        assert_eq!(settings.flips.len(), 2);
        assert_eq!(rejected.len(), 1);
        assert_eq!(rejected[0].0, "VICTORY_LAZY_COPYBACK");
        assert!(rejected[0].1.contains("startup-only"));
        assert!(rejected[0].1.contains("drain"));
    }

    #[test]
    fn rejections_explain_startup_state_and_prerequisites() {
        for (name, reason) in [
            ("LATE_WAIT", "flights"),
            ("LATE_FRAMES", "flights"),
            ("RELAY", "flights"),
            ("RELAY_OWNED", "flights"),
            ("RELAY_COPY", "flights"),
            ("THIN", "list calls"),
            ("THIN_THREADS", "list calls"),
            ("DLSS", "startup-only"),
            ("DLSS_MODE", "startup-only"),
            ("DLSS_PRESET", "startup-only"),
            ("DLSS_JITTER", "startup-only"),
            ("DLSS_MV", "startup-only"),
            ("DLSS_REACTIVE", "startup-only"),
            ("STREAMLINE_DIR", "startup-only"),
            ("STREAMLINE_LOG", "startup-only"),
            ("STREAMLINE_PRESENT", "startup-only"),
            ("FSR_PATH", "startup-only"),
            ("NATIVE_1440P", "startup-only"),
            ("RENDER_1080P", "startup-only"),
            ("ASYNC_SUBMIT", "submission lock"),
            ("INPLACE", "mapped once"),
            ("INPLACE_VIEWS", "mapped once"),
            ("PRESENT_PACE", "swap chain"),
            ("PIPELINE_STACK_MB", "worker stacks"),
            ("CHANGE_COMPACT", "retention policy"),
            ("BAKE_BY_NAME", "bake classification"),
            ("STAGES", "stage threads"),
            ("STAGES_RESOLVE", "stage threads"),
            ("STAGES_FRAMES", "stage threads"),
            ("WAVE_ANY", "shader translation"),
            ("DXIL_ANY", "shader translation"),
            ("SHADER_ANY", "shader translation"),
            ("OPT", "shader translation"),
            ("FAST_HASH", "shader translation"),
            ("WATCH_UNWATCHED", "MEM_WRITE_WATCH"),
            ("PLACED_VIEW_KEYS", "startup-only"),
            ("OWNERLESS_VIEWS", "startup-only"),
            ("UNKNOWN", "not registered"),
        ] {
            let (s, r) = parse(name).unwrap();
            assert!(s.flips.is_empty());
            assert!(r[0].1.contains(reason));
        }
        let (_, r) = parse_checked("join_parts,card_steps", |f, _| {
            if std::ptr::eq(f, &JOIN_PARTS) {
                join_parts_value(Some("0"))
            } else {
                card_steps_value(None)
            }
        })
        .unwrap();
        assert_eq!(
            r[0].1,
            "joining needs refreshes ahead of writes (VICTORY_REFRESH_AHEAD not 0): side B could not join"
        );
        assert_eq!(
            r[1].1,
            "needs VICTORY_CARD_STEPS=1 or 2 set: side B uses that value, side A is 0"
        );
        for value in [None, Some("1"), Some("2"), Some("x"), Some(""), Some(" 0")] {
            assert!(join_parts_value(value).is_ok());
        }
        for mode in ["1", "2"] {
            assert!(card_steps_value(Some(mode)).is_ok());
        }
        for mode in [None, Some("0"), Some("3"), Some("x"), Some(""), Some(" 1")] {
            assert!(card_steps_value(mode).is_err());
        }
        let (s, r) = parse_checked("join_parts", |_, _| join_parts_value(Some("0"))).unwrap();
        assert!(s.flips.is_empty());
        assert_eq!(r[0].0, "VICTORY_JOIN_PARTS");
        let (s, r) = parse_checked("join_parts", |_, _| join_parts_value(None)).unwrap();
        assert!(r.is_empty());
        assert!(std::ptr::eq(s.flips[0], &JOIN_PARTS));
        for (late_wait, relay, timing) in [
            (None, None, false),
            (None, Some("1"), false),
            (None, Some("2"), false),
            (Some("1"), Some("0"), false),
            (Some("3"), None, false),
        ] {
            assert!(stages_split_value(late_wait, relay, timing).is_ok(), "{late_wait:?} {relay:?}");
        }
        for (late_wait, relay, timing) in [
            (Some("0"), None, false),
            (None, Some("0"), false),
            (Some("4"), None, false),
            (None, None, true),
            (Some("3"), None, true),
        ] {
            assert!(stages_split_value(late_wait, relay, timing).is_err(), "{late_wait:?} {relay:?} {timing}");
        }
        let (s, r) = parse_checked("stages_split", |_, _| stages_split_value(Some("0"), None, false)).unwrap();
        assert!(s.flips.is_empty());
        assert_eq!(r[0].0, "VICTORY_STAGES_SPLIT");
        assert!(r[0].1.contains("flights in the air"));
    }

    #[test]
    fn registry_contains_the_base_and_copyfix_switches() {
        let (ray, rejects) = parse("ray_only_skip").unwrap();
        assert!(rejects.is_empty());
        assert_eq!(names(&ray), "VICTORY_RAY_ONLY_SKIP");
        let (s, r) = parse_checked(
            "join_parts,upload_ahead,card_steps,land_echo,under_wide,under_batch,pooled_staging,draw_fast,stages_split,stages_pin,heap_tex_lean,heap_sync_cut,release_later,upload_pipe,rt_hit_fallback,pool_fit,prepare_ahead,wide_own,card_steps_self,pipe_wait_overlap,texture_committed_cache,heap_sync_ahead,guard_tx,guards_rwlock,watch_refused_memo,refresh_ranges,host_queries,nothing_new_fast,emit_worker,guard_rest_long,wide_solo,card_dirty_queue,refresh_local_invalidate,texture_copy_levels,texture_retry_deadlines,pool_headroom_spares,idle_memory_pressure,texture_unmap_evict",
            |_, _| Ok(()),
        )
        .unwrap();
        assert!(r.is_empty());
        assert_eq!(s.flips.len(), 38);
        assert_eq!(FLIPPABLE.len(), 60);
        assert_eq!(
            names(&s),
            "VICTORY_JOIN_PARTS,VICTORY_UPLOAD_AHEAD,VICTORY_CARD_STEPS,VICTORY_LAND_ECHO,VICTORY_UNDER_WIDE,VICTORY_UNDER_BATCH,VICTORY_POOLED_STAGING,VICTORY_DRAW_FAST,VICTORY_STAGES_SPLIT,VICTORY_STAGES_PIN,VICTORY_HEAP_TEX_LEAN,VICTORY_HEAP_SYNC_CUT,VICTORY_RELEASE_LATER,VICTORY_UPLOAD_PIPE,VICTORY_RT_HIT_FALLBACK,VICTORY_POOL_FIT,VICTORY_PREPARE_AHEAD,VICTORY_WIDE_OWN,VICTORY_CARD_STEPS_SELF,VICTORY_PIPE_WAIT_OVERLAP,VICTORY_TEXTURE_COMMITTED_CACHE,VICTORY_HEAP_SYNC_AHEAD,VICTORY_GUARD_TX,VICTORY_GUARDS_RWLOCK,VICTORY_WATCH_REFUSED_MEMO,VICTORY_REFRESH_RANGES,VICTORY_HOST_QUERIES,VICTORY_NOTHING_NEW_FAST,VICTORY_EMIT_WORKER,VICTORY_GUARD_REST_LONG,VICTORY_WIDE_SOLO,VICTORY_CARD_DIRTY_QUEUE,VICTORY_REFRESH_LOCAL_INVALIDATE,VICTORY_TEXTURE_COPY_LEVELS,VICTORY_TEXTURE_RETRY_DEADLINES,VICTORY_POOL_HEADROOM_SPARES,VICTORY_IDLE_MEMORY_PRESSURE,VICTORY_TEXTURE_UNMAP_EVICT"
        );
    }

    #[test]
    fn controller_excludes_time_and_three_frames_then_tracks_window_parity() {
        let mut c = Controller::new(ms(3000), ms(500));
        let a = Some((Side::A, ms(0)));
        for now in [100, 200, 300, 400] {
            assert_eq!(c.frame(ms(now), a).side, b'S');
        }
        assert_eq!(c.frame(ms(500), a).side, b'A');
        let row = c.frame(ms(3000), a);
        assert_eq!(
            row,
            Row {
                side: b'S',
                window: 1,
                requested: Side::B
            }
        );
        assert_eq!(c.frame(ms(6000), None).requested, Side::A);
    }

    #[test]
    fn apply_lag_and_each_new_apply_reset_frame_settling() {
        let mut c = Controller::new(ms(3000), Duration::ZERO);
        assert_eq!(c.frame(ms(10), None).side, b'S');
        for (side, at) in [(Side::A, 100), (Side::A, 200), (Side::B, 3100)] {
            let applied = Some((side, ms(at)));
            assert_eq!(c.frame(ms(at), applied).side, b'S');
            for n in 1..=3 {
                assert_eq!(c.frame(ms(at + n), applied).side, b'S');
            }
            assert_eq!(
                c.frame(ms(at + 4), applied).side,
                if side == Side::A { b'A' } else { b'B' }
            );
        }
        assert_eq!(c.frame(ms(6001), Some((Side::B, ms(3100)))).side, b'S');
    }
}
