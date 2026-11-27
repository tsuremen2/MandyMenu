//! A stand-in for the indirect light the title traces rays for.
//!
//! With the ray-tracing structure builder off (`crate::pipeline::builder_runs`)
//! the title's rays find nothing. Its program that resolves the diffuse light
//! of its screen probes (`CS_ScreenProbes_TemporalResolve_*`) then leaves the
//! sky's light outdoors, nothing indoors (walls are black where no lamp or
//! sun reaches) and, in blocks of the picture's tiles, what the probes'
//! memory held. Right after that program the light is raised to an estimate
//! and bounded by a multiple of it.
//!
//! That a stand-in can be put there, and in which of the program's images,
//! is beloooo's find (VIctory-Belobug-AMD, 06031237, 4f45ab88, cd9f78ce,
//! GPL-3.0-or-later), which puts a constant there, shaded in creases from the
//! scene's depth. The estimate here is worked out from the frame instead, so
//! it follows the hour, the room and its lamps by itself: the light the
//! visible surfaces send out (the title keeps it for its own screen traces:
//! `CS_CacheScreenSpaceRadiance`, the frame before) is averaged in 64x36
//! cells, and every point gets the mean of the cells weighted by the share of
//! its surroundings they cover, as a directional value (first-order harmonics
//! at 160x90 points, taken between them by depth).
//!
//! What it assumes: what is not on screen sends out what is (with a slow
//! mean of the last seconds, so that turning into a dark corner is not black
//! at once). No occlusion but the creases'.
//!
//! `VICTORY_AMBIENT`:
//! - unset or `0`/`off`: the title's own output.
//! - a number: that share of the estimate (1: all of it).
//! - `constant:<level>`: the constant, as beloooo's fork has it. It follows
//!   the title's sky dome (`VICTORY_AMBIENT_SKY`, on unless `off`): level
//!   and colour from the dome's mean. Until the title has drawn the dome, and
//!   with `VICTORY_AMBIENT_SKY=off`, it is `level` coloured
//!   `VICTORY_AMBIENT_TINT=r,g,b` (warm white).
//! - `sky`: `constant:0.6` (beloooo's default level).
//!
//! `VICTORY_AMBIENT_SHADE=<strength>,<radius in metres>[,<near>,<tan>]` sets
//! the creases (the near plane's distance and the tangent of half the
//! vertical field of view are guesses the picture is not sensitive to).
//! `VICTORY_AMBIENT_LEFT=<multiple>` bounds what the program left by a
//! multiple of the estimate (4; 0 keeps none of it, as the constant does).
//! With `VICTORY_AMBIENT_FILE=<file>` (diagnostics builds) the file's numbers
//! are read again twice a second, to tune by eye in a running game:
//! `level r g b [strength radius near tan]` (and the constant no longer
//! follows the sky), or `gain least [power] [strength radius near tan]`
//! for the sky's.
//!
//! Without rays the title's reflections are the sky's, unoccluded, on every
//! glossy surface (indoors a wooden floor and the counters wore a white
//! glaze five to ten times brighter than the room, beloooo's runs ciel1 and
//! refl1). `VICTORY_AMBIENT_REFLECT=<part>` holds them, after the program
//! that writes them last (`CS_UpdateHistory`), to that part of the light
//! around (0.5 in beloooo's fork; off here unless set); the ambient file's
//! ninth and tenth numbers set it and a least part live.
//!
//! `VICTORY_AMBIENT_REFLECT_PROUD=1` selects Proudnoob4 ae861b4ca's clamp
//! for estimate mode: cap by the larger of local and global ambient luminance,
//! with no reflection floor. `VICTORY_AMBIENT_REFLECT` still sets its strength.
//! Default off; constant mode and the live controls retain their existing behavior.
//!
//! The air of a room is lit by the same probes: without rays they hold the
//! sky's light indoors too, a brown veil at sunset. `VICTORY_AMBIENT_AIR`
//! bounds what the air scatters by a multiple of the light around.

use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::core::s;

use crate::host::{HostList, host};

/// Programs of the title the stand-in follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Role {
    /// Draws the sky as the title reflects it (a pixel shader): the
    /// constant follows the dome it draws.
    Sky,
    /// Resolves the diffuse light.
    Resolve,
    /// Keeps the light visible surfaces send out.
    Radiance,
    /// Adds the lamps' light to what the air scatters (the last program
    /// that writes that volume before it is summed up along the view).
    Air,
    /// Writes the title's reflections for the last time in a frame.
    Reflect,
}

/// The program's part in this, by its name in the container and its stage.
pub(crate) fn role(stage: &str, container: &[u8]) -> Option<Role> {
    let has = |name: &[u8]| container.windows(name.len()).any(|w| w == name);
    if stage == "pixel" {
        return has(SKY).then_some(Role::Sky);
    }
    if stage != "compute" {
        return None;
    }
    if has(b"CS_ScreenProbes_TemporalResolve") {
        Some(Role::Resolve)
    } else if has(b"CS_CacheScreenSpaceRadiance") {
        Some(Role::Radiance)
    } else if has(b"CS_AccumulateLocalLightInscatteringVolume") {
        Some(Role::Air)
    } else if has(REFLECTED) {
        Some(Role::Reflect)
    } else {
        None
    }
}

/// Where the resolve writes the diffuse light (R9G9B9E5 as 32-bit integers)
/// and reads the scene's depth, and where the other writes the light of
/// visible surfaces: root parameter and place in its table, in dwords.
pub(crate) const LIGHT: (u8, u32) = (1, 176);
pub(crate) const DEPTH: (u8, u32) = (0, 464);
pub(crate) const RADIANCE: (u8, u32) = (1, 16);
/// Where the light the air scatters is.
pub(crate) const AIR: (u8, u32) = (1, 32);

