//! Pipeline states. Both descriptions start as on PC: the root signature,
//! then the shader stages (five for graphics, one for compute); streams
//! carry the rest of the graphics state as subobjects of the standard
//! types.
//!
//! Host pipelines are made on a pipeline's first draw, not at creation:
//! The title creates some 60,000 pipelines in its first 20
//! seconds and draws with a few dozen (decision 0007, step 3). Shader
//! containers are shared by content hash and translated once, on first
//! use (decision 0003).
//!
//! shortcut: only vertex plus pixel pipelines from streams and compute
//! pipelines get host pipelines; mesh, tessellation and geometry stages,
//! and the plain graphics description, keep their containers only. The 32-byte
//! packet after the header stays zero: titles only copy it inline, which
//! our null command-list limits keep from running.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::HashMap;
use std::mem::offset_of;
use std::sync::{Arc, Mutex, OnceLock};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, PIPELINE, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const PIPELINE_IIDS: [Iid; 4] = [
    guid(
        0x765a30f3,
        0xf624,
        0x4c6f,
        [0xa8, 0x28, 0xac, 0xe9, 0x48, 0x62, 0x24, 0x45],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
pub(crate) struct Bytecode {
    code: *const u8,
    size: usize,
}

#[repr(C)]
pub(crate) struct GraphicsHead {
    root: This,
    /// Vertex, pixel, domain, hull, geometry.
    stages: [Bytecode; 5],
}

#[repr(C)]
pub(crate) struct ComputeHead {
    root: This,
    stage: Bytecode,
}

/// A shader container a title passed, shared by every pipeline with the
/// same bytes.
pub(crate) struct Shader {
    pub(crate) stage: &'static str,
    /// The first 8 bytes of its BLAKE3, as logged.
    pub(crate) hash: String,
    container: Vec<u8>,
    /// Its part in the stand-in for the indirect light.
    #[cfg(windows)]
    pub(crate) ambient: Option<crate::ambient::Role>,
    /// A decoration-bake pixel program, known by its container's name.
    #[cfg(windows)]
    bakes: bool,
    /// A compute program that shades ray-tracing hits.
    #[cfg(windows)]
    pub(crate) shades_hits: bool,
    /// A trace program whose hits the left-out programs would shade
    /// (`crate::hit_fallback`): translated to read the host's word that
    /// makes its rays miss.
    #[cfg(windows)]
    pub(crate) feeds_hits: Option<crate::hit_fallback::Feed>,
    #[cfg(windows)]
    translated: OnceLock<Option<Translated>>,
    /// fxceless/victory-fork #994 (PiloteCode), f90061d6: the form for cut-short groups.
    #[cfg(windows)]
    thread_limited: bool,
    #[cfg(windows)]
    limited_twin: OnceLock<Arc<Shader>>,
}

impl std::fmt::Debug for Shader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} {}", self.stage, self.hash)
    }
}

#[cfg(all(test, windows))]
impl Shader {
    /// A shader named by `container` whose translation is `translated`
    /// (tests that bind host pipelines they make themselves).
    pub(crate) fn with_translation(
        stage: &'static str,
        container: &[u8],
        translated: Translated,
    ) -> Arc<Self> {
        let shader = Arc::new(Self {
            stage,
            hash: blake3::hash(container).to_hex()[..16].to_owned(),
            container: container.to_vec(),
            ambient: crate::ambient::role(stage, container),
            bakes: bakes(stage, container),
            shades_hits: stage == "compute" && shades_hits(container),
            feeds_hits: crate::hit_fallback::feed(stage, container),
            translated: OnceLock::new(),
            thread_limited: false,
            limited_twin: OnceLock::new(),
        });
        assert!(shader.translated.set(Some(translated)).is_ok());
        shader
    }
}

/// Every container seen, by full content hash.
static SHADERS: Mutex<Option<HashMap<[u8; 32], Arc<Shader>>>> = Mutex::new(None);

/// For the memory lines: containers kept and their bytes, translations
/// kept and the bytes of their host code. None of them is ever let go.
static KEPT: [std::sync::atomic::AtomicU64; 4] = [const { std::sync::atomic::AtomicU64::new(0) }; 4];

/// What the shader table and the pipeline library keep in memory:
/// containers and their bytes, translations and their bytes, the bytes of
/// the library's file (kept whole while the library lives) and what its
/// last save wrote.
#[cfg(windows)]
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
pub(crate) fn kept() -> [u64; 7] {
    use std::sync::atomic::Ordering::Relaxed;
    [
        KEPT[0].load(Relaxed),
        KEPT[1].load(Relaxed),
        KEPT[2].load(Relaxed),
        KEPT[3].load(Relaxed),
        library::BLOB.load(Relaxed),
        library::SAVED.load(Relaxed),
        library::TRIMMED_BYTES.load(Relaxed),
    ]
}

/// Whether the container names one of the title's hit-shading programs.
#[cfg(windows)]
pub(crate) fn shades_hits(container: &[u8]) -> bool {
    const NAME: &[u8] = b"CS_RaytracingResolve";
    container.windows(NAME.len()).any(|w| w == NAME)
}

/// Prefix matching from edsuuu VI-BR-PORT 10ac68f9d: all 51 decoration
/// bake programs, including PS_DecorationBlend_0011 (fcee612943c008e0).
/// Adapted to require a pixel stage; the old hash/shape paths stay in draw.
#[cfg(windows)]
fn bakes(stage: &str, bytes: &[u8]) -> bool {
    stage == "pixel" && [&b"PS_DecorationBlend_"[..], b"PS_BakeDecorations_"]
        .iter()
        .any(|name| bytes.windows(name.len()).any(|w| w == *name))
}

#[cfg(windows)]
impl Shader {
    /// Startup-only opt-in: use a consistent bake classification for the
    /// run's upload budgets, named-slot scans and optional synchronous bake.
    pub(crate) fn bakes_by_name(&self) -> bool {
        static ON: OnceLock<bool> = OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("VICTORY_BAKE_BY_NAME").is_some_and(|v| v == "1"))
            && self.bakes
    }
}

#[cfg(all(test, windows))]
#[test]
fn bake_programs_are_known_by_name_only_in_pixel_stages() {
    for name in [
        b"..\0PS_DecorationBlend_0011_ff00f5de_Wrapped\0..".as_slice(),
        b"PS_BakeDecorations_0100_583f45fe_Wrapped".as_slice(),
    ] {
        assert!(bakes("pixel", name));
        for stage in ["compute", "vertex", "geometry"] {
            assert!(!bakes(stage, name));
        }
    }
    for name in [b"PS_PedSkin_0001".as_slice(), b"PS_DecorationBlend".as_slice(), b""] {
        assert!(!bakes("pixel", name));
    }
}

