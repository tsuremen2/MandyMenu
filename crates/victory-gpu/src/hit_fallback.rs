//! A fallback for the ray-tracing hits nobody shades.
//!
//! With the structure builder off, the title's hit-shading programs
//! (`CS_RaytracingResolve_*`, one per material and pass, about 1,000) are left
//! out ([`crate::pipeline::left_out`]): some 460 indirect dispatches a frame
//! are dropped. Their trace programs still report hits and bin those rays by
//! material for them, so every ray that hit something keeps what its pixel's
//! (or probe's) output held before: on the water, dark blocks where the shore
//! and boats would be reflected, changing each frame.
//!
//! The chain, for the reflections (`sr_tracing`, from the programs' native
//! code; `victory shader-info --disasm`):
//! - `CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar` traces each
//!   ray (`image_bvh64_intersect_ray`, unrolled traversal), takes a hit that
//!   is visible on screen from the screen's light, and bins the others by
//!   material (two `buffer_atomic_add` counters, ray lists of pixels packed
//!   `x | y << 16`);
//! - `CS_RayMiss` shades the rays that hit nothing (the sky probe; alpha 0)
//!   into the reflection image at their pixel; each material's
//!   `CS_RaytracingResolve` would shade its bin into the same image (the
//!   2-D `image_store` at their table's dword 168), read the same way:
//!   bin by group Y, count, offset, pixel;
//! - `sr_denoising` (`CS_SpatialFilter`, `CS_TemporalResolve2_Water`,
//!   `CS_BilateralBlur`, `CS_UpdateHistory`) filter and keep that image; the
//!   lighting reads it.
//!
//! The screen probes (`CS_ScreenProbes_TraceRays_*_ShaderBinning`) and the
//! probe gathers (`CS_*_GatherVBuffer`) feed other variants of the same
//! resolve programs (into probe buffers and a 3-D image).
//!
//! The fallback, `VICTORY_RT_HIT_FALLBACK`: the trace programs are translated
//! to read a host word ([`victory_shader::emit::USER_RT_MISS`]) that makes
//! every node test miss; set, traversal ends at its first node and every ray
//! goes the title's own miss path, which is translated and runs. All the
//! trace's outputs (hit distance, binning counters, the images the denoiser
//! reads) are then the title's own for a miss. The resolves get empty bins.
//! - unset or `0`: off (the title's traces as before);
//! - `1` (or `reflect`): the reflection traces (`CS_RaytraceVBuffer_*`);
//! - `all`: those and the probes' traces and gathers.
//!
//! Flippable (`VICTORY_FLIP=rt_hit_fallback`): the word is set at every bind.
//! Side B with the variable unset is `reflect`. Never while the hits are
//! shaded (`VICTORY_RT_RESOLVE=1`, `VICTORY_BVH_BUILDER=1`).
//!
//! shortcut: a miss shows the sky where the shore or a boat would be
//! reflected (as everywhere else on the water without structures); hits that
//! the trace would take from the screen are lost with the others.

use std::sync::OnceLock;

/// Which traces a program is: whose hits the left-out programs would shade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Feed {
    /// The reflections' trace (`sr_tracing`).
    Reflect,
    /// The screen probes' traces and the probe caches' gathers.
    Probes,
    /// Shadow traces (distant, checkerboard, irradiance-cache, laser and
    /// `sr_tracing` shadows). Nothing shades their hits, but with the
    /// builder off they trace a structure never built: what they found was
    /// left-over memory, blocky shadows in tiles (2026-11-26). A miss is
    /// "nothing in the way"; the shadow maps stay.
    Shadows,
}

/// The program `container` names, by its name in the container (compute
/// programs only).
pub(crate) fn feed(stage: &str, container: &[u8]) -> Option<Feed> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if stage != "compute" || crate::pipeline::shades_hits(container) {
        return None;
    }
    if has(b"CS_RaytraceVBuffer_") {
        Some(Feed::Reflect)
    } else if has(b"CS_ScreenProbes_TraceRays_") || has(b"GatherVBuffer") || has(b"GatherAlphaVBuffer") {
        Some(Feed::Probes)
    } else if has(b"ShadowTrace") || has(b"TraceShadowRays") || has(b"RaytraceShadows") || has(b"ShadowRaytracing") {
        Some(Feed::Shadows)
    } else {
        None
    }
}

/// What `VICTORY_RT_HIT_FALLBACK` covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scope {
    Off,
    Reflect,
    All,
}