/// The program that writes the title's reflections for the last time in a
/// frame, by the start of its name, and where it writes them (R9G9B9E5 as
/// 32-bit integers). The lighting programs read that image next.
pub(crate) const REFLECTED: &[u8] = b"CS_UpdateHistory";
pub(crate) const REFLECTIONS: (u8, u32) = (1, 40);

/// The most a reflection may hold, as a part of the light around:
/// `VICTORY_AMBIENT_REFLECT=<part>` (unset or 0 leaves the title's
/// reflections alone); the file's ninth number sets it live.
/// shortcut: stands in for what the title's traced reflections would see.
static HELD: Mutex<Option<f32>> = Mutex::new(None);

/// The least a reflection holds, as a part of the light around: the file's
/// tenth number (0 leaves dark reflections dark).
/// shortcut: without rays, what should mirror the sky (still water) sees
/// nothing and is black; this gives it a part of the ambient light instead.
static LEAST: Mutex<f32> = Mutex::new(0.0);

fn held() -> f32 {
    if let Some(live) = *HELD.lock().unwrap_or_else(|e| e.into_inner()) {
        return live;
    }
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        std::env::var("VICTORY_AMBIENT_REFLECT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .filter(|k: &f32| k.is_finite() && *k >= 0.0)
            .unwrap_or(0.0)
    })
}

/// Whether the stand-in has something to do after a program of `role`.
pub(crate) fn wanted(role: Role) -> bool {
    match role {
        Role::Reflect => held() > 0.0,
        Role::Sky => false,
        _ => true,
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Set {
    Off,
    Estimate(f32),
    Constant(f32),
}

fn parse(set: &str) -> Set {
    let set = set.trim();
    if set == "sky" {
        return Set::Constant(0.6);
    }
    let number = |t: &str| t.trim().parse::<f32>().ok().filter(|v| v.is_finite() && *v > 0.0);
    match set.strip_prefix("constant:") {
        Some(level) => number(level).map_or(Set::Off, Set::Constant),
        None => number(set).map_or(Set::Off, Set::Estimate),
    }
}

fn set() -> Set {
    static SET: OnceLock<Set> = OnceLock::new();
    *SET.get_or_init(|| parse(&std::env::var("VICTORY_AMBIENT").unwrap_or_default()))
}

/// Whether the stand-in is on: set, and the title's rays find nothing.
pub(crate) fn on() -> bool {
    set() != Set::Off && !crate::pipeline::builder_runs()
}

/// The most the air scatters, as a multiple of the light around
/// (`VICTORY_AMBIENT_AIR=<multiple>`; unset or 0: what the title has).
fn air() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_AIR").unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v > 0.0).unwrap_or(0.0)
    })
}

/// The program that draws the sky as the title reflects it, by the start of
/// its name: a small image of the whole sky, in the light's own units.
pub(crate) const SKY: &[u8] = b"ps_sky_paraboloid_reflection";

/// The sky dome that program last drew into: the host copy, held, since
/// the title's object may go at any time.
///
/// The program draws twice a frame, on two lists recorded at once: the dome
/// (128x128, R16G16B16A16_FLOAT) and another image of the sky (R11G11B10).
/// Following whichever was recorded last made the light jump between the
/// two, three times apart, from frame to frame (beloooo's run don1).
static SKY_IMAGE: Mutex<Option<std::sync::Arc<crate::resource::HostTexture>>> = Mutex::new(None);

/// Whether the title's sky draws are looked at: the constant is set, which
/// may follow the sky. One load.
pub(crate) fn watches_sky() -> bool {
    matches!(set(), Set::Constant(_))
}

/// The title's sky program drew into `image`.
pub(crate) fn sky_drawn(image: usize) {
    if follow().is_none() || crate::pipeline::builder_runs() {
        return;
    }
    let Some(copy) = crate::resource::host_copy(image as crate::object::This) else { return };
    // SAFETY: a live resource.
    let d = unsafe { copy.texture.GetDesc() };
    if d.Format != windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT
        || d.Dimension != D3D12_RESOURCE_DIMENSION_TEXTURE2D
    {
        return;
    }
    let mut held = SKY_IMAGE.lock().unwrap_or_else(|e| e.into_inner());
    if !held.as_ref().is_some_and(|h| std::sync::Arc::ptr_eq(h, &copy)) {
        *held = Some(copy);
    }
}

/// The constant follows the sky: its level and colour are the sky dome's
/// mean times a gain, over a least bluish level. Hand-set levels that looked
/// right were 0.07 at night, 0.3 at dusk and 1.4 at noon (beloooo's runs
/// lum1, pr1, av1), with sky means of 0.001 at night and 0.65 at dawn; one
/// level for all hours either drowned the title's own shadows or left what
/// the sun does not reach black. On unless `VICTORY_AMBIENT_SKY=off`;
/// `gain,least,power` sets it; the file's two or three numbers (six or
/// seven with the shading's) do so in a running game.
/// shortcut: the sky's mean stands in for the light the title's traced
/// probes would gather; indoors it is the sky's too.
static FOLLOW: Mutex<Option<Option<[f32; 3]>>> = Mutex::new(None);

/// Gain, least level and power: the level is `gain * mean^power + least`.
/// The power is under one because the title's exposure follows the light.
fn follow() -> Option<[f32; 3]> {
    if let Some(live) = *FOLLOW.lock().unwrap_or_else(|e| e.into_inner()) {
        return live;
    }
    static SET: OnceLock<Option<[f32; 3]>> = OnceLock::new();
    *SET.get_or_init(|| {
        let set = std::env::var("VICTORY_AMBIENT_SKY").unwrap_or_default();
        if matches!(set.trim(), "off" | "0") {
            return None;
        }
        let mut follow = [0.36, 0.05, 0.4];
        for (to, v) in follow.iter_mut().zip(set.split(',')) {
            if let Ok(v) = v.trim().parse() {
                *to = v;
            }
        }
        Some(follow)
    })
}

