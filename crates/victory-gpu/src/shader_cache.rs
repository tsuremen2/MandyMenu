//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content and by the translator
//! (the BLAKE3 of its sources) and its settings, so a changed translator
//! never serves an old translation. Entries go through
//! `victory-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use victory_pipeline::{Cache, Converter};
use victory_shader::emit::{HostShader, StaticSampler, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// What identifies a translation beside its container: the translator
/// (the BLAKE3 of its sources, `build.rs`), the settings it runs with, and
/// what it was told of the host. Not our executable: a rebuild of anything
/// else used to translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = env!("VICTORY_TRANSLATOR").as_bytes().to_vec();
        bytes.extend_from_slice(&limit.to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(victory_shader::emit::group_sync());
        // So are the switches that pick the form of a wave64 program:
        // without them here a run with `VICTORY_WAVE_WIDE=0` was
        // served the translations an earlier run of the same
        // executable had cached with the switch unset.
        for name in [
            // Proudnoob4 77e13a974 (trustno1): picture A/B switches.
            "VICTORY_NAN_SCRUB",
            "VICTORY_BVH_MISS",
            "VICTORY_WAVE_RECOVERY",
            "VICTORY_CASCADE_EXACT",
            "VICTORY_EARLY_DEPTH",
            "VICTORY_LDS_HAZARDS",
            "VICTORY_LDS_FLAGS",
            "VICTORY_SPLIT_LDS_COALESCE",
            "VICTORY_CONSTANT_MARKS",
            "VICTORY_WAVE_WIDE",
            "VICTORY_WAVE_PAIRS",
            "VICTORY_WAVE_PAIRS_WHERE_NEEDED",
            "VICTORY_WAVE_LATCH_REGIONS",
            "VICTORY_WAVE_PAIRS_DEBUG",
            "VICTORY_WAVE_PAIRS_BARRIER",
            "VICTORY_PICK_BOUND",
            "VICTORY_WAVE_DEEP_SKIPS",
            "VICTORY_WAVE_OWN_BITS",
            "VICTORY_WAVE_LOCAL",
            "VICTORY_F16_NEAREST",
            "VICTORY_HELPER_OWN",
            "VICTORY_FIRSTLANE_OWN",
            "VICTORY_FIRST_HALF",
            "VICTORY_STRICT_JOINS",
            "VICTORY_MESH_OUTPUT_STRICT",
            "VICTORY_BVH_FENCES",
            "VICTORY_BVH_BOUNDS",
            // (marvisak PR #2126: 2-D lane-reading groups take ids from a ticket)
            "VICTORY_LANE_TICKET",
        ] {
            bytes.extend_from_slice(name.as_bytes());
            bytes.push(b'=');
            if let Some(value) = std::env::var_os(name) {
                bytes.extend_from_slice(value.as_encoded_bytes());
            }
            bytes.push(0);
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        // from avatarmanz 3920dc26b: off retains the existing translation key.
        cbv_key(&mut bytes, victory_shader::emit::constants_raw());
        // Every node test reads the word that makes it miss (fxceless #994's
        // no-hit, builder on only): named only then, so the key with the
        // builder off is what it was.
        if crate::pipeline::no_hit_word() {
            bytes.extend_from_slice(b"VICTORY_BVH_NO_HIT\0");
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    for value in victory_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    *hash.finalize().as_bytes()
}

// Distinct from upstream's enabled key: this port conservatively leaves
// unknown root kinds as CBVs. The OFF key remains byte-for-byte unchanged.
fn cbv_key(bytes: &mut Vec<u8>, raw: bool) {
    if raw { bytes.extend_from_slice(b"VICTORY_PORT_CBV=1:copied-known-roots-portable-v2"); }
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`victory shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    if crate::pipeline::shades_hits(container) && !crate::pipeline::hits_shaded() {
        return Err("left out: shades ray-tracing hits, and the structure builder is off (not translated)".into());
    }
    let _ = crate::host::host();
    let misses = MISSES.load(Ordering::Relaxed);
    host_shader(container)?;
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    host_shader_inner(container, false)
}

/// The same translation policy, with cut-short groups and a cache key of its own.
/// fxceless/victory-fork #994 (PiloteCode), f90061d6.
pub(crate) fn host_shader_thread_limited(container: &[u8]) -> Result<HostShader, String> {
    host_shader_inner(container, true)
}

fn host_shader_inner(container: &[u8], thread_limited: bool) -> Result<HostShader, String> {
    let translate = || host_shader_form(container, thread_limited);
    if thread_limited {
        victory_shader::emit::with_thread_limits(translate)
    } else {
        translate()
    }
}

fn host_shader_form(container: &[u8], thread_limited: bool) -> Result<HostShader, String> {
    if let Some(s) = exposure_override(container) {
        return Ok(s);
    }
    let unpaired = crate::pipeline::shades_hits(container) && victory_shader::emit::wave_pairs();
    // Trace programs whose hits nobody may shade read the host's word that
    // makes their rays miss (`crate::hit_fallback`), whatever the switch says:
    // it is set at each bind. By the container's name, so the cache key needs
    // nothing more. With the builder on, every program with a node test reads
    // it, which says to miss until the builder has built the structures
    // (`crate::pipeline::no_hit_word`; that one is in the key, [`build`]).
    let miss_word = crate::hit_fallback::feed("compute", container).is_some() || crate::pipeline::no_hit_word();
    let own = own_loop_limit(container);
    let forced = forced_pairs(&blake3::hash(container).to_hex()[..16]);
    let translate = |c: &[u8]| {
        // The hash the log names the shader by (`pipeline.rs`), which the per-program
        // switches (`VICTORY_WAVE_PAIRS_BARRIER`) and the paired report take.
        let hash = blake3::hash(c).to_hex()[..16].to_owned();
        victory_shader::emit::with_loop_limit(own, || victory_shader::emit::with_ray_miss_word(miss_word, || victory_shader::emit::for_program(&hash, || {
            if unpaired {
                match victory_shader::emit::without_pairs(|| victory_shader::emit::translate(c)) {
                    Ok(shader) => return Ok(shader),
                    Err(e) => {
                        static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
                        if SEEN.get_or_init(Mutex::default).lock().unwrap_or_else(|e| e.into_inner()).insert(hash.clone()) {
                            tracing::info!(
                                %hash, error = %e,
                                "a program that shades ray-tracing hits does not translate without paired waves; paired as before"
                            );
                        }
                    }
                }
            } else if pairs_where_needed() && !forced {
                // Unpaired first: only a program that still needs 64-lane waves without them
                // (refused by a 32-lane host), or that does not translate, is paired.
                let (alone, left64) = victory_shader::emit::without_pairs(|| {
                    let r = victory_shader::emit::translate(c);
                    (r, victory_shader::emit::left_wave64())
                });
                if let Ok(shader) = alone
                    && !left64
                {
                    return Ok(shader);
                }
            }
            if forced {
                // Which forced programs pairing actually changes: only those can be the
                // ones whose unpaired form is wrong (logged once each).
                let paired = victory_shader::emit::translate(c);
                let alone = victory_shader::emit::without_pairs(|| victory_shader::emit::translate(c));
                let differs = match (&paired, &alone) {
                    (Ok(p), Ok(a)) => p.dxil != a.dxil,
                    _ => true,
                };
                tracing::info!(%hash, differs, "forced pairs: paired form against the unpaired one (VICTORY_WAVE_PAIRS_FORCE)");
                return paired;
            }
            victory_shader::emit::translate(c)
        }))).map_err(|e| e.to_string())
    };
    match CACHE.get() {
        Some(cache) => {
            let build = build();
            let build = if unpaired { unpaired_build(&build) } else { build };
            let build = if thread_limited { thread_limited_build(&build) } else { build };
            let build = own_loop_build(&build, own);
            let build = if forced { forced_pairs_build(&build) } else { build };
            cached(cache, &translation_key(&build, container), container, translate)
        }
        None => translate(container),
    }
}

/// Whether a hash is in an explicit list, or the defaults when no list was given.
/// (Ported from next c61e46bc.)
fn listed(hash: &str, list: Option<&str>, defaults: &[&str]) -> bool {
    match list {
        Some(list) => list
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|h| !h.is_empty())
            .any(|h| h.eq_ignore_ascii_case(hash)),
        None => defaults.iter().any(|h| h.eq_ignore_ascii_case(hash)),
    }
}

/// `VICTORY_EXPOSURE_SNAP=1` (off by default) makes the title's eye adaptation instant: the
/// adaptation program (`VICTORY_EXPOSURE_SNAP_HASHES`, comma/whitespace-separated, the
/// title's `00fae01469d3945d` by default) always takes its target
/// (`victory_shader::emit::exposure`), so a camera cut or a cutscene start at a low frame
/// rate is not white or hazy for 15-30 seconds. Uncached: the cache keys by container, so a
/// cached unpatched entry must not be served, nor a patched one later without the switch.
/// A container whose word at the patch differs is left alone with a warning.
/// Ported from next c61e46bc (without next's `VICTORY_EXPOSURE_STUB=force`: this base has
/// no exposure stand-in).
fn exposure_override(container: &[u8]) -> Option<HostShader> {
    use victory_shader::emit::exposure;
    static ON: OnceLock<bool> = OnceLock::new();
    if !*ON.get_or_init(|| std::env::var("VICTORY_EXPOSURE_SNAP").ok().as_deref().map(str::trim) == Some("1")) {
        return None;
    }
    let hash = blake3::hash(container).to_hex()[..16].to_owned();
    let list = std::env::var("VICTORY_EXPOSURE_SNAP_HASHES").ok();
    if !listed(&hash, list.as_deref(), exposure::SNAP_HASHES) {
        return None;
    }
    match exposure::snap(container) {
        Ok(s) => {
            tracing::warn!(%hash, "exposure adaptation made instant (VICTORY_EXPOSURE_SNAP)");
            Some(s)
        }
        Err(e) => {
            tracing::warn!(%hash, error = %e, "exposure snap failed; keeping the original program");
            None
        }
    }
}

/// Only hit-shading programs tried without pairs get this build key.
/// With `VICTORY_WAVE_PAIRS` on, whether only the programs that need paired waves get them
/// (`VICTORY_WAVE_PAIRS_WHERE_NEEDED`, on by default; `0`: every program whose 32-lane
/// retries reach the wave-wide form is paired, as before). Paired, the cutscene after the
/// opening drive hung the card in `2561af9577c47289` (an indirect dispatch, runs
/// fast-pairs2/7/8, 2026-11-26), which runs unpaired in its per-half-wave form; the
/// unpaired forms also looked better there.
fn pairs_where_needed() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    victory_shader::emit::wave_pairs()
        && *ON.get_or_init(|| std::env::var_os("VICTORY_WAVE_PAIRS_WHERE_NEEDED").is_none_or(|v| v != "0"))
}

/// The key of one program's entries: the settings', mixed with the
/// per-program decision when the program is kept out of the wave64 form
/// "without skips, scalars followed" (`VICTORY_WAVE_DEEP_SKIPS_NOT`,
/// `_ONLY`: `victory_shader::emit::deep_skips_allowed`). Only for a wave64
/// compute program on a host of 32-lane waves, the only ones it can change.
/// So the lists are in no key: changing one translates again only the
/// programs whose decision it changes, and a program allowed the form keeps
/// the key it had without any list. (VIcky's, ScarlettPort.)
fn program_key(build: &[u8; 32], deep_skips_off: bool) -> [u8; 32] {
    if !deep_skips_off {
        return *build;
    }
    let mut h = blake3::Hasher::new();
    h.update(build);
    h.update(b"VICTORY_WAVE_DEEP_SKIPS off for this program");
    *h.finalize().as_bytes()
}

/// [`program_key`] for `container`, by the hash the log names it by. (After VIcky's
/// `translation_key`; this base has no ActivateRays clean-up to mix in.)
fn translation_key(build: &[u8; 32], container: &[u8]) -> [u8; 32] {
    use victory_shader::emit;
    let hash = blake3::hash(container).to_hex();
    let off = !emit::deep_skips_allowed(Some(&hash[..16])) && emit::wave64_retried(container);
    program_key(build, off)
}

fn unpaired_build(build: &[u8; 32]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(build);
    hash.update(b"hit-shading unpaired v1");
    *hash.finalize().as_bytes()
}

/// `VICTORY_WAVE_PAIRS_FORCE=<hash prefixes, comma-separated>`: those programs skip
/// "pairs only where needed" and translate as before it (paired where their 32-lane
/// retries reach the wave-wide form). For finding a program whose unpaired form is wrong
/// (the lower-screen smear, 2026-11-26) without pairing all, which hangs the card in
/// `2561af9577c47289`. Its own cache key, so only the listed programs translate again.
fn forced_pairs(hash: &str) -> bool {
    static LIST: OnceLock<Vec<String>> = OnceLock::new();
    let list = LIST.get_or_init(|| {
        let list: Vec<String> = std::env::var("VICTORY_WAVE_PAIRS_FORCE")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            tracing::info!(count = list.len(), "programs paired as before 'where needed' (VICTORY_WAVE_PAIRS_FORCE)");
        }
        list
    });
    !list.is_empty() && list.iter().any(|p| hash.starts_with(p.as_str()))
}

fn forced_pairs_build(build: &[u8; 32]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(build);
    hash.update(b"paired, not where needed v2");
    *hash.finalize().as_bytes()
}

fn thread_limited_build(build: &[u8; 32]) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(build);
    hash.update(b"thread counts v1");
    *hash.finalize().as_bytes()
}

/// Mix a shader's own loop bound into its already selected translation form.
fn own_loop_build(build: &[u8; 32], own: Option<u32>) -> [u8; 32] {
    let Some(limit) = own else { return *build };
    let mut h = blake3::Hasher::new();
    h.update(build);
    h.update(b"loop limit of its own");
    h.update(&limit.to_le_bytes());
    *h.finalize().as_bytes()
}

/// The shaders whose loops stop sooner than their stage's limit, by the
/// hash the runtime names them by (16 hex digits of the container's
/// BLAKE3), as `hash:iterations` pairs: `VICTORY_SHADER_LOOP_LIMITS`, empty
/// for none; unset, [`OWN_LOOP_LIMITS`].
///
/// Why: the title's grid march `39f0e9aeb156a61c` (3,600 groups a frame)
/// took 12.3 ms of the card a frame in a street (run
/// rdna4-exp-gputiming-lists, up to 70 ms at once) and 0.4 ms with every
/// loop stopped at 64 (run rdna4-diag-looplimit): its rays run to the
/// compute limit of 4,096 steps, past where they leave any grid, as loops
/// do whose exit is in data the host does not have yet (`lower.rs`
/// `count_iteration`). Stopped at 512 such a ray costs an eighth; a march
/// that meets its exit within 512 steps is as before.
/// shortcut: what the march reads that keeps it from its exit is not
/// known; with that found the limit can go.
const OWN_LOOP_LIMITS: &str = "39f0e9aeb156a61c:512";

/// [`OWN_LOOP_LIMITS`] for `container`.
fn own_loop_limit(container: &[u8]) -> Option<u32> {
    static LIMITS: OnceLock<Vec<(String, u32)>> = OnceLock::new();
    let limits = LIMITS.get_or_init(|| {
        let text = std::env::var("VICTORY_SHADER_LOOP_LIMITS").unwrap_or_else(|_| OWN_LOOP_LIMITS.to_owned());
        let limits = parse_loop_limits(&text);
        if !limits.is_empty() {
            tracing::info!(?limits, "shaders whose loops stop sooner (VICTORY_SHADER_LOOP_LIMITS)");
        }
        limits
    });
    if limits.is_empty() {
        return None;
    }
    let hash = blake3::hash(container).to_hex();
    limits.iter().find(|(h, _)| h.as_str() == &hash[..16]).map(|&(_, n)| n)
}

/// `hash:iterations` pairs, comma-separated; what is not one is left out.
fn parse_loop_limits(text: &str) -> Vec<(String, u32)> {
    text.split(',')
        .filter_map(|pair| {
            let (hash, n) = pair.trim().split_once(':')?;
            let hash = hash.trim().to_ascii_lowercase();
            let n = n.trim().parse::<u32>().ok().filter(|&n| n > 0)?;
            (hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some((hash, n))
        })
        .collect()
}

/// The cache entry's converter: the build and the container in, the
/// encoded translation out. `ran` tells a miss from a hit.
struct Translate<F> {
    translate: F,
    ran: AtomicBool,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.ran.store(true, Ordering::Relaxed);
        let shader = (self.translate)(&input[32..]).map_err(anyhow::Error::msg)?;
        Ok(encode(&shader))
    }
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let input = [&build[..], container].concat();
    let converter = Translate {
        translate,
        ran: AtomicBool::new(false),
    };
    for _ in 0..2 {
        let path = cache
            .get_or_convert(&converter, &input)
            .map_err(|e| format!("{e:#}"))?;
        if let Some(shader) = std::fs::read(&path).ok().and_then(|b| decode(&b)) {
            let (counter, what) = if converter.ran.load(Ordering::Relaxed) {
                (&MISSES, "translated and cached")
            } else {
                (&HITS, "from the cache")
            };
            counter.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(path = %path.display(), "shader {what}");
            return Ok(shader);
        }
        tracing::debug!(path = %path.display(), "unreadable shader cache entry; translating again");
        let _ = std::fs::remove_file(&path);
    }
    MISSES.fetch_add(1, Ordering::Relaxed);
    (converter.translate)(container)
}

const MAGIC: &[u8; 4] = b"VSH1";
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Little-endian words and length-prefixed lists.
fn encode(s: &HostShader) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    word(&mut out, s.half_views.len() as u32);
    for &(slot, dword) in &s.half_views {
        word(&mut out, u32::from(slot));
        word(&mut out, dword);
    }
    out
}

fn decode(bytes: &[u8]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    let mut r = Reader(bytes);
    if r.take(4)? != MAGIC {
        return None;
    }
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.word()? as usize;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.word()? as usize;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.word()? as usize;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.word()? as usize;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.word()? as usize;
    let mut half_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        half_views.push((u8::try_from(r.word()?).ok()?, r.word()?));
    }
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        half_views,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_lists_accept_commas_whitespace_and_ignore_case() {
        let list = Some("  0123456789ABCDEF,\tFEDCBA9876543210\n0011223344556677  ");
        for hash in ["0123456789abcdef", "fedcba9876543210", "0011223344556677"] {
            assert!(listed(hash, list, &[]));
        }
        assert!(!listed("8899aabbccddeeff", list, &["8899aabbccddeeff"]));
    }

    #[test]
    fn hash_lists_use_defaults_only_when_absent() {
        let hash = "0123456789abcdef";
        let defaults = &[hash];
        assert!(listed(hash, None, defaults));
        assert!(!listed("fedcba9876543210", None, defaults));
        assert!(!listed(hash, Some(""), defaults));
        assert!(!listed(hash, Some(" ,\t\n "), defaults));
    }

    #[test]
    fn unpaired_build_is_distinct_and_stable() {
        let build = [7; 32];
        let unpaired = unpaired_build(&build);
        assert_ne!(unpaired, build);
        assert_eq!(unpaired, unpaired_build(&build));
        assert_ne!(unpaired, unpaired_build(&[8; 32]));
        assert_eq!(unpaired, *blake3::hash(&[&build[..], b"hit-shading unpaired v1"].concat()).as_bytes());
    }

    #[test]
    fn thread_limited_build_is_distinct_and_stable() {
        let build = [7; 32];
        let limited = thread_limited_build(&build);
        assert_ne!(limited, build);
        assert_ne!(limited, unpaired_build(&build));
        assert_eq!(limited, thread_limited_build(&build));
        assert_ne!(limited, thread_limited_build(&[8; 32]));
        assert_eq!(limited, *blake3::hash(&[&build[..], b"thread counts v1"].concat()).as_bytes());
        assert_ne!(thread_limited_build(&unpaired_build(&build)), limited);
    }

    /// A per-shader bound composes with every branch-specific translation
    /// form without changing the keys of shaders that have no bound.
    #[test]
    fn own_loop_keys_compose_with_existing_translation_forms() {
        let base = [7; 32];
        let forms = [
            base,
            unpaired_build(&base),
            thread_limited_build(&base),
            program_key(&base, true),
            program_key(&thread_limited_build(&unpaired_build(&base)), true),
        ];
        let mut keys = HashSet::new();
        for form in forms {
            assert_eq!(own_loop_build(&form, None), form);
            assert!(keys.insert(form));
            for limit in [64, 512] {
                assert!(keys.insert(own_loop_build(&form, Some(limit))));
            }
        }
        assert_eq!(keys.len(), 15);
    }

    /// Pairs of a runtime hash and a count; anything else is left out.
    #[test]
    fn own_loop_limits_are_read_as_hash_and_count() {
        assert_eq!(parse_loop_limits(OWN_LOOP_LIMITS), [("39f0e9aeb156a61c".to_owned(), 512)]);
        assert_eq!(
            parse_loop_limits(" 39F0E9AEB156A61C : 64 ,deadbeef:5, 0123456789abcdef:0, 0123456789abcdef:12,x"),
            [("39f0e9aeb156a61c".to_owned(), 64), ("0123456789abcdef".to_owned(), 12)]
        );
        assert!(parse_loop_limits("").is_empty());
        // The runtime names a shader by its container's BLAKE3, as here.
        let container = b"DXBC not a real container";
        let hash = blake3::hash(container).to_hex()[..16].to_owned();
        assert!(parse_loop_limits(&format!("{hash}:9")).iter().any(|(h, n)| *h == hash && *n == 9));
    }

    fn shader() -> HostShader {
        HostShader {
            stage: HwStage::Ps,
            dxil: b"DXBC and the rest".to_vec(),
            user_data: vec![UserData {
                index: 8,
                slot: 1,
                root: RootType::Table,
                dword: 0,
            }],
            samplers: vec![[0x400, 0xc0_0000, 0x18f0_0000, 0]],
            static_samplers: vec![StaticSampler::from_words([
                0x400,
                0xc0_0000,
                0x18f0_0000,
                0,
            ])],
            root_cbvs: vec![2],
            root_srvs: vec![0, 3],
            root_uavs: vec![1],
            root_indexed_views: vec![RootIndexedView {
                table_slot: 1,
                constant_slot: 2,
                constant_dword: 3,
                byte_offset: 32,
                shift: 5,
            }],
            half_views: vec![(0, 8), (4, 0)],
        }
    }

    #[test]
    fn translations_come_back_from_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let build = [7u8; 32];
        let container = b"a console container".as_slice();
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 1, "the second came from disk");

        // Another build translates again.
        assert_eq!(cached(&cache, &[8; 32], container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 2);

        // A damaged entry is a miss, translated and stored again.
        for e in walk(dir.path()) {
            std::fs::write(e, b"VSH1 broken").unwrap();
        }
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);
        assert_eq!(cached(&cache, &build, container, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3);

        // Failures are not stored.
        let fail = |_: &[u8]| Err::<HostShader, _>("unsupported".to_owned());
        assert!(cached(&cache, &build, b"other", fail).is_err());
    }

    // (VIcky's key test, adapted to this base's `cached`)
    #[test]
    fn a_program_kept_out_of_the_deep_skips_form_has_a_key_of_its_own() {
        let build = [7u8; 32];
        assert_eq!(program_key(&build, false), build, "allowed: the settings' key, as without lists");
        let off = program_key(&build, true);
        assert_ne!(off, build);
        assert_eq!(program_key(&build, true), off, "the same decision, the same key");
        assert_ne!(program_key(&[8; 32], true), off, "and still the settings'");

        // A program whose decision changes is translated again; one whose decision
        // stays keeps its entry.
        let dir = tempfile::tempdir().unwrap();
        let cache = Cache::open(dir.path()).unwrap();
        let (a, b) = (b"program a".as_slice(), b"program b".as_slice());
        let runs = AtomicU64::new(0);
        let translate = |_: &[u8]| {
            runs.fetch_add(1, Ordering::Relaxed);
            Ok(shader())
        };
        for c in [a, b] {
            assert_eq!(cached(&cache, &program_key(&build, false), c, translate), Ok(shader()));
        }
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        assert_eq!(cached(&cache, &program_key(&build, true), a, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3, "a, now kept out, is translated again");
        assert_eq!(cached(&cache, &program_key(&build, false), b, translate), Ok(shader()));
        assert_eq!(runs.load(Ordering::Relaxed), 3, "b's entry is kept");
    }

    #[test]
    fn only_wave64_compute_programs_get_a_deep_skips_key() {
        // Not a container (and, in a test process, no 32-lane host): whatever the lists
        // say, the settings' key.
        let build = [7u8; 32];
        assert_eq!(translation_key(&build, b"not a container"), build);
    }

    fn walk(dir: &std::path::Path) -> Vec<PathBuf> {
        let mut files = Vec::new();
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            if e.path().is_dir() {
                files.extend(walk(&e.path()));
            } else {
                files.push(e.path());
            }
        }
        files
    }

    #[test]
    fn cbv_translation_key_preserves_off_and_separates_our_raw_abi() {
        let before = b"existing-options".to_vec();
        let mut off = before.clone();
        cbv_key(&mut off, false);
        assert_eq!(off, before);
        let mut on = before.clone();
        cbv_key(&mut on, true);
        assert_ne!(on, off);
        let mut upstream = before;
        upstream.extend_from_slice(b"VICTORY_PORT_CBV=1");
        assert_ne!(on, upstream);
    }

    #[test]
    fn entries_round_trip_and_reject_damage() {
        let bytes = encode(&shader());
        assert_eq!(decode(&bytes), Some(shader()));
        assert_eq!(decode(&bytes[..bytes.len() - 1]), None);
        assert_eq!(decode(&[bytes.as_slice(), &[0]].concat()), None);
        assert_eq!(decode(b"VSH0"), None);
    }
}