pub(crate) fn parse(value: Option<&str>) -> Scope {
    match value.map(str::trim) {
        Some("1" | "reflect" | "on") => Scope::Reflect,
        Some("all") => Scope::All,
        _ => Scope::Off,
    }
}

fn env_scope() -> Scope {
    static SCOPE: OnceLock<Scope> = OnceLock::new();
    *SCOPE.get_or_init(|| {
        let value = std::env::var("VICTORY_RT_HIT_FALLBACK").ok();
        let scope = parse(value.as_deref());
        if value.is_some_and(|v| scope == Scope::Off && !matches!(v.trim(), "" | "0" | "off")) {
            tracing::warn!("VICTORY_RT_HIT_FALLBACK: 0, 1 (reflect) or all; taken as 0");
        }
        if scope != Scope::Off {
            tracing::info!(?scope, "ray-tracing hits nobody shades are misses (VICTORY_RT_HIT_FALLBACK)");
        }
        scope
    })
}

/// The scope in force: the variable's, unless `VICTORY_FLIP` overrides it
/// (side B with the variable unset: [`Scope::Reflect`]). Not cached.
fn scope() -> Scope {
    let env = env_scope();
    if !victory_core::flip::RT_HIT_FALLBACK.on(env != Scope::Off) {
        Scope::Off
    } else if env == Scope::Off {
        Scope::Reflect
    } else {
        env
    }
}

/// Whether a program that traces for `feed` is to miss, in `scope`, with
/// the hits shaded or not.
pub(crate) fn misses(scope: Scope, hits_shaded: bool, feed: Option<Feed>) -> bool {
    !hits_shaded
        && match (scope, feed) {
            (_, None) | (Scope::Off, _) => false,
            (Scope::All, Some(_)) | (Scope::Reflect, Some(Feed::Reflect)) => true,
            (Scope::Reflect, Some(Feed::Probes | Feed::Shadows)) => false,
        }
}

/// Producers shared by reflections, probes and shadows can be omitted only
/// when every feed misses. `1`/`reflect` is insufficient; use the live scope
/// so flipping RT_HIT_FALLBACK off also brings those producers back.
pub(crate) fn all_rays_miss() -> bool {
    misses(scope(), crate::pipeline::hits_shaded(), Some(Feed::Probes))
}

/// The host word [`victory_shader::emit::USER_RT_MISS`] of a bind of a
/// program that traces for `feed`.
#[cfg(windows)]
pub(crate) fn rays_miss(feed: Option<Feed>) -> bool {
    let on = feed.is_some() && misses(scope(), crate::pipeline::hits_shaded(), feed);
    if on {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::info!(?feed, "a trace program's rays all miss (VICTORY_RT_HIT_FALLBACK)"));
    }
    on
}

/// `VICTORY_HIT_DROP_LOG=1` (diagnostics): each dropped hit-shading or
/// structure-builder program is logged once, with its dispatch and views.
#[cfg(feature = "diagnostics")]
pub(crate) fn drop_log() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HIT_DROP_LOG").is_some_and(|v| v == "1"))
}

/// Whether the dropped program `hash` is logged now: the first time only.
#[cfg(feature = "diagnostics")]
pub(crate) fn first_drop(hash: &str) -> bool {
    use std::collections::HashSet;
    use std::sync::Mutex;
    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SEEN.get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(hash.to_owned())
}