/// Strength and radius of the creases' shade, the near plane's distance
/// and the tangent of half the vertical field of view; the file's numbers
/// after its first four replace them.
fn shade() -> [f32; 4] {
    if let Some(live) = *SHADE.lock().unwrap_or_else(|e| e.into_inner()) {
        return live;
    }
    static SET: OnceLock<[f32; 4]> = OnceLock::new();
    *SET.get_or_init(|| {
        let mut shade = [1.0, 0.6, 0.1, 0.45];
        let set = std::env::var("VICTORY_AMBIENT_SHADE").unwrap_or_default();
        for (to, v) in shade.iter_mut().zip(set.split(',')) {
            if let Ok(v) = v.trim().parse() {
                *to = v;
            }
        }
        shade
    })
}

/// The shading last read from `VICTORY_AMBIENT_FILE`, if any.
static SHADE: Mutex<Option<[f32; 4]>> = Mutex::new(None);

/// The constant's colour: warm white, or what `VICTORY_AMBIENT_TINT=r,g,b`
/// gives, or the file's.
fn tint() -> [f32; 3] {
    if let Some((_, tint)) = *LIVE.lock().unwrap_or_else(|e| e.into_inner()) {
        return tint;
    }
    static SET: OnceLock<[f32; 3]> = OnceLock::new();
    *SET.get_or_init(|| {
        let set: Vec<f32> = std::env::var("VICTORY_AMBIENT_TINT")
            .unwrap_or_default()
            .split(',')
            .filter_map(|v| v.trim().parse().ok())
            .collect();
        match set[..] {
            [r, g, b] => [r, g, b],
            _ => [1.0, 0.98, 0.94],
        }
    })
}

/// The most of what the title's program left that counts, as a multiple of
/// the estimate (`VICTORY_AMBIENT_LEFT`, 4).
fn left() -> f32 {
    static SET: OnceLock<f32> = OnceLock::new();
    *SET.get_or_init(|| {
        // Proudnoob4 77e13a974 (trustno1): retain LEFT precedence and its zero setting.
        let set = std::env::var("VICTORY_AMBIENT_LEFT")
            .or_else(|_| std::env::var("VICTORY_AMBIENT_MOST"))
            .unwrap_or_default();
        set.trim().parse().ok().filter(|v: &f32| v.is_finite() && *v >= 0.0).unwrap_or(4.0)
    })
}

/// The level and colour last read from `VICTORY_AMBIENT_FILE`, if any.
static LIVE: Mutex<Option<(f32, [f32; 3])>> = Mutex::new(None);

/// The level from `VICTORY_AMBIENT_FILE`, if it gave one; starts the thread
/// that reads the file (diagnostics builds). The level is the share of the
/// estimate, or the constant's.
///
/// Ported from Belobug/VIctory-Belobug-AMD 4ffc4766 and cd9f78ce (beloooo),
/// GPL-3.0-or-later.
fn live_level() -> Option<f32> {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        if !cfg!(feature = "diagnostics") {
            return;
        }
        let Some(file) = std::env::var_os("VICTORY_AMBIENT_FILE") else { return };
        let _ = std::thread::Builder::new().name("victory-ambient".into()).spawn(move || {
            loop {
                let read: Vec<f32> = std::fs::read_to_string(&file)
                    .unwrap_or_default()
                    .split_whitespace()
                    .filter_map(|v| v.parse().ok())
                    .collect();
                live_numbers(&read);
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        });
    });
    LIVE.lock().unwrap_or_else(|e| e.into_inner()).map(|(level, _)| level)
}

/// Takes the numbers of the ambient file.
fn live_numbers(read: &[f32]) {
    // Two, three, six or seven numbers: gain, least, a power if their count
    // is odd, then the shading's four.
    if let [gain, least, ref rest @ ..] = read[..]
        && matches!(rest.len(), 0 | 1 | 4 | 5)
    {
        let (power, rest) = match rest.len() % 2 {
            1 => (rest[0], &rest[1..]),
            _ => (0.4, rest),
        };
        if let [s, r, n, t] = rest[..] {
            *SHADE.lock().unwrap_or_else(|e| e.into_inner()) = Some([s, r, n, t]);
        }
        let new = Some(Some([gain, least, power]));
        let mut follow = FOLLOW.lock().unwrap_or_else(|e| e.into_inner());
        if *follow != new {
            tracing::info!(gain, least, power, "ambient light follows the sky, set from the file");
            *follow = new;
        }
    } else if let [level, r, g, b, ref rest @ ..] = read[..] {
        *FOLLOW.lock().unwrap_or_else(|e| e.into_inner()) = Some(None);
        if let [s, r, n, t, ref last @ ..] = rest[..] {
            *SHADE.lock().unwrap_or_else(|e| e.into_inner()) = Some([s, r, n, t]);
            if let [k, ref floor @ ..] = last[..] {
                *HELD.lock().unwrap_or_else(|e| e.into_inner()) = Some(k.max(0.0));
                *LEAST.lock().unwrap_or_else(|e| e.into_inner()) = floor.first().map_or(0.0, |f| f.max(0.0));
            }
        }
        let new = Some((level.max(0.0), [r, g, b]));
        let mut live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
        if *live != new {
            tracing::info!(level, r, g, b, "ambient light set from the file");
            *live = new;
        }
    }
}