/// With `VICTORY_RT_RESOLVE=1` or `VICTORY_BVH_BUILDER=1`, the hit-shading
/// programs are made as before.
#[cfg(windows)]
pub(crate) fn hits_shaded() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = |name| std::env::var_os(name).is_some_and(|v| v == "1");
        on("VICTORY_RT_RESOLVE") || on("VICTORY_BVH_BUILDER")
    })
}

/// The shared container for `bytes`.
fn shader(stage: &'static str, bytes: &[u8]) -> Arc<Shader> {
    let full = blake3::hash(bytes);
    let mut shaders = SHADERS.lock().unwrap_or_else(|e| e.into_inner());
    shaders
        .get_or_insert_with(HashMap::new)
        .entry(*full.as_bytes())
        .or_insert_with(|| {
            KEPT[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            KEPT[1].fetch_add(bytes.len() as u64, std::sync::atomic::Ordering::Relaxed);
            Arc::new(Shader {
                stage,
                hash: full.to_hex()[..16].to_owned(),
                container: bytes.to_vec(),
                #[cfg(windows)]
                ambient: crate::ambient::role(stage, bytes),
                #[cfg(windows)]
                bakes: bakes(stage, bytes),
                #[cfg(windows)]
                shades_hits: stage == "compute" && shades_hits(bytes),
                #[cfg(windows)]
                feeds_hits: crate::hit_fallback::feed(stage, bytes),
                #[cfg(windows)]
                translated: OnceLock::new(),
                #[cfg(windows)]
                thread_limited: false,
                #[cfg(windows)]
                limited_twin: OnceLock::new(),
            })
        })
        .clone()
}

/// A translated shader and the console resources its code reads.
#[cfg(windows)]
pub(crate) struct Translated {
    pub(crate) host: victory_shader::emit::HostShader,
    /// A compute program's threads in a group.
    pub(crate) threads: Option<[u32; 3]>,
    pub(crate) used: Vec<victory_shader::UsedResource>,
    /// Whether the shader's code can store to buffer memory ([`stores`]);
    /// true when its code is not known.
    pub(crate) stores: bool,
    /// Whether it can store through raw addresses ([`stores_by_address`]).
    pub(crate) stores_by_address: bool,
    /// Whether it stores through a view it picks from the heap by an index,
    /// once asked (`crate::picked`).
    pub(crate) picks: std::sync::atomic::AtomicU8,
}

#[cfg(windows)]
impl Shader {
    /// The container as the title gave it (`crate::gpu_passes` flags).
    pub(crate) fn container(&self) -> &[u8] {
        &self.container
    }

    /// The translation, made on first use; a shader that does not
    /// translate is logged once.
    pub(crate) fn translated(&self) -> Option<&Translated> {
        self.translated
            .get_or_init(|| {
                let done = translate(&self.container, self.thread_limited);
                // `VICTORY_SHADER_SAVE=<dir>`: each shader as the title gave it (`.cdxil`) and as
                // translated (`.dxil`), by the hash crash reports name it with
                if let Some(dir) = std::env::var_os("VICTORY_SHADER_SAVE") {
                    let dir = std::path::PathBuf::from(dir);
                    let _ = std::fs::create_dir_all(&dir);
                    let form = if self.thread_limited { ".threads" } else { "" };
                    let stem = format!("{}.{}{form}", self.hash, self.stage);
                    let _ = std::fs::write(dir.join(format!("{stem}.cdxil")), &self.container);
                    if let Ok(t) = &done {
                        let _ = std::fs::write(dir.join(format!("{stem}.dxil")), &t.host.dxil);
                    }
                }
                if let Ok(t) = &done {
                    KEPT[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    KEPT[3].fetch_add(t.host.dxil.len() as u64, std::sync::atomic::Ordering::Relaxed);
                }
                match &done {
                    Ok(t) => tracing::info!(
                        stage = self.stage,
                        hash = %self.hash,
                        user_data = t.host.user_data.len(),
                        samplers = t.host.samplers.len(),
                        thread_counts = self.thread_limited,
                        "shader translated"
                    ),
                    Err(e) if self.thread_limited => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate for dispatches by thread counts; their cut-short groups run whole"
                    ),
                    Err(e) => tracing::warn!(
                        stage = self.stage,
                        hash = %self.hash,
                        error = %e,
                        "shader does not translate; its pipelines' draws are dropped"
                    ),
                }
                done.ok()
            })
            .as_ref()
    }

    /// The same container translated for dispatches by thread counts whose last groups
    /// are cut short (fxceless/victory-fork #994 (PiloteCode), f90061d6).
    pub(crate) fn thread_limited(self: &Arc<Self>) -> Arc<Shader> {
        if self.thread_limited {
            return self.clone();
        }
        self.limited_twin
            .get_or_init(|| {
                Arc::new(Shader {
                    stage: self.stage,
                    hash: self.hash.clone(),
                    container: self.container.clone(),
                    ambient: self.ambient,
                    bakes: self.bakes,
                    shades_hits: self.shades_hits,
                    feeds_hits: self.feeds_hits,
                    translated: OnceLock::new(),
                    thread_limited: true,
                    limited_twin: OnceLock::new(),
                })
            })
            .clone()
    }
}

#[cfg(windows)]
impl Shader {
    /// The console programs of the container; `None` if they are not known.
    pub(crate) fn programs(&self) -> Option<Vec<victory_shader::NativeProgram>> {
        use victory_shader::{Container, FourCC};
        let c = Container::parse(&self.container).ok()?;
        let part = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC))?;
        victory_shader::native_programs(part.data).ok()
    }
}

#[cfg(windows)]
fn translate(container: &[u8], thread_limited: bool) -> Result<Translated, String> {
    use victory_shader::{Container, FourCC, HwStage};
    // The translation depends on it (a view index past a capped heap).
    crate::descriptor::host::probe_view_limit();
    let c = Container::parse(container).map_err(|e| e.to_string())?;
    let programs = match c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) {
        Some(part) => victory_shader::native_programs(part.data).map_err(|e| e.to_string())?,
        None => Vec::new(),
    };
    let host = if thread_limited {
        crate::shader_cache::host_shader_thread_limited(container)?
    } else {
        crate::shader_cache::host_shader(container)?
    };
    let stores = programs.is_empty() || programs.iter().any(stores);
    let threads = programs.iter().find_map(|p| match &p.io {
        victory_shader::native::StageIo::Cs(cs) if cs.threads.iter().all(|&n| n > 0) => Some(cs.threads),
        _ => None,
    });
    let stores_by_address = programs.is_empty() || programs.iter().any(stores_by_address);
    let used = programs
        .into_iter()
        .find(|p| {
            matches!(
                p.stage,
                HwStage::Vs | HwStage::Ps | HwStage::Ms | HwStage::Cs
            )
        })
        .map(|p| p.used)
        .unwrap_or_default();
    Ok(Translated {
        host,
        threads,
        used,
        stores,
        stores_by_address,
        picks: Default::default(),
    })
}