/// The dwords of an indirect dispatch's arguments as the CPU's copy of
/// title memory holds them (`words` read at the arguments, and the count's
/// dword if there is one), for the drop log.
#[cfg(feature = "diagnostics")]
pub(crate) fn args_text(stride: u32, max: u32, words: &[u32], count: Option<u32>) -> String {
    use std::fmt::Write;
    let mut text = format!("stride {stride} max {max}");
    match count {
        Some(c) => {
            let _ = write!(text, " count {c}");
        }
        None => text.push_str(" no count buffer"),
    }
    let per = (stride / 4).max(1) as usize;
    for (n, record) in words.chunks(per).enumerate() {
        // A dispatch's three group counts first, then what the stride adds.
        let _ = write!(text, " [{n}: {:?}]", record);
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_switch_reads_off_reflect_and_all() {
        assert_eq!(parse(None), Scope::Off);
        assert_eq!(parse(Some("")), Scope::Off);
        assert_eq!(parse(Some("0")), Scope::Off);
        assert_eq!(parse(Some("off")), Scope::Off);
        assert_eq!(parse(Some("1")), Scope::Reflect);
        assert_eq!(parse(Some("reflect")), Scope::Reflect);
        assert_eq!(parse(Some(" all ")), Scope::All);
        assert_eq!(parse(Some("2")), Scope::Off);
    }

    #[cfg(windows)]
    #[test]
    fn programs_are_known_by_their_names() {
        let c = "compute";
        let name = |n: &str| format!("..sr_tracing:{n}_ca043b62_Wrapped..").into_bytes();
        assert_eq!(feed(c, &name("CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar")), Some(Feed::Reflect));
        assert_eq!(feed(c, &name("CS_RaytraceVBuffer_ShaderBinning")), Some(Feed::Reflect));
        assert_eq!(
            feed(c, &name("CS_ScreenProbes_TraceRays_RayBinning_BVH_Mixed_ShaderBinning_WithFar")),
            Some(Feed::Probes)
        );
        assert_eq!(feed(c, &name("CS_IrradianceCache_GatherVBuffer_WithFar")), Some(Feed::Probes));
        assert_eq!(feed(c, &name("CS_GatherAlphaVBuffer")), Some(Feed::Probes));
        assert_eq!(feed(c, &name("CS_RTDistantShadowTrace32_Tiled")), Some(Feed::Shadows));
        assert_eq!(feed(c, &name("CS_TraceShadowRays_Checkerboard")), Some(Feed::Shadows));
        assert_eq!(feed(c, &name("CS_RaytraceShadows_Mixed")), Some(Feed::Shadows));
        assert_eq!(feed(c, &name("CS_LaserLightShadowRaytracing")), Some(Feed::Shadows));
        assert_eq!(feed(c, &name("CS_IrradianceCache_ShadowTrace_WithFar")), Some(Feed::Shadows));
        // Not traces: the miss path, the resolves, the screen-space resolve.
        // (Shadow traces are now `Feed::Shadows`: with the builder off they
        // trace a structure never built.)
        assert_eq!(feed(c, &name("CS_RayMiss")), None);
        assert_eq!(feed(c, &name("CS_ResolveScreenSpace")), None);
        assert_eq!(feed(c, b"..billboard_nobump:CS_RaytracingResolve_a56bfb9c_Wrapped.."), None);
        assert_eq!(feed("pixel", &name("CS_RaytraceVBuffer_ShaderBinning")), None);
    }

    #[test]
    fn which_programs_miss() {
        let feeds = [None, Some(Feed::Reflect), Some(Feed::Probes)];
        for feed in feeds {
            assert!(!misses(Scope::Off, false, feed));
            // Shaded hits are never thrown away.
            assert!(!misses(Scope::All, true, feed));
            assert!(!misses(Scope::Reflect, true, feed));
        }
        assert!(misses(Scope::Reflect, false, Some(Feed::Reflect)));
        assert!(!misses(Scope::Reflect, false, Some(Feed::Probes)));
        assert!(!misses(Scope::Reflect, false, None));
        assert!(misses(Scope::All, false, Some(Feed::Reflect)));
        assert!(misses(Scope::All, false, Some(Feed::Probes)));
        assert!(!misses(Scope::All, false, None));
    }

    /// The flip overrides the variable both ways; side B without the
    /// variable is the reflections' scope. (The variable is unset in tests.)
    #[test]
    fn the_flip_turns_it_on_and_off() {
        use victory_core::flip::{RT_HIT_FALLBACK, Side};
        let _one = crate::flip::tests::Restore::new(vec![&RT_HIT_FALLBACK]);
        assert_eq!(env_scope(), Scope::Off);
        RT_HIT_FALLBACK.set(Side::B);
        assert_eq!(scope(), Scope::Reflect);
        RT_HIT_FALLBACK.set(Side::A);
        assert_eq!(scope(), Scope::Off);
        RT_HIT_FALLBACK.set(Side::Env);
        assert_eq!(scope(), Scope::Off);
        // The host word follows: never for a program that is not a trace.
        RT_HIT_FALLBACK.set(Side::B);
        assert!(!rays_miss(None));
        assert_eq!(rays_miss(Some(Feed::Reflect)), !crate::pipeline::hits_shaded());
        assert!(!rays_miss(Some(Feed::Probes)));
    }

    #[cfg(feature = "diagnostics")]
    #[test]
    fn indirect_arguments_are_listed_by_record() {
        assert_eq!(
            args_text(12, 2, &[3, 1, 1, 0, 4, 1], Some(1)),
            "stride 12 max 2 count 1 [0: [3, 1, 1]] [1: [0, 4, 1]]"
        );
        assert_eq!(args_text(16, 1, &[1, 2, 3, 9], None), "stride 16 max 1 no count buffer [0: [1, 2, 3, 9]]");
    }
}