const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=20, b0), DescriptorTable(SRV(t0)), DescriptorTable(UAV(u0)), UAV(u1), UAV(u2)"
#define CX 64
#define CY 36
#define CELLS (CX * CY)
#define PX 160
#define PY 90
// In the cells' buffer after the cells and where they are: the light of the
// sky dome (alpha 1 once it is there).
#define SKYAT (2 * CELLS + 1)
cbuffer Set : register(b0) {
    float level; float constant; float strength; float radius;
    float near; float tan_y; uint width; uint height;
    float follow; float most; float air; float held;
    float3 tint; float floor_part;
    float gain; float least; float power; float sky_on;
};
// Cells: the light they send out (then, at CELLS, the slow mean), from
// CELLS + 1 on where they are.
RWStructuredBuffer<float4> cells : register(u1);
// Three a point: red, green and blue, each a mean and a direction.
RWStructuredBuffer<float4> points : register(u2);
static const float3 LUMA = float3(0.2126, 0.7152, 0.0722);

// The constant light: the sky's when it follows the sky and the dome has
// been seen, else the level in its tint.
float3 constant_light() {
    float4 s = cells[SKYAT];
    return sky_on > 0.0 && s.a > 0.0 ? s.rgb : tint * constant;
}

#ifdef SKY
Texture2DArray<float4> sky : register(t0);
// The light from the sky dome's mean (beloooo's 705a2d09, e48eb83e).
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void sky_mean() {
    uint sw, sh, slices;
    sky.GetDimensions(sw, sh, slices);
    float3 sum = 0.0;
    const int N = 8;
    for (int y = 0; y < N; y++)
        for (int x = 0; x < N; x++) {
            // The sun's own texels are held down: it lights by itself.
            float3 there = sky.Load(int4((x * 2 + 1) * sw / (N * 2), (y * 2 + 1) * sh / (N * 2), 0, 0)).rgb;
            sum += clamp(there, 0.0, 8.0);
        }
    float3 mean = sum / (N * N);
    float m = dot(mean, LUMA);
    // The sky's colour, half washed out (the ground lights too); a dark
    // sky has none worth following.
    const float3 NIGHT = float3(0.6, 0.75, 1.0);
    float3 hue = lerp(NIGHT, lerp(float3(1.0, 1.0, 1.0), mean / max(m, 1e-6), 0.5), saturate(m / 0.05));
    float3 light = hue * (gain * pow(max(m, 0.0), power) + least);
    cells[SKYAT] = float4(any(isnan(light)) || any(isinf(light)) ? 0.0 : light, 1.0);
}
#else
Texture2D<float> depth : register(t0);
#endif

// The point seen at a texel, in metres from the eye (x right, y up, z away).
#ifndef SKY
float3 seen(int2 p, float2 size) {
    float d = depth.Load(int3(clamp(p, int2(0, 0), int2(size) - 1), 0));
    float z = min(near / max(d, 1e-7), 1000.0);
    float2 ndc = (float2(p) + 0.5) / size * 2.0 - 1.0;
    return float3(ndc.x * tan_y * size.x / size.y * z, -ndc.y * tan_y * z, z);
}
#endif

#ifdef KEEP
RWTexture2D<float3> radiance : register(u0);
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void keep(uint3 at : SV_DispatchThreadID) {
    uint w, h;
    radiance.GetDimensions(w, h);
    float3 sum = 0;
    for (uint y = 0; y < 5; y++) for (uint x = 0; x < 5; x++) {
        uint2 p = uint2((float2(at.xy) + (float2(x, y) + 0.5) / 5.0) * float2(w, h) / float2(CX, CY));
        float3 c = max(radiance[p], 0.0);
        c = any(isnan(c)) || any(isinf(c)) ? 0.0 : c;
        // Lamps and glints count, but not for everything.
        sum += c / max(1.0, dot(c, LUMA) / 20.0);
    }
    cells[at.y * CX + at.x] = float4(sum / 25.0, 1.0);
}
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void mean() {
    float3 sum = 0;
    for (uint i = 0; i < CELLS; i++) sum += cells[i].rgb;
    float4 was = cells[CELLS];
    float3 now = sum / CELLS;
    cells[CELLS] = float4(was.a > 0.0 ? lerp(was.rgb, now, follow) : now, 1.0);
}
#endif

#ifdef PLACE
[RootSignature(RS)]
[numthreads(8, 4, 1)]
void place(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(CX, CY)), size);
    cells[CELLS + 1 + at.y * CX + at.x] = float4(p, p.z * p.z);
}
#endif

#ifdef GATHER
[RootSignature(RS)]
[numthreads(8, 2, 1)]
void gather(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    float3 p = seen(int2((float2(at.xy) + 0.5) * size / float2(PX, PY)), size);
    float r2 = 0.25 + 0.0025 * p.z * p.z;
    float whole = 0;
    float3 toward = 0, light = 0, red = 0, green = 0, blue = 0;
    for (uint i = 0; i < CELLS; i++) {
        float4 c = cells[CELLS + 1 + i];
        float3 L = cells[i].rgb;
        float3 d = c.xyz - p;
        float dd = dot(d, d);
        float w = c.w / (dd + r2);
        float3 dir = d / sqrt(dd + 0.25 * r2);
        whole += w;
        toward += w * dir;
        light += w * L;
        red += w * L.r * dir;
        green += w * L.g * dir;
        blue += w * L.b * dir;
    }
    whole = max(whole, 1e-6);
    light /= whole;
    toward /= whole;
    uint at0 = (at.y * PX + at.x) * 3;
    points[at0] = float4(red / whole - light.r * toward, light.r);
    points[at0 + 1] = float4(green / whole - light.g * toward, light.g);
    points[at0 + 2] = float4(blue / whole - light.b * toward, light.b);
}
#endif