/// The compute pipelines of the console's ray-tracing structure builder
/// (`XboxBvhBuilder.dll`; its programs are the ones with a spilled
/// user-data table) run **all or none**. Its stages feed each other
/// through memory: a stage that runs on what a dropped stage never wrote
/// computes its store offsets from garbage. The structures lie in plain
/// title memory, between the title's own objects, and a root view has no
/// size, so those stores land on the neighbours (run 98, with 14 of 35
/// stages translated: the title died within a second of the first builder
/// submission, on pointers that had become bounding-box bit patterns).
///
/// So a builder dispatch runs only while every builder pipeline the title
/// has created has a host pipeline; the first builder dispatch makes them
/// all on the spot instead of over the next frames (a stage "still being
/// made" would be a dropped stage). While one cannot be made the builder
/// is off; it is looked at again when the title creates another. A stage
/// that could not be bound stops the stages after it for the rest of that
/// frame and the next ([`builder_rests`]); it turned the builder off for the
/// rest of the run at first.
///
/// shortcut: and only with `VICTORY_BVH_BUILDER=1`, until a run has shown
/// the whole builder and the host side of title memory by address
/// (`memory.rs`) working on a card; nothing reads the structures before
/// the programs that walk them translate.
#[cfg(windows)]
struct Builder {
    pipelines: Vec<Arc<make::Pending>>,
    /// Every one of `pipelines` has a host pipeline.
    whole: bool,
    /// One could not be made, of so many (0: none).
    off: usize,
    /// No stage runs before this frame.
    rests: u64,
    /// Turned off for the rest of the run ([`builder_off`]).
    dead: bool,
}

#[cfg(windows)]
static BUILDER: Mutex<Builder> = Mutex::new(Builder {
    pipelines: Vec::new(),
    whole: false,
    off: 0,
    rests: 0,
    dead: false,
});

/// The builder runs whole and is not turned off ([`Builder`]): read at
/// every bind of a program that walks the structures ([`rays_miss`]),
/// without the builder's lock. (fxceless/victory-fork #994, PiloteCode,
/// 11b29e96.)
#[cfg(windows)]
static BUILT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// `VICTORY_BVH_BUILDER=1`: the structure builder's stages may run
/// (`-RayTracing` in `scripts/play.ps1`); off by default.
#[cfg(windows)]
pub(crate) fn builder_wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_BUILDER").is_some_and(|v| v == "1"))
}

/// Whether the programs with a ray-tracing node test are translated to read
/// the host's word that makes their tests miss (`USER_RT_MISS`, as for
/// `crate::hit_fallback`), and are told to miss while the builder has not
/// built the structures ([`structures_walked`]). After fxceless #994
/// (PiloteCode, 11b29e96, "node tests answer no hit while the builder does
/// not run"; there a word of its own, `USER_STRUCTURES`): the title's traced
/// passes run whether or not anything built their structures, and walked
/// whatever bytes lay where they would be (dark tiles on sunlit hair, lit
/// squares in shadow, the hair's light changing from run to run; upstream
/// Marvisak/VIctory #2311: a walk of 65,535 steps a wave over such bytes
/// outlasted NVIDIA's timeout at world entry, DXGI_ERROR_DEVICE_HUNG).
///
/// Only with `VICTORY_BVH_BUILDER=1`, so nothing changes with the builder
/// off (the default; `crate::hit_fallback` is that mode's answer).
/// `VICTORY_BVH_NO_HIT=0`: the walks read memory before the first build too,
/// as before. Part of the shader cache key (`crate::shader_cache`).
#[cfg(windows)]
pub(crate) fn no_hit_word() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| builder_wanted() && std::env::var_os("VICTORY_BVH_NO_HIT").is_none_or(|v| v != "0"))
}

/// Whether the programs that walk the title's ray-tracing structures may
/// read their nodes: the structure builder has run whole ([`Builder`]) and is
/// not turned off. While not ([`no_hit_word`]), every node test of theirs
/// answers no hit without reading the node: no box is entered and no
/// triangle hit, so their rays see an empty scene. (fxceless #994,
/// PiloteCode, 11b29e96.)
#[cfg(windows)]
pub(crate) fn structures_walked() -> bool {
    BUILT.load(std::sync::atomic::Ordering::Relaxed)
}

/// The builder is turned off for the rest of the run: one of its stages
/// cannot run as the console runs it (fxceless #994: a stage dispatched by
/// thread counts without a form that runs only those threads). Its stages
/// run all or none; the programs that walk the structures answer no hit from
/// here on ([`structures_walked`]).
#[cfg(windows)]
pub(crate) fn builder_off(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if !b.dead {
        b.dead = true;
        BUILT.store(false, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(why, "the ray-tracing structure builder is turned off for the rest of the run: its stages run all or none");
    }
}

/// Whether `shaders` are a pipeline of the structure builder.
#[cfg(windows)]
fn of_builder(shaders: &[Arc<Shader>]) -> bool {
    use victory_shader::{Container, FourCC};
    let [shader] = shaders else { return false };
    if shader.stage != "compute" {
        return false;
    }
    let Ok(c) = Container::parse(&shader.container) else {
        return false;
    };
    c.part(FourCC::DXIL)
        .and_then(|part| victory_shader::native_programs(part.data).ok())
        .is_some_and(|programs| programs.iter().any(victory_shader::spill::is_spilled))
}

/// Adapted from edsuuu VI-BR-PORT ab4571df0, 1556de820 and the Skin/Activate
/// parts of 24f8d2ed4 / f1e5e454f. Only these producers may be omitted:
/// trace programs must still run their miss paths for our hit fallback.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RayOnly {
    No,
    Skin,
    Hair,
    Activate,
}

#[cfg(windows)]
fn for_rays(bytes: &[u8]) -> RayOnly {
    let has = |name: &[u8]| bytes.windows(name.len()).any(|w| w == name);
    if has(b"CSComputeSkinning") {
        RayOnly::Skin
    } else if has(b"CSGenerateHairVB") {
        RayOnly::Hair
    } else if has(b"CS_ScreenProbes_ActivateRays") {
        RayOnly::Activate
    } else {
        RayOnly::No
    }
}