#ifdef AIR
RWTexture3D<float3> scattered : register(u0);
// No more than a multiple of the light around: of the room as the last
// seconds showed it, and of the surface seen in this direction (towards a
// window the air outside may be as bright as the sky is).
[RootSignature(RS)]
[numthreads(8, 8, 2)]
void clear_air(uint3 at : SV_DispatchThreadID) {
    uint w, h, d;
    scattered.GetDimensions(w, h, d);
    if (at.x >= w || at.y >= h || at.z >= d) return;
    uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
    uint at0 = (q.y * PX + q.x) * 3;
    float3 seen_there = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
    float far = float(at.z) / float(d);
    float cap = air * lerp(dot(cells[CELLS].rgb, LUMA), dot(seen_there, LUMA), far);
    float3 c = scattered[at];
#ifdef NAN_SCRUB
    // Proudnoob4 77e13a974 (trustno1): stop non-finite air spreading along rays.
    if (any(isnan(c)) || any(isinf(c))) { scattered[at] = 0; return; }
#endif
    float has = dot(c, LUMA);
    if (has > cap) scattered[at] = c * (cap / has);
}
#endif

#if defined(RAISE) || defined(HOLD)
RWTexture2D<uint> light : register(u0);
float3 unpack(uint v) {
    return float3(v & 511, (v >> 9) & 511, (v >> 18) & 511) * exp2(float(v >> 27) - 24.0);
}
uint pack(float3 c) {
    c = clamp(c, 0.0, 65408.0);
    float top = max(c.r, max(c.g, c.b));
    int e = clamp(int(floor(log2(max(top, 1e-9)))) + 16, 0, 31);
    float scale = exp2(float(24 - e));
    if (top * scale >= 511.5) { e = min(e + 1, 31); scale = exp2(float(24 - e)); }
    uint3 m = min(uint3(c * scale + 0.5), 511u);
    return m.r | (m.g << 9) | (m.b << 18) | (uint(e) << 27);
}
#endif

#ifdef HOLD
// Reflections: no brighter than a part of the light around, and no darker
// than a least part of it (beloooo's 44dcd437, c3bd5612). The light around
// is the constant's, or the estimate's at that point without its direction.
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void hold(uint3 at : SV_DispatchThreadID) {
#ifdef PROUD_REFLECT
    // Proudnoob4 ae861b4ca (hybrid local): exact estimate clamp; no floor.
    if (constant == 0.0) {
        uint w, h;
        light.GetDimensions(w, h);
        if (at.x >= w || at.y >= h) return;
        uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(w, h) * float2(PX, PY)), uint2(PX - 1, PY - 1));
        uint at0 = (q.y * PX + q.x) * 3;
        float3 local_l = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
        float around = max(dot(local_l, LUMA), dot(cells[CELLS].rgb, LUMA));
        float cap = held * max(around * level, 1e-4);
        float3 c = unpack(light[at.xy]);
        float has = dot(c, LUMA);
        if (has > cap) light[at.xy] = pack(c * (cap / has));
        return;
    }
#endif
    if (at.x >= width || at.y >= height) return;
    float3 around;
    if (constant > 0.0) {
        around = constant_light();
    } else {
        uint2 q = min(uint2((float2(at.xy) + 0.5) / float2(width, height) * float2(PX, PY)), uint2(PX - 1, PY - 1));
        uint at0 = (q.y * PX + q.x) * 3;
        float3 here = float3(points[at0].w, points[at0 + 1].w, points[at0 + 2].w);
        around = lerp(here, cells[CELLS].rgb, 0.2) * level;
    }
    float3 was = unpack(light[at.xy]);
    float top = dot(around, LUMA) * held;
    float has = dot(was, LUMA);
    float3 least_light = around * floor_part;
    if (has > top) light[at.xy] = pack(was * (top / max(has, 1e-9)));
    else if (has < dot(least_light, LUMA)) light[at.xy] = pack(least_light);
}
#endif

#ifdef RAISE
[RootSignature(RS)]
[numthreads(8, 8, 1)]
void raise(uint3 at : SV_DispatchThreadID) {
    float2 size = float2(width, height);
    if (at.x >= width || at.y >= height) return;
    int2 p = int2(at.xy);
    float3 c = seen(p, size);
    float3 l = seen(p + int2(-1, 0), size), r = seen(p + int2(1, 0), size);
    float3 u = seen(p + int2(0, -1), size), d = seen(p + int2(0, 1), size);
    float3 dx = abs(l.z - c.z) < abs(r.z - c.z) ? c - l : r - c;
    float3 dy = abs(u.z - c.z) < abs(d.z - c.z) ? c - u : d - c;
    float3 n = normalize(cross(dy, dx) + float3(0, 0, -1e-9));
    if (dot(n, c) > 0.0) n = -n;
    // How open it is (as in beloooo's cd9f78ce).
    float open = 1.0;
    float px = min(radius * size.y / (2.0 * tan_y * c.z), 128.0);
    float noise = frac(52.9829189 * frac(dot(float2(p), float2(0.06711056, 0.00583715))));
    if (strength > 0.0 && px >= 1.5 && c.z < 400.0) {
        float sum = 0.0;
        const int N = 12;
        for (int i = 0; i < N; i++) {
            float a = i * 2.399963 + noise * 6.2831853;
            float2 o = float2(cos(a), sin(a)) * (sqrt((i + 0.5) / N) * px);
            float3 v = seen(p + int2(round(o)), size) - c;
            float vv = dot(v, v);
            float over = dot(v, n) - 0.004 * c.z - 0.005;
            sum += max(over, 0.0) / sqrt(vv + 1e-6) * saturate(1.0 - vv / (radius * radius));
        }
        open = saturate(1.0 - strength * 2.0 * sum / N);
    }
    float3 found;
    if (constant > 0.0) {
        found = constant_light() * open;
        light[p] = pack(found);
        return;
    }
    // Between the four points around, those at its own depth first; which
    // four is dithered a little.
    float2 g = (float2(p) + 0.5) / size * float2(PX, PY) - 0.5 + (noise - 0.5) * 0.5;
    int2 g0 = int2(floor(g));
    float2 f = g - float2(g0);
    float4 sr = 0, sg = 0, sb = 0;
    float sum = 0;
    for (int k = 0; k < 4; k++) {
        int2 q = clamp(g0 + int2(k & 1, k >> 1), int2(0, 0), int2(PX, PY) - 1);
        float z = seen(int2((float2(q) + 0.5) * size / float2(PX, PY)), size).z;
        float2 b = float2(k & 1 ? f.x : 1 - f.x, k >> 1 ? f.y : 1 - f.y);
        float w = (b.x * b.y + 1e-3) / (0.02 + abs(z - c.z) / c.z);
        uint at0 = (q.y * PX + q.x) * 3;
        sr += w * points[at0];
        sg += w * points[at0 + 1];
        sb += w * points[at0 + 2];
        sum += w;
    }
    float3 all = float3(sr.w, sg.w, sb.w) / sum;
    found = all + 1.2 * float3(dot(sr.xyz, n), dot(sg.xyz, n), dot(sb.xyz, n)) / sum;
    found = clamp(found, 0.2 * all, 2.5 * all);
    found = lerp(found, cells[CELLS].rgb, 0.2) * level * open;
    float3 was = unpack(light[p]);
    // What the program left counts as far as it can be true: the sky's light
    // outdoors, not the blocks of other memory.
    float top = max(dot(found, LUMA) * most, 1e-6);
    float has = dot(was, LUMA);
    was *= min(1.0, top / max(has, 1e-6));
    light[p] = pack(max(was, found));
}
#endif
"#;

/// Bytes of the cells' buffer (with the sky's light) and of the points'.
const CELLS: u64 = 64 * 36;
const CELL_BYTES: u64 = (2 * CELLS + 2) * 16;
const POINT_BYTES: u64 = 160 * 90 * 48;

struct Pass {
    root: ID3D12RootSignature,
    keep: ID3D12PipelineState,
    mean: ID3D12PipelineState,
    place: ID3D12PipelineState,
    gather: ID3D12PipelineState,
    raise: ID3D12PipelineState,
    air: ID3D12PipelineState,
    sky: ID3D12PipelineState,
    hold: ID3D12PipelineState,
    cells: ID3D12Resource,
    points: ID3D12Resource,
    /// Views of the sky dome, used in turn: the sky's SRV and a null UAV
    /// for the other table, a pair a pass.
    sky_views: ID3D12DescriptorHeap,
    step: u32,
    next: std::sync::atomic::AtomicU32,
}

/// Pairs of views in [`Pass::sky_views`]: more than the sky passes of every
/// list in flight (one a frame).
const SKY_SLOTS: u32 = 256;
// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Pass {}
// SAFETY: as above.
unsafe impl Sync for Pass {}

fn make(device: &ID3D12Device, buffer: impl Fn(u64) -> Option<ID3D12Resource>) -> windows::core::Result<Pass> {
    let mut root: Option<ID3D12RootSignature> = None;
    let mut pipeline = |part: &str, entry| -> windows::core::Result<ID3D12PipelineState> {
        let scrub = if std::env::var_os("VICTORY_NAN_SCRUB").is_some_and(|v| v == "1") { "#define NAN_SCRUB\n" } else { "" };
        // Preserve the existing Belobug reflection formula unless explicitly selected.
        let reflect = if std::env::var_os("VICTORY_AMBIENT_REFLECT_PROUD").is_some_and(|v| v == "1") {
            "#define PROUD_REFLECT\n"
        } else { "" };
        let code = crate::host::compile(&format!("{scrub}{reflect}#define {part}\n{SOURCE}"), entry, s!("cs_5_1"))?;
        // SAFETY: the root signature is inside the shader; plain creations.
        unsafe {
            if root.is_none() {
                root = Some(device.CreateRootSignature(0, &code)?);
            }
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            device.CreateComputePipelineState(&desc)
        }
    };
    let keep = pipeline("KEEP", s!("keep"))?;
    let mean = pipeline("KEEP", s!("mean"))?;
    let place = pipeline("PLACE", s!("place"))?;
    let gather = pipeline("GATHER", s!("gather"))?;
    let raise = pipeline("RAISE", s!("raise"))?;
    let air = pipeline("AIR", s!("clear_air"))?;
    let sky = pipeline("SKY", s!("sky_mean"))?;
    let hold = pipeline("HOLD", s!("hold"))?;
    let made = |bytes| buffer(bytes).ok_or_else(windows::core::Error::empty);
    let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
    // SAFETY: a plain creation.
    let (sky_views, step) = unsafe {
        let heap: ID3D12DescriptorHeap = device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
            Type: kind,
            NumDescriptors: SKY_SLOTS * 2,
            Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
            NodeMask: 0,
        })?;
        (heap, device.GetDescriptorHandleIncrementSize(kind))
    };
    Ok(Pass {
        root: root.ok_or_else(windows::core::Error::empty)?,
        keep,
        mean,
        place,
        gather,
        raise,
        air,
        sky,
        hold,
        cells: made(CELL_BYTES)?,
        points: made(POINT_BYTES)?,
        sky_views,
        step,
        next: std::sync::atomic::AtomicU32::new(0),
    })
}

fn pass() -> Option<&'static Pass> {
    static PASS: OnceLock<Option<Pass>> = OnceLock::new();
    PASS.get_or_init(|| {
        let host = host()?;
        make(&host.device, |bytes| host.uav_buffer(bytes))
            .inspect_err(|e| tracing::warn!(error = %e, "no stand-in for the indirect light"))
            .ok()
    })
    .as_ref()
}

fn uav_barrier(list: &ID3D12GraphicsCommandList) {
    let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
    // SAFETY: an open list; the barrier names no resource.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

/// Whether the light of a frame has been kept: the estimate has something
/// to begin with.
static KEPT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the estimate has been gathered at its points once: reflections
/// can be held to it.
static GATHERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Proudnoob4 bf285c59f / Jeremy Goldberg c05b44b: strict depth SRV binding.
/// Default OFF for A/B; no guest shader translation changes.
pub(crate) fn depth_srv() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_AMBIENT_DEPTH_SRV").is_some_and(|v| v == "1"))
}