#[cfg(windows)]
fn ray_only_gate(enabled: bool, builder: bool, bvh_miss: bool, fallback_miss: bool) -> bool {
    enabled && !builder && (bvh_miss || fallback_miss)
}

/// Decided before bind/argument clamping, hence before refreshes, writers,
/// copy-backs or flight dependencies can be registered. Nothing is retained
/// for an omitted dispatch; VICTORY_FLIP can change the next one's decision.
#[cfg(windows)]
pub(crate) fn skips_ray_only(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    static BVH_MISS: OnceLock<bool> = OnceLock::new();
    let env = *ON.get_or_init(|| std::env::var_os("VICTORY_RAY_ONLY_SKIP").is_some_and(|v| v == "1"));
    if !victory_core::flip::RAY_ONLY_SKIP.on(env) || this.is_null() {
        return false;
    }
    let kind = pipeline(this).ray_only;
    if kind == RayOnly::No || !ray_only_gate(
        true,
        builder_wanted(),
        // Same startup predicate as victory_shader::emit::intersect::bvh_miss.
        *BVH_MISS.get_or_init(|| std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v == "1")),
        crate::hit_fallback::all_rays_miss(),
    ) {
        return false;
    }
    let index = match kind {
        RayOnly::Skin => 0,
        RayOnly::Hair => 1,
        RayOnly::Activate => 2,
        RayOnly::No => unreachable!(),
    };
    RAY_ONLY_SKIPPED[index].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    true
}

#[cfg(windows)]
static RAY_ONLY_SKIPPED: [std::sync::atomic::AtomicU64; 3] =
    [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// One count per direct dispatch or indirect execution omitted (the GPU's
/// indirect record count is deliberately not read). Called once a second.
#[cfg(windows)]
pub(crate) fn ray_only_line(seconds: f64) {
    let [skin, hair, activate] = RAY_ONLY_SKIPPED.each_ref()
        .map(|n| n.swap(0, std::sync::atomic::Ordering::Relaxed));
    if skin + hair + activate != 0 {
        tracing::info!(skin, hair, activate, seconds,
            per_second = (skin + hair + activate) as f64 / seconds.max(0.001),
            "ray-only dispatches skipped (VICTORY_RAY_ONLY_SKIP): counts by kind since last sample");
    }
}

#[cfg(all(test, windows))]
#[test]
fn ray_only_names_keep_picture_skinning_and_all_traces() {
    assert_eq!(for_rays(b"..\0CSComputeSkinningRigidVelocity_1c34db0a_Wrapped\0.."), RayOnly::Skin);
    assert_eq!(for_rays(b"CSComputeSkinning"), RayOnly::Skin);
    assert_eq!(for_rays(b"..\0CSGenerateHairVB_c88a8f19_Wrapped\0.."), RayOnly::Hair);
    assert_eq!(for_rays(b"CS_ScreenProbes_ActivateRays_0_Wrapped"), RayOnly::Activate);
    for name in [
        "CS_PedStandardSkinning_3_00aa11bb_Wrapped",
        "CS_PosOnlyLodSkinning_0_00aa11bb_Wrapped",
        "computeclothSkinning",
        "CS_RaytraceVBuffer_ShaderBinning_WithFar",
        "CS_RaytraceVBuffer_Voxels_RayBinning",
        "CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed",
        "CS_ScreenProbes_TraceRays_Voxels",
        "CS_ScreenProbes_TraceRays_Fallback",
        "CS_RaytracingResolve_Opaque_12345678_Wrapped",
        "CS_ShadowTrace", "PS_PedSkin_0001", "",
    ] {
        assert_eq!(for_rays(name.as_bytes()), RayOnly::No, "{name}");
    }
}

#[cfg(all(test, windows))]
#[test]
fn ray_only_skip_requires_opt_in_builder_off_and_misses() {
    use crate::hit_fallback::{Feed, Scope, misses};
    for (enabled, builder, bvh_miss, scope, resolve, expected) in [
        (false, false, true, Scope::All, false, false),
        (true, true, true, Scope::All, false, false),
        (true, false, false, Scope::Off, false, false),
        (true, false, false, Scope::Reflect, false, false),
        (true, false, false, Scope::All, false, true),
        (true, false, false, Scope::All, true, false),
        (true, false, true, Scope::Off, true, true),
    ] {
        let fallback = misses(scope, resolve || builder, Some(Feed::Probes));
        assert_eq!(ray_only_gate(enabled, builder, bvh_miss, fallback), expected,
            "enabled={enabled} builder={builder} bvh_miss={bvh_miss} {scope:?} resolve={resolve}");
    }
}

/// `VICTORY_BVH_QUARANTINE=1`: what the structure builder's stages store
/// stays in the host's copies and is not copied back into title memory. A
/// check for a first run of the whole builder: a stage that stores where
/// it should not can then not reach the title's own objects (run 98), and
/// the programs that walk the structures read the host's copies anyway.
/// shortcut: not a way to run: the title also reads results back (sizes,
/// counters) and gets none, and a copy's pages are overwritten from title
/// memory when the title writes them.
#[cfg(windows)]
pub(crate) fn builder_quarantined(this: This) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    is_builder(this) && *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_QUARANTINE").is_some_and(|v| v == "1"))
}

/// Whether the title's pipeline `this` is one of the structure builder's.
#[cfg(windows)]
pub(crate) fn is_builder(this: This) -> bool {
    !this.is_null() && pipeline(this).builder
}

/// The host word `USER_RT_MISS` at a bind of the title's pipeline `this`:
/// whether its rays are to miss (`crate::hit_fallback`).
#[cfg(windows)]
pub(crate) fn rays_miss(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // (while the builder has not built the structures: fxceless #994)
    if no_hit_word() && !structures_walked() {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::info!("node tests answer no hit until the ray-tracing structure builder has run whole (VICTORY_BVH_NO_HIT)")
        });
        return true;
    }
    crate::hit_fallback::rays_miss(pipeline(this).shaders.iter().find_map(|s| s.feeds_hits))
}

/// The containers of the title's pipeline `this` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn shaders_of<'a>(this: This) -> &'a [Arc<Shader>] {
    if this.is_null() { &[] } else { &pipeline(this).shaders }
}

/// A stage of the builder was dropped after all: none runs for the rest of
/// this frame and the next (what it fed is not there).
#[cfg(windows)]
pub(crate) fn builder_rests(why: &'static str) {
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    b.rests = crate::frame::current() + 2;
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if SAID.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 20 {
        tracing::warn!(why, "the ray-tracing structure builder rests for this frame and the next: its stages run all or none");
    }
}