/// What the passes read and write, as views in the heap the list has set.
pub(crate) struct Views {
    /// The image the title's program just wrote.
    pub(crate) image: D3D12_GPU_DESCRIPTOR_HANDLE,
    /// The scene's depth, for [`Role::Resolve`].
    pub(crate) depth: Option<D3D12_GPU_DESCRIPTOR_HANDLE>,
    /// The size of the image, and how many slices it has.
    pub(crate) size: [u32; 2],
    pub(crate) slices: u32,
}

/// What [`after`] recorded.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Recorded {
    Nothing,
    /// The list's compute root signature and pipeline are ours.
    Bindings,
    /// And its view heap is ours, with no sampler heap.
    Heaps,
}

/// After the title's program of that role, in `list` with the program's view
/// heap set.
pub(crate) fn after(list: &HostList, role: Role, views: &Views) -> Recorded {
    use std::sync::atomic::Ordering;
    let Some(pass) = pass() else {
        return Recorded::Nothing;
    };
    let (level, constant) = match set() {
        Set::Off => return Recorded::Nothing,
        Set::Estimate(level) => (live_level().unwrap_or(level), 0.0f32),
        Set::Constant(level) => (0.0, live_level().unwrap_or(level)),
    };
    if !wanted(role) || role == Role::Reflect && constant == 0.0 && !GATHERED.load(Ordering::Relaxed) {
        return Recorded::Nothing;
    }
    if role != Role::Radiance && constant == 0.0 && !KEPT.load(Ordering::Relaxed) {
        return Recorded::Nothing;
    }
    if role == Role::Air && (constant > 0.0 || air() == 0.0) {
        return Recorded::Nothing;
    }
    // The sky dome the constant follows, if it does and the title drew one.
    let sky = match (constant > 0.0 && matches!(role, Role::Resolve | Role::Reflect), follow()) {
        (true, Some(f)) => SKY_IMAGE.lock().unwrap_or_else(|e| e.into_inner()).clone().map(|t| (t, f)),
        _ => None,
    };
    static SAID: Mutex<u32> = Mutex::new(0);
    {
        let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
        if *said < 4 {
            *said += 1;
            tracing::info!(?role, size = ?views.size, level, constant, "a stand-in for the indirect light");
        }
    }
    list.keep(&pass.cells);
    list.keep(&pass.points);
    let [strength, radius, near, tan_y] = shade();
    let floats = [level, constant, strength, radius, near, tan_y];
    let mut words = [0u32; 20];
    for (to, v) in words.iter_mut().zip(floats) {
        *to = v.to_bits();
    }
    words[6] = views.size[0];
    words[7] = views.size[1];
    words[8] = 0.04f32.to_bits();
    words[9] = left().to_bits();
    words[10] = air().to_bits();
    words[11] = held().to_bits();
    for (to, v) in words[12..15].iter_mut().zip(tint()) {
        *to = v.to_bits();
    }
    words[15] = LEAST.lock().unwrap_or_else(|e| e.into_inner()).to_bits();
    if let Some((_, [gain, least, power])) = &sky {
        static FOLLOWS: std::sync::Once = std::sync::Once::new();
        FOLLOWS.call_once(|| tracing::info!(gain, least, power, "ambient light follows the sky"));
        for (to, v) in words[16..20].iter_mut().zip([*gain, *least, *power, 1.0]) {
            *to = v.to_bits();
        }
    }
    let l = &list.list;
    // SAFETY: an open list with the heap of the views set; the title's
    // program has just used both views, so their textures are in the states
    // these views need; buffers the list keeps.
    unsafe {
        uav_barrier(l);
        l.SetComputeRootSignature(&pass.root);
        l.SetComputeRoot32BitConstants(0, 20, words.as_ptr().cast(), 0);
        if let Some(depth) = views.depth {
            l.SetComputeRootDescriptorTable(1, depth);
        }
        l.SetComputeRootDescriptorTable(2, views.image);
        l.SetComputeRootUnorderedAccessView(3, pass.cells.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(4, pass.points.GetGPUVirtualAddress());
        let run = |pso: &ID3D12PipelineState, x, y, z| {
            l.SetPipelineState(pso);
            l.Dispatch(x, y, z);
            uav_barrier(l);
        };
        match role {
            Role::Radiance => {
                run(&pass.keep, 8, 9, 1);
                run(&pass.mean, 1, 1, 1);
                KEPT.store(true, Ordering::Relaxed);
            }
            Role::Air => run(&pass.air, views.size[0].div_ceil(8), views.size[1].div_ceil(8), views.slices.div_ceil(2)),
            Role::Resolve => {
                if constant == 0.0 {
                    run(&pass.place, 8, 9, 1);
                    run(&pass.gather, 20, 45, 1);
                    GATHERED.store(true, Ordering::Relaxed);
                }
                run(&pass.raise, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
            Role::Reflect => {
                static HELD_ONCE: std::sync::Once = std::sync::Once::new();
                HELD_ONCE.call_once(|| tracing::info!(held = held(), "reflections held to the ambient light"));
                run(&pass.hold, views.size[0].div_ceil(8), views.size[1].div_ceil(8), 1);
            }
            Role::Sky => {}
        }
        // The sky's light for the next resolve (a frame late): the dome's
        // view is in a heap of ours.
        if let Some((copy, _)) = sky
            && role == Role::Resolve
        {
            sky_pass(list, pass, &copy);
            return Recorded::Heaps;
        }
    }
    Recorded::Bindings
}

/// Records the pass that takes the sky dome's light into the cells' buffer,
/// with our root signature, constants and root views set.
///
/// # Safety
/// `list` is open, with the pass's root signature, constants and buffers set.
unsafe fn sky_pass(list: &HostList, pass: &Pass, copy: &std::sync::Arc<crate::resource::HostTexture>) {
    use std::sync::atomic::Ordering;
    let Some(host) = host() else { return };
    let t = &copy.texture;
    // SAFETY: a live resource.
    let d = unsafe { t.GetDesc() };
    static SEEN: std::sync::Once = std::sync::Once::new();
    SEEN.call_once(|| {
        tracing::info!(
            format = d.Format.0,
            width = d.Width,
            height = d.Height,
            slices = d.DepthOrArraySize,
            "the sky dome the ambient light follows"
        );
    });
    list.keep(t);
    // Readable by shaders, in this list's order of states.
    let read = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0;
    list.settle(copy, read as u32);
    let slot = pass.next.fetch_add(1, Ordering::Relaxed) % SKY_SLOTS * 2;
    let l = &list.list;
    // SAFETY: an open list; a live texture the list keeps, in a state
    // shaders read; views in slots no list in flight reads.
    unsafe {
        let cpu = pass.sky_views.GetCPUDescriptorHandleForHeapStart();
        let gpu = pass.sky_views.GetGPUDescriptorHandleForHeapStart();
        let at = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: cpu.ptr + (slot * pass.step) as usize };
        let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: d.Format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: 1, ..Default::default() },
            },
        };
        host.device.CreateShaderResourceView(t, Some(&view), at);
        let none = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R32_UINT,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            ..Default::default()
        };
        let beside = D3D12_CPU_DESCRIPTOR_HANDLE { ptr: at.ptr + pass.step as usize };
        host.device.CreateUnorderedAccessView(None::<&ID3D12Resource>, None::<&ID3D12Resource>, Some(&none), beside);
        l.SetDescriptorHeaps(&[Some(pass.sky_views.clone())]);
        let table = |k: u32| D3D12_GPU_DESCRIPTOR_HANDLE { ptr: gpu.ptr + u64::from((slot + k) * pass.step) };
        l.SetComputeRootDescriptorTable(1, table(0));
        l.SetComputeRootDescriptorTable(2, table(1));
        l.SetPipelineState(&pass.sky);
        l.Dispatch(1, 1, 1);
        uav_barrier(l);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The tests that set what the file would: one at a time.
    static FILE: Mutex<()> = Mutex::new(());

    #[test]
    fn settings() {
        assert_eq!(parse(""), Set::Off);
        assert_eq!(parse("off"), Set::Off);
        assert_eq!(parse("0"), Set::Off);
        assert_eq!(parse("0.8"), Set::Estimate(0.8));
        assert_eq!(parse("constant:0.3"), Set::Constant(0.3));
        assert_eq!(parse("constant:nan"), Set::Off);
        assert_eq!(parse("sky"), Set::Constant(0.6));
    }

    #[test]
    fn the_file_sets_the_sky_following() {
        let _one = FILE.lock().unwrap_or_else(|e| e.into_inner());
        live_numbers(&[0.3, 0.02]);
        assert_eq!(*FOLLOW.lock().unwrap(), Some(Some([0.3, 0.02, 0.4])));
        live_numbers(&[0.3, 0.02, 0.5]);
        assert_eq!(follow(), Some([0.3, 0.02, 0.5]));
        *FOLLOW.lock().unwrap() = None;
    }

    #[test]
    fn the_file_sets_level_tint_and_shade() {
        let _one = FILE.lock().unwrap_or_else(|e| e.into_inner());
        live_numbers(&[0.5, 1.0, 0.9, 0.8, 0.7, 0.4, 0.2, 0.5]);
        assert_eq!(*LIVE.lock().unwrap(), Some((0.5, [1.0, 0.9, 0.8])));
        assert_eq!(*SHADE.lock().unwrap(), Some([0.7, 0.4, 0.2, 0.5]));
        assert_eq!(tint(), [1.0, 0.9, 0.8]);
        assert_eq!(shade(), [0.7, 0.4, 0.2, 0.5]);
        assert_eq!(follow(), None);
        live_numbers(&[0.5, 1.0, 0.9, 0.8, 0.7, 0.4, 0.2, 0.5, 0.3, 0.05]);
        assert_eq!(held(), 0.3);
        assert_eq!(*LEAST.lock().unwrap(), 0.05);
        *HELD.lock().unwrap() = None;
        *LEAST.lock().unwrap() = 0.0;
        *LIVE.lock().unwrap() = None;
        *SHADE.lock().unwrap() = None;
        *FOLLOW.lock().unwrap() = None;
    }

    #[test]
    fn roles_by_name() {
        let c = "compute";
        assert_eq!(role(c, b"..CS_ScreenProbes_TemporalResolve_a911b49c_Wrapped.."), Some(Role::Resolve));
        assert_eq!(role(c, b"..CS_CacheScreenSpaceRadiance_eed2fc35.."), Some(Role::Radiance));
        assert_eq!(role(c, b"CS_AccumulateLocalLightInscatteringVolume_7e2f5eef"), Some(Role::Air));
        assert_eq!(role(c, b"CS_TemporalResolve"), None);
        assert_eq!(role(c, b"..CS_UpdateHistory_8a1.."), Some(Role::Reflect));
        assert_eq!(role("pixel", b"..ps_sky_paraboloid_reflection_1.."), Some(Role::Sky));
        assert_eq!(role(c, b"..ps_sky_paraboloid_reflection_1.."), None);
        assert_eq!(role("pixel", b"CS_CacheScreenSpaceRadiance"), None);
    }

    /// The passes compile with the system's compiler and the host takes them.
    #[test]
    fn the_passes_build() {
        let Some(host) = host() else {
            return;
        };
        make(&host.device, |bytes| host.uav_buffer(bytes)).expect("the passes");
    }
}