/// At a dispatch of a builder pipeline: whether the builder runs (see
/// [`Builder`]).
#[cfg(windows)]
pub(crate) fn builder_runs() -> bool {
    if !builder_wanted() {
        return false;
    }
    let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
    if b.dead || b.off == b.pipelines.len() || crate::frame::current() < b.rests {
        return false;
    }
    if b.whole {
        return true;
    }
    let missing: Vec<String> = b.pipelines.iter().filter(|p| !make::now(p)).map(|p| make::hashes(p)).collect();
    if !missing.is_empty() {
        b.off = b.pipelines.len();
        BUILT.store(false, std::sync::atomic::Ordering::Relaxed);
        tracing::warn!(
            missing = missing.len(),
            of = b.pipelines.len(),
            which = ?missing,
            "the ray-tracing structure builder stays off: not all of its programs have a host pipeline, and its stages run all or none"
        );
        return false;
    }
    b.off = 0;
    tracing::info!(
        pipelines = b.pipelines.len(),
        "the ray-tracing structure builder runs: all of its programs have host pipelines"
    );
    b.whole = true;
    BUILT.store(true, std::sync::atomic::Ordering::Relaxed);
    true
}

/// Whether a console program can store to buffer memory: it has a buffer,
/// typed-buffer, scalar-memory, flat or global store or atomic, or code
/// that is not all known (an instruction of those kinds outside our table,
/// an indirect jump, code that does not decode). Stores to textures
/// (image instructions) and to the program's own scratch memory do not
/// count: neither reaches a buffer's host copy. After upstream #413,
/// which leaves scalar-memory stores out and counts image stores.
#[cfg(windows)]
fn stores(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Mubuf
            | Encoding::Mtbuf
            | Encoding::Smem
            | Encoding::Flat
            | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether a console program can store to title memory by address
/// (`crate::memory`): a flat, global or scalar-memory store or atomic (the
/// accesses that take a raw address), or code that is not all known, as in
/// [`stores`]. The programs that walk the ray-tracing structures read them
/// by address and store their results through views: before this, each of
/// their dispatches declared every numbered copy of title memory written,
/// which with the structure builder running was 12 GB snapshotted and
/// compared on the CPU a frame (3030 ranges of 4 MiB).
///
/// fxceless/victory-fork #916 (SpaghettiMaster545), verbatim; this base had
/// the narrowing already (`ba509c5a`, after #994's `8f122451`) with flat and
/// global accesses only: #916's scalar-memory stores and unknown jumps are
/// the conservative side of it. `VICTORY_STORES_BY_ADDRESS_ONLY=0`
/// ([`stores_by_address_only`]): every shader that can store declares them,
/// as before the narrowing.
#[cfg(windows)]
fn stores_by_address(program: &victory_shader::NativeProgram) -> bool {
    use victory_shader::gfx10::{Encoding, decode};
    let Ok(code) = decode(&program.code) else {
        return true;
    };
    code.iter().any(|i| {
        let name = i.name();
        match i.encoding {
            Encoding::Smem | Encoding::Flat | Encoding::Global => name.is_none_or(|n| {
                (n.contains("store") || n.contains("atomic")) && !n.contains("scratch")
            }),
            Encoding::Sop1 => name.is_none_or(|n| matches!(n, "s_setpc_b64" | "s_swappc_b64")),
            _ => false,
        }
    })
}

/// Whether only a shader that can store by address ([`stores_by_address`])
/// has its copies of title memory by address given as written (fxceless
/// #916): on by default; `VICTORY_STORES_BY_ADDRESS_ONLY=0` gives them as
/// written for every shader that can store at all, as before (the programs
/// that walk the ray-tracing structures then snapshot and compare every copy
/// they reach, each dispatch).
#[cfg(windows)]
pub(crate) fn stores_by_address_only() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_STORES_BY_ADDRESS_ONLY").is_none_or(|v| v != "0"))
}

#[repr(C)]
struct Pipeline {
    object: Object,
    packet: [u32; 8],
    /// Each used stage's container.
    shaders: Vec<Arc<Shader>>,
    /// Whether a list has bound it yet (its shaders are logged then).
    bound: std::sync::atomic::AtomicBool,
    /// What its host pipeline is made from, and the host pipeline once made
    /// (by a worker: the title may release the pipeline meanwhile).
    #[cfg(windows)]
    host: Arc<make::Pending>,
    /// One of the ray-tracing structure builder's ([`Builder`]).
    #[cfg(windows)]
    builder: bool,
    #[cfg(windows)]
    ray_only: RayOnly,
    /// Made on the recording thread at first need, for cut-short thread-count dispatches.
    #[cfg(windows)]
    limited: OnceLock<Option<host::HostPipeline>>,
}
const _: () = assert!(offset_of!(Pipeline, packet) == 0x10);

/// Stage names, in description order.
const GRAPHICS_STAGES: [&str; 5] = ["vertex", "pixel", "domain", "hull", "geometry"];

fn pipeline<'a>(this: This) -> &'a Pipeline {
    // SAFETY: the title passes one of our pipelines.
    unsafe { &*this.cast::<Pipeline>() }
}

/// The title stages only: never requests or waits for a host pipeline.
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn census_kind(this: This) -> &'static str {
    if this.is_null() { return "none"; }
    let stages = &pipeline(this).shaders;
    if stages.iter().any(|s| s.stage == "amplification") { "mesh+amplification" }
    else if stages.iter().any(|s| s.stage == "mesh") { "mesh" }
    else if stages.iter().any(|s| s.stage == "compute") { "compute" }
    else if stages.iter().any(|s| matches!(s.stage, "hull" | "domain")) { "tessellation" }
    else if stages.iter().any(|s| s.stage == "geometry") { "geometry" }
    else { "graphics" }
}

/// List method: logs each pipeline's shaders the first time a list binds
/// it, so a run lists the shaders its frames need first.
pub(crate) fn bound(this: This) {
    if this.is_null() {
        return;
    }
    let p = pipeline(this);
    if p.bound.swap(true, std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    let frame = crate::frame::current();
    for shader in &p.shaders {
        tracing::info!(pipeline = ?this, frame, stage = shader.stage, size = shader.container.len(), hash = %shader.hash, "first bind");
    }
}

/// The host pipeline of a title pipeline; `None` if one of its shaders does
/// not translate, the host refuses it, or it is still being made (its first
/// use starts that, see [`make`]).
#[cfg(windows)]
pub(crate) fn host_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    make::ready(&pipeline(this).host)
}

/// The compute pipeline whose threads past the host's counts leave at entry.
/// fxceless/victory-fork #994 (PiloteCode), f90061d6. Cached, including failures.
#[cfg(windows)]
pub(crate) fn thread_limited_pipeline<'a>(this: This) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = pipeline(this);
    p.limited
        .get_or_init(|| {
            let shaders: Vec<Arc<Shader>> = p.shaders.iter().map(Shader::thread_limited).collect();
            let made = host::HostPipeline::new(&shaders, None).filter(|h| h.compute);
            if made.is_none() {
                tracing::warn!(
                    ?shaders,
                    "no host pipeline for dispatches by thread counts: their cut-short groups run whole"
                );
            }
            made
        })
        .as_ref()
}

/// LOCAL (fxceless a35c557393): as [`host_pipeline`], for a draw into views
/// of the formats `bound`: if one has another format than the pipeline
/// declares for its slot, the host pipeline made for the bound formats.
#[cfg(windows)]
pub(crate) fn host_pipeline_for<'a>(this: This, bound: &host::TargetFormats) -> Option<&'a host::HostPipeline> {
    if this.is_null() {
        return None;
    }
    let p = &pipeline(this).host;
    if p.formats != *bound && host::formats_differ(&p.formats, bound) {
        return make::for_formats(p, bound);
    }
    make::ready(p)
}

/// Host pipelines queued and not made yet.
#[cfg(windows)]
pub(crate) fn making() -> u64 {
    make::waiting()
}

/// Draws and dispatches dropped since the last [`take_drops`], by reason
/// (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
static DROPS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Shader hashes as printed in the pipeline diagnostics.
#[cfg(all(windows, feature = "diagnostics"))]
fn parse_skip_hashes(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|hash| !hash.is_empty())
        .filter_map(|hash| {
            if hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                Some(hash.to_ascii_lowercase())
            } else {
                tracing::warn!(
                    hash,
                    "VICTORY_SKIP_PIPELINES expects 16-digit shader hashes"
                );
                None
            }
        })
        .collect()
}

/// The hashes skipped now: `VICTORY_SKIP_PIPELINES` at the start, and with
/// `VICTORY_SKIP_FILE=<path>` the hashes in that file (comma- or
/// line-separated, `#` starts a comment), read again twice a second by a
/// thread of its own, so passes can be left out and brought back while the
/// title runs.
#[cfg(all(windows, feature = "diagnostics"))]
static SKIP_LIVE: std::sync::RwLock<Vec<String>> = std::sync::RwLock::new(Vec::new());

#[cfg(all(windows, feature = "diagnostics"))]
fn skip_hashes_start() {
    static STARTED: OnceLock<()> = OnceLock::new();
    STARTED.get_or_init(|| {
        let fixed = parse_skip_hashes(&std::env::var("VICTORY_SKIP_PIPELINES").unwrap_or_default());
        *SKIP_LIVE.write().unwrap_or_else(|e| e.into_inner()) = fixed.clone();
        let Some(path) = std::env::var_os("VICTORY_SKIP_FILE") else {
            return;
        };
        tracing::info!(path = %std::path::Path::new(&path).display(), "VICTORY_SKIP_FILE: skipped shaders read again twice a second");
        let spawned = std::thread::Builder::new().name("victory-skip-file".into()).spawn(move || {
            let mut last = String::new();
            loop {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                if text != last {
                    let listed: String = text
                        .lines()
                        .map(|l| l.split('#').next().unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join(",");
                    let mut hashes = fixed.clone();
                    hashes.extend(parse_skip_hashes(&listed));
                    tracing::info!(?hashes, "VICTORY_SKIP_FILE: skipped shaders now");
                    *SKIP_LIVE.write().unwrap_or_else(|e| e.into_inner()) = hashes;
                    last = text;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
        if let Err(error) = spawned {
            tracing::warn!(%error, "VICTORY_SKIP_FILE: no thread to read it");
        }
    });
}

#[cfg(all(windows, feature = "diagnostics"))]
fn skipped_shader(p: &Pipeline) -> Option<&str> {
    skip_hashes_start();
    let hashes = SKIP_LIVE.read().unwrap_or_else(|e| e.into_inner());
    if hashes.is_empty() {
        return None;
    }
    p.shaders
        .iter()
        .find(|shader| hashes.contains(&shader.hash))
        .map(|shader| shader.hash.as_str())
}

#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn is_skipped(this: This) -> bool {
    !this.is_null() && skipped_shader(pipeline(this)).is_some()
}

/// Counts a draw or dispatch of `this` intentionally skipped or dropped
/// for want of a host pipeline (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_drop(this: This) {
    let why = if this.is_null() {
        Some("no pipeline set".to_owned())
    } else {
        let p = pipeline(this);
        skipped_shader(p)
            .map(|hash| format!("skipped shader {hash}"))
            .or_else(|| make::missing(&p.host))
    };
    if let Some(why) = why {
        note_why(why);
    }
}

/// Counts a draw or dispatch dropped for `why` (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn note_why(why: String) {
    crate::capture::op(0, || format!("DROPPED {why}"));
    let mut drops = DROPS.lock().unwrap_or_else(|e| e.into_inner());
    *drops.get_or_insert_with(HashMap::new).entry(why).or_default() += 1;
}

/// The drops counted since the last call, most first (diagnostics).
#[cfg(all(windows, feature = "diagnostics"))]
pub(crate) fn take_drops() -> Vec<(String, u64)> {
    let drops = DROPS.lock().unwrap_or_else(|e| e.into_inner()).take();
    let mut drops: Vec<(String, u64)> = drops.into_iter().flatten().collect();
    // Frame reports only show the first 40 reasons. Keep ties ordered so
    // a HashMap iteration order change cannot change which reasons appear.
    drops.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    drops
}

/// The stage's container, if it has one.
fn copy(stage: &'static str, code: &Bytecode) -> Option<Arc<Shader>> {
    if code.code.is_null() || code.size == 0 {
        return None;
    }
    // SAFETY: the title passes `size` bytes of shader code.
    Some(shader(stage, unsafe {
        std::slice::from_raw_parts(code.code, code.size)
    }))
}

fn hand_out(
    shaders: Vec<Arc<Shader>>,
    #[cfg(windows)] graphics: Option<Box<host::GraphicsState>>,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    tracing::trace!(?shaders, "pipeline state");
    #[cfg(windows)]
    let host = Arc::new(make::Pending::new(shaders.clone(), graphics));
    #[cfg(windows)]
    known::note(host.key(), &shaders, host.graphics.as_deref());
    #[cfg(windows)]
    make::early(&host);
    #[cfg(windows)]
    let builder = of_builder(&shaders);
    #[cfg(windows)]
    if builder {
        // Another stage: the group is looked at again at its next dispatch.
        let mut b = BUILDER.lock().unwrap_or_else(|e| e.into_inner());
        b.pipelines.push(host.clone());
        b.whole = false;
    }
    let pipeline = Box::new(Pipeline {
        object: Object::new(&FUNCTIONS),
        packet: [0; 8],
        #[cfg(windows)]
        host,
        #[cfg(windows)]
        builder,
        #[cfg(windows)]
        ray_only: shaders.iter().filter(|s| s.stage == "compute")
            .map(|s| for_rays(&s.container)).find(|k| *k != RayOnly::No).unwrap_or(RayOnly::No),
        #[cfg(windows)]
        limited: OnceLock::new(),
        shaders,
        bound: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(PIPELINE, pipeline, iid, &PIPELINE_IIDS, out)
}

/// Device method.
pub(crate) extern "system" fn create_graphics(
    _: This,
    desc: *const GraphicsHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let stages = GRAPHICS_STAGES.iter().zip(&desc.stages);
    let shaders = stages.filter_map(|(s, c)| copy(s, c)).collect();
    hand_out(
        shaders,
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method.
pub(crate) extern "system" fn create_compute(
    _: This,
    desc: *const ComputeHead,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    hand_out(
        copy("compute", &desc.stage).into_iter().collect(),
        #[cfg(windows)]
        None,
        iid,
        out,
    )
}

/// Device method 0x1f0: the plain compute description plus console
/// extensions `(desc, extension count, extensions, iid, out)`.
/// shortcut: the extensions (console shader settings) are ignored, as is
/// the rest of the description.
pub(crate) extern "system" fn create_compute_x(
    this: This,
    desc: *const ComputeHead,
    _extensions: u32,
    _extended: *const u8,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    create_compute(this, desc, iid, out)
}

/// A pipeline described as a stream: its size and the subobjects, each a
/// type then its data, padded to 8 bytes.
#[repr(C)]
pub(crate) struct StreamDesc {
    size: usize,
    stream: *const u8,
}

/// A subobject type's size (type included), and the stage it is if it is a
/// shader. The console numbers amplification and mesh shaders 23 and 24
/// (PC: 24 and 25); its own types from 25 on are not sized yet.
fn subobject(kind: u32) -> Option<(usize, Option<&'static str>)> {
    let stage = |name| Some((24, Some(name)));
    match kind {
        1 => stage("vertex"),
        2 => stage("pixel"),
        3 => stage("domain"),
        4 => stage("hull"),
        5 => stage("geometry"),
        6 => stage("compute"),
        23 => stage("amplification"),
        24 => stage("mesh"),
        0 => Some((16, None)),
        12 | 19 => Some((24, None)),
        7 | 15 => Some((40, None)),
        8 => Some((336, None)),
        10 => Some((48, None)),
        11 => Some((56, None)),
        17 => Some((16, None)),
        21 => Some((64, None)),
        22 => Some((32, None)),
        9 | 13 | 14 | 16 | 18 | 20 => Some((8, None)),
        _ => None,
    }
}

/// Device method: a pipeline from a stream; the shaders are kept, and the
/// graphics state for the host pipeline.
pub(crate) extern "system" fn create_stream(
    _: This,
    desc: *const StreamDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    if desc.stream.is_null() {
        return E_INVALIDARG;
    }
    let mut shaders = Vec::new();
    #[cfg(windows)]
    let mut graphics = host::GraphicsState::default();
    let mut at = 0;
    while at + 8 <= desc.size {
        // SAFETY: inside the stream the title passes.
        let kind = unsafe { desc.stream.add(at).cast::<u32>().read_unaligned() };
        let Some((size, stage)) = subobject(kind) else {
            tracing::warn!(
                kind,
                at,
                "pipeline subobject of unknown size; the rest is ignored"
            );
            break;
        };
        if let Some(stage) = stage {
            // SAFETY: a shader subobject has its bytecode at +8.
            let code = unsafe { &*desc.stream.add(at + 8).cast::<Bytecode>() };
            shaders.extend(copy(stage, code));
        }
        #[cfg(windows)]
        // SAFETY: a whole subobject of this kind lies at `at`.
        unsafe {
            graphics.read(kind, desc.stream.add(at))
        };
        at += size;
    }
    hand_out(
        shaders,
        #[cfg(windows)]
        Some(Box::new(graphics)),
        iid,
        out,
    )
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &PIPELINE_IIDS).then_some(this);
    object::answer(PIPELINE, iid, found, out)
}
extern "system" fn release(this: This) -> u32 {
    object::release_boxed::<Pipeline>(this)
}

/// IUnknown 3, object 4, device child 1, pipeline 3.
static FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<PIPELINE, 24>());
    f[0] = query as *const ();
    f[2] = release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    Table(f)
};

#[cfg(windows)]
pub(crate) mod host;
#[cfg(windows)]
pub mod known;
#[cfg(windows)]
mod library;
#[cfg(windows)]
mod make;
#[cfg(windows)]
pub(crate) mod leave_out;

/// Lets the pipeline library's mapped file go from memory when no pipeline
/// has loaded for a while (`library::trim`); called by the host's sweep.
#[cfg(windows)]
pub(crate) fn trim_library() {
    library::trim();
}

/// The pipeline library's part of the report when the host device is
/// removed (`library::removal_note`).
#[cfg(windows)]
pub(crate) fn library_removal_note() -> String {
    library::removal_note()
}

/// Keeps compiled host pipelines, and the list of title pipelines to start
/// early, in `dir` (a folder of the cache) across runs.
#[cfg(windows)]
pub fn use_pipeline_cache(dir: std::path::PathBuf) {
    library::use_pipeline_cache(dir);
}

/// Saves the pipeline cache now if anything was added (at the end of a run).
#[cfg(windows)]
pub fn save_pipeline_cache() {
    library::save(true);
}

#[cfg(test)]
mod tests {
    #[cfg(all(windows, feature = "diagnostics"))]
    #[test]
    fn skip_hashes_accepts_full_hashes_only() {
        assert!(super::parse_skip_hashes(" , ").is_empty());
        assert_eq!(
            super::parse_skip_hashes(" 0123456789ABCDEF, 0123456789abcde, xyz, 0011223344556677,"),
            ["0123456789abcdef", "0011223344556677"]
        );
    }

    use super::*;
    use crate::object::{S_OK, slot};

    #[cfg(windows)]
    #[test]
    fn thread_limited_twins_keep_identity_and_their_own_translation() {
        let translated = |byte| Translated {
            host: victory_shader::emit::HostShader {
                stage: victory_shader::HwStage::Cs,
                dxil: vec![byte],
                user_data: Vec::new(),
                samplers: Vec::new(),
                static_samplers: Vec::new(),
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                root_indexed_views: Vec::new(),
                half_views: Vec::new(),
            },
            threads: Some([64, 1, 1]),
            used: Vec::new(),
            stores: true,
            stores_by_address: false,
            picks: Default::default(),
        };
        let plain = Shader::with_translation("compute", b"thread-limited twin test", translated(1));
        let twin = plain.thread_limited();
        assert!(!Arc::ptr_eq(&plain, &twin));
        assert!(Arc::ptr_eq(&twin, &plain.thread_limited()));
        assert!(Arc::ptr_eq(&twin, &twin.thread_limited()));
        assert!(!plain.thread_limited && twin.thread_limited);
        assert_eq!((plain.stage, &plain.hash, &plain.container), (twin.stage, &twin.hash, &twin.container));
        assert_eq!(plain.ambient, twin.ambient);
        assert_eq!(plain.shades_hits, twin.shades_hits);
        assert_eq!(plain.feeds_hits, twin.feeds_hits);
        assert!(twin.translated.get().is_none());
        assert!(twin.translated.set(Some(translated(2))).is_ok());
        assert_eq!(plain.translated().unwrap().host.dxil, [1]);
        assert_eq!(twin.translated().unwrap().host.dxil, [2]);
        assert_eq!(twin.translated().unwrap().threads, plain.translated().unwrap().threads);
    }

    /// Which stores give title-memory copies as written: a vector store
    /// through a buffer descriptor does not; flat, global and scalar-memory
    /// stores do, the scalar buffer forms too (kept conservative: their
    /// descriptor may alias title memory). Each case starts with an
    /// `s_load_dword` by address, which stores nothing.
    /// (fxceless/victory-fork #916, SpaghettiMaster545, verbatim.)
    #[cfg(windows)]
    #[test]
    fn only_stores_that_can_take_an_address_count_as_address_stores() {
        use victory_shader::native::{ComputeIo, HwStage, NativeProgram, StageIo};
        let program = |store: [u32; 2]| {
            let words = [0xF400_0202, 0xFA00_0000, store[0], store[1], 0xBF81_0000];
            NativeProgram {
                stage: HwStage::Cs,
                wave64: false,
                vgprs: 8,
                layout: vec![],
                used: vec![],
                io: StageIo::Cs(ComputeIo {
                    rsrc2: 0,
                    threads: [1, 1, 1],
                }),
                code: words.iter().flat_map(|w| w.to_le_bytes()).collect(),
            }
        };
        for (store, name, by_address) in [
            ([0xE070_1000, 0x8001_0100], "buffer_store_dword", false),
            ([0xF440_0202, 0xFA00_0000], "s_store_dword", true),
            ([0xF460_0202, 0xFA00_0000], "s_buffer_store_dword", true),
            ([0xDC70_8000, 0x007D_0200], "global_store_dword", true),
            ([0xF400_0202, 0xFA00_0000], "s_load_dword", false),
        ] {
            let p = program(store);
            let code = victory_shader::gfx10::decode(&p.code).unwrap();
            assert_eq!(code[1].name(), Some(name));
            assert!(stores(&p) || !by_address, "{name}");
            assert_eq!(stores_by_address(&p), by_address, "{name}");
        }
    }

    fn shaders(p: This) -> Vec<(&'static str, Vec<u8>)> {
        pipeline(p)
            .shaders
            .iter()
            .map(|s| (s.stage, s.container.clone()))
            .collect()
    }

    #[test]
    fn pipelines_keep_their_shaders() {
        let (vs, ps) = ([1u8, 2, 3], [4u8; 5]);
        let none = || Bytecode {
            code: std::ptr::null(),
            size: 0,
        };
        let desc = GraphicsHead {
            root: std::ptr::null(),
            stages: [
                Bytecode {
                    code: vs.as_ptr(),
                    size: vs.len(),
                },
                Bytecode {
                    code: ps.as_ptr(),
                    size: ps.len(),
                },
                none(),
                none(),
                none(),
            ],
        };
        let mut p = std::ptr::null();
        assert_eq!(
            create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p),
            S_OK
        );
        assert_eq!(
            shaders(p),
            [("vertex", vs.to_vec()), ("pixel", ps.to_vec())]
        );
        // A second pipeline with the same pixel shader shares its container.
        let mut q = std::ptr::null();
        create_graphics(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut q);
        assert!(Arc::ptr_eq(
            &pipeline(p).shaders[1],
            &pipeline(q).shaders[1]
        ));
        assert_eq!(slot::<extern "system" fn(This) -> u32>(p, 0x10)(p), 0);
    }

    /// The stream layout the title builds (title+0x86f090): root
    /// signature, five shader slots (the first a mesh shader), blend, sample
    /// mask, rasterizer, depth-stencil 1, sample description, input layout,
    /// topology, render target and depth formats: 0x2b0 bytes.
    #[test]
    fn streams_yield_their_shaders() {
        let (ms, ps) = ([9u8; 7], [4u8; 5]);
        let mut stream = vec![0u8; 0x2b0];
        let mut put = |at: usize, v: u64| stream[at..at + 8].copy_from_slice(&v.to_le_bytes());
        for (at, kind) in [
            (0x10, 24),
            (0x28, 2),
            (0x40, 3),
            (0x58, 4),
            (0x70, 5),
            (0x88, 8),
            (0x1d8, 9),
            (0x1e0, 10),
            (0x210, 21),
            (0x250, 17),
            (0x260, 12),
            (0x278, 14),
            (0x280, 15),
            (0x2a8, 16),
        ] {
            put(at, kind);
        }
        put(0x18, ms.as_ptr() as u64);
        put(0x20, ms.len() as u64);
        put(0x30, ps.as_ptr() as u64);
        put(0x38, ps.len() as u64);
        // Topology type 3 (triangles), one render target of format 28.
        put(0x278, 14 | 3 << 32);
        put(0x280, 15 | 28 << 32);
        put(0x2a0, 1 << 32);
        let desc = StreamDesc {
            size: stream.len(),
            stream: stream.as_ptr(),
        };
        let mut p = std::ptr::null();
        let hr = create_stream(std::ptr::null(), &desc, &PIPELINE_IIDS[0], &mut p);
        assert_eq!(hr, S_OK);
        assert_eq!(shaders(p), [("mesh", ms.to_vec()), ("pixel", ps.to_vec())]);
        #[cfg(windows)]
        {
            let g = pipeline(p).host.graphics.as_deref().unwrap();
            assert_eq!(g.topology.0, 3);
            assert_eq!(
                (g.targets.NumRenderTargets, g.targets.RTFormats[0].0),
                (1, 28)
            );
        }
    }
}
