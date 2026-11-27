# Ray tracing in this fork: what the title does and what has been built

Status, 2026-11-25, midday: **with `VICTORY_BVH_BUILDER=1` rooms get their
indirect light** (runs light-10, light-11, n19), for some 40 ms more of the
card's time a frame (the dorm: 75 of 90 ms busy against 34 of 64). Off by
default. **`VICTORY_AMBIENT=1`** puts an estimate of that light in its place
for next to nothing (below).

## What the title does

The title's indirect light (probes, bounce, reflections) and the
shadows of its lamps and sun are ray traced. Without them, anything the sun
does not hit directly is black: interiors, the shadowed side of a face, rooms
lit only by lamps.

The title does not use a ray-tracing API:

- Traversal is ordinary compute-shader code: a per-thread stack in shared
  memory, and loads through raw 40-bit addresses of title memory.
- The static world's acceleration structures ship pre-built in the title's
  data, in the console GPU's native node format (64-byte nodes: box nodes with
  four children and 16-bit float bounds, 128-byte box nodes with 32-bit float
  bounds, triangle nodes, instance nodes). They are unpacked on the GPU.
- A set of builder programs (from the title's `XboxBvhBuilder.dll`, 52 compute
  programs) builds and refits the dynamic structures on the GPU every frame.
- Only the per-node test is hardware: the instructions
  `image_bvh64_intersect_ray` and `image_bvh_intersect_ray`. One call tests a
  ray against a box node's four children (returning the hit children, nearest
  first) or against a triangle node (returning the intersection's numerator,
  denominator and barycentric numerators).

So mapping this onto the host's own ray tracing (DXR) is not practical: the
layer would have to know the geometry behind structures the title never
describes to it, and the traversal loops live in 64 of the title's own
programs. This fork runs the title's builder and traversal as translated
shaders and emulates the one instruction.

## What this fork adds

1. **The builder programs translate** (all 52, with host pipelines on the RX
   7900 XTX; the title creates 53 such pipelines). They pass buffer addresses in a spilled parameter table
   rather than in descriptors. Added: the spilled user-data table, root
   unordered-access views (translator and host binding), byte and 16-bit buffer
   accesses, and several control-flow shapes.
2. **Title memory by raw address from shaders.** A directory with one entry per
   64 KiB of title address space leads a shader to the layer's host copy of
   that memory; loads, stores, atomic add/sub and float min/max go through it.
   Before a dispatch the host makes ready the memory its root views and root
   constants name.
3. **The ray test, emulated in DXIL.** Four slab tests and a sorting network
   for box nodes; a watertight ray/triangle test for triangle nodes; both forms
   of the instruction. A plain Rust reference lives in
   `crates/victory-shader/src/bvh.rs`; tests run the emitted DXIL on the GPU
   over 311 ray/node cases and compare with the reference bit for bit.
4. **The trace and shading programs translate** (59 of 64 trace programs, and
   the irradiance-cache shading program). This needed lane masks treated as
   plain numbers on some paths, and exact forms for programs written for
   64-lane waves running on a GPU with 32-lane waves.
5. **A safety rule on the host side.** The builder's stages run only while
   every builder pipeline the title has created has a host pipeline; otherwise
   none run (`VICTORY_BVH_BUILDER=1` asks for it; `VICTORY_BVH_QUARANTINE=1`
   also keeps the builder's stores out of title memory, for a first test). A
   partly working builder wrote garbage bounds into title memory and crashed
   the title.

## The structures (from dumps of the arenas, `VICTORY_MEMORY_DUMP`)

- Header, 64 bytes: dword 0 the version 6 in the low half and marks in the high
  (0x8000 bottom level, 0x4 compacted, 0x2 rehydrated, 0x100 still packed),
  dword 1 the size in 64-byte nodes, 3 the number of elements, 4-9 the bounds,
  10 the offset of the box nodes, 12 the root's node pointer, 13 the offset of
  the elements, 14 the offset of the parent table (from the header; the static
  ones' index counts the leaves too, so it is negative).
- An instance is 128 bytes at the top level's offset 13: a 3x4 matrix in dwords
  0-11, id and mask, flags, the root pointer (bit 30 set for static ones), the
  bottom level's address in 256-byte units.
- The static world's structures are shipped **packed ("dehydrated")** and
  unpacked in place, once, by DecompressHeader, Box32/Box16Rehydration and
  LeafRehydration when they have been streamed in (3,000 in the opening).
- Dynamic ones are built, their compacted size read back by the title from a
  small buffer, and copied to a place of that size.

## How title memory by address is held (`memory.rs`)

Pages of 64 KiB in arenas on the card, whole title buffers in their own copies,
pages with small title buffers as windows of title memory. The module's
comment has the rules. In short: what the builder stores stays on the card
(only small title buffers it was given to write come back); a packed structure
goes up whole when the builder comes to it; title buffers take its stores only
after it was given them as an unordered access view.

| variable | does |
|---|---|
| `VICTORY_BVH_BUILDER=1` | the builder's stages run |
| `VICTORY_BVH_FENCES=0` | no fences around the builder's buffer atomics (beloooo's 72e748ea has them too) |
| `VICTORY_BVH_SIZES_WAIT=1` | submissions that ask for structures' sizes are waited for (off: no help, slow) |
| `VICTORY_BVH_BOUNDS=0` | the builder's accesses are not bounded |
| `VICTORY_BVH_TRACE=1` | logs what sizes are asked, when they came, and the copies (diagnostics) |
| `VICTORY_BVH_QUARANTINE=1` | nothing it stores comes back to title memory |
| `VICTORY_MEMORY_CARD_MB` | the most of it on the card (4096) |
| `VICTORY_MEMORY_DUMP=<folder>` | a file `go` there writes the arenas out (diagnostics) |
| `VICTORY_UPLOAD_LOW=0`, `VICTORY_LENT_HEAP=0` | lists' upload memory above 2^40, no view heap for lists without one, as before |

Every ten seconds the log has a line "title memory by address: ..." with pages,
dispatches, faults and what came.

## The live builder: fxceless #994 and #916 (ported 2026-11-26)

With the builder on, runs here died about 3 minutes in (a title access
violation on a null or all-ones pointer after builder dispatches). fxceless
#994 (PiloteCode; 420 s with the builder on and no fault on an RTX 5090) found
its cause in the dispatches by thread counts. This base already turned thread
counts into groups (DexNom bc3cd4b0, above), but the lanes past the count of a
cut-short last group left only in builder programs of one dimension without a
barrier, and not at all in wave64 programs on a GPU of 32-lane waves (NVIDIA):
there the whole last group ran. Now such a dispatch runs a second translation
of its program in which the threads past the counts leave at entry (host word
`USER_THREAD_LIMIT`, 0x108 here: 0x105 is `USER_ROOT_ADDRESS + 1`). Two host
waves of a console wave first tell each other whether they have a launched
thread; with paired meetings a half that leaves whole marks its pair words
dead, so its partner never waits for it. A 16-bit wave sum across two host
waves is refused in that form; a builder stage without the form turns the
builder off for the run ("the ray-tracing structure builder is turned off for
the rest of the run"). Exited threads are taken to stop holding up group
barriers, as on NVIDIA and AMD (D3D12 leaves it undefined). What else came
with it, all with the builder on only:

| variable | default | does |
|---|---|---|
| `VICTORY_THREAD_LIMITS=0` | on | a cut-short last group runs whole, as before |
| `VICTORY_BVH_NO_HIT=0` | on with the builder | node tests walk memory before the first whole build, as before (on: they answer no hit until then, or once the builder is turned off; the walks over unbuilt memory hung NVIDIA cards at world entry, upstream #2311) |
| `VICTORY_REMAP_LAND=0` / `=1` | on with the builder | page remaps do not wait for flights that may write the range / wait whatever the builder |
| `VICTORY_CARD_TITLE_COPIES=0` | on with the builder | a title copy out of what the builder's shaders wrote in the same list is done at submission, as before (it took the old bytes: the structures' sizes) |
| `VICTORY_STORES_BY_ADDRESS_ONLY=0` | on, always (#916) | every shader that can store declares its copies of memory by address written, as before the narrowing |
| `VICTORY_CRASH_MEMORY=1` | off | diagnostics builds: a crash report shows title memory around each register |

Also: the builder's leaf rehydration's geometry records in upload memory name
their index and vertex buffers at any address, not only on 256 bytes.
Not taken: #994's `bvhtrace.rs` (this base has `VICTORY_BVH_TRACE` and the
memory dump), its view addresses by heap slot (fxceless #156, ported on its
own), its numbered-window refresh (this base keeps arenas instead).

## Known gaps

- Dynamic structures overlap each other (8 of 65 good in run light-10, 48 of
  275 in light-15). Part of the cause, run light-11's trace (`VICTORY_BVH_TRACE=1`): the title asks for a new
  structure's compacted size, reads it one or two frames later without looking
  whether it is there, takes memory of that size and has the structure copied
  into it. Our submissions land up to two frames late; the title read what the
  slot held before, another structure's size, and the copy wrote over the
  neighbours. Waiting for a submission that asks (`VICTORY_BVH_SIZES_WAIT=1`)
  did not mend it and costs some 20 ms a frame (light-15): the title asks in
  every frame, and what it read was as old as before. Open.
- What a structure that was written over says of its size sent the builder's
  copy of it through gigabytes of other structures; bounded now
  (`VICTORY_BVH_BOUNDS`). Pages touched that are not there: 2,500 a frame
  before, 90 after (the dorm).
- The card's time in the dorm with the builder (timing run light-13, title's
  commands 84 ms): `CopyForBVHUpdate` 13.3 ms in 63 dispatches (before the
  bound), traces 24 ms (`RaytraceVBuffer` 7.9, screen probes 6.4, irradiance
  cache 3.5, primary probes 2.3, shadows 1.6).
- Captures made on 2026-11-25 (builder on or off) hang the card in a replay
  (cause unknown; do not try).
- Four of the five shadow-mask trace programs (`CS_TraceShadowRays_Full`,
  `_Half`, `_Quarter`, `_Eighth`) take a structure's address out of a
  descriptor picked from the heap by a computed index: the host keeps a table
  of addresses by slot after the strides (`SLOT_ADDRESSES`, fxceless PR #156).
  The pages of a structure found that way are not made ready before the
  dispatch; they come through the fault notes, a frame late. The fifth,
  `CS_TraceShadowRays_FullAdaptive`, still stops on 32-lane hosts at a lane
  mask holding lanes elsewhere read as data.
- An access to a page that is not there is lost (a read gives zero, a store is
  dropped).
- Not publicly documented, and assumed: the instruction's rounding, the order
  of two boxes entered at the same distance, the result for a ray exactly
  through an edge, and what a child that is not there returns when the ray
  enters its box (here: a miss; fxceless PR #213).

## Without rays: the stand-in (`crates/victory-gpu/src/ambient.rs`)

Without structures every ray misses. The title's program that resolves the
diffuse light of its screen probes (`CS_ScreenProbes_TemporalResolve_*`, list
184 of a frame) then leaves the sky's light outdoors, nothing indoors, and in
blocks of tiles what the probes' memory held. `VICTORY_AMBIENT=<share>` raises
it to an estimate right after that program: the title keeps, for its own screen
traces, the light visible surfaces send out (`CS_CacheScreenSpaceRadiance`,
1280x720, the frame before); its mean in 64x36 cells is gathered at 160x90
points, each cell weighted by the share of the surroundings it covers, as a
directional value; each pixel takes it between the points by depth, with its
normal and a shade in creases. So level and tint follow the hour, the room and
its lamps. What the program left counts up to four times the estimate.

Where it can be put, and the crease shade, are beloooo's (VIctory-Belobug-AMD
06031237, 4f45ab88, cd9f78ce); `VICTORY_AMBIENT=constant:<level>` is that
fork's constant.

| variable | does |
|---|---|
| `VICTORY_AMBIENT=<share>` | the estimate, 1 all of it (unset: the title's own) |
| `VICTORY_AMBIENT=constant:<level>` | the same light everywhere; it follows the sky dome (below) |
| `VICTORY_AMBIENT=sky` | `constant:0.6` |
| `VICTORY_AMBIENT_SKY=<gain>,<least>,<power>` | the constant's level and colour from the title's sky dome (`ps_sky_paraboloid_reflection`, 128x128): `gain * mean^power + least` (0.36,0.05,0.4); `off`: the plain constant (beloooo's 705a2d09, e48eb83e, 4f62c2a5) |
| `VICTORY_AMBIENT_TINT=<r>,<g>,<b>` | the plain constant's colour (1,0.98,0.94) |
| `VICTORY_AMBIENT_SHADE=<strength>,<metres>[,<near>,<tan>]` | the creases (1,0.6,0.1,0.45) |
| `VICTORY_AMBIENT_LEFT=<multiple>` | what the title's resolve left counts up to that multiple of the estimate (4; 0: none of it) |
| `VICTORY_AMBIENT_REFLECT=<part>` | the title's reflections (after `CS_UpdateHistory`) held to that part of the light around (off; beloooo's fork: 0.5; 44dcd437, c3bd5612) |
| `VICTORY_AMBIENT_FILE=<file>` | diagnostics: read twice a second, `level r g b [strength radius near tan [reflect [least]]]`, or `gain least [power] [strength radius near tan]` for the sky's (4ffc4766) |
| `VICTORY_AMBIENT_AIR=<multiple>` | what the air scatters is bounded by a multiple of the light around (off: the brown veil in the day room stays with it, light-14) |

It is off while the builder runs.

## Hits nobody shades: the fallback (`crates/victory-gpu/src/hit_fallback.rs`)

While the builder is off, the title's hit-shading programs
(`CS_RaytracingResolve_*`, per material and pass, about 1,000) are left out:
some 460 indirect dispatches a frame are dropped (and some 80 of the builder's
stages). Their trace programs still report hits and bin those rays by
material, so a ray that hit something keeps what its pixel or probe held
before. On the water: dark blocks where the shore and the boats would be
reflected, changing every frame (`VICTORY_AMBIENT_REFLECT` only turns them
grey; the paired waves are not the cause).

The reflections' chain (`sr_tracing`, from the native code,
`victory shader-info --disasm`): `CS_Tiling_Generate_Water`,
`CS_RayPrePass_Water_SSR`, the ray budget and ray bins, then
`CS_RaytraceVBuffer_RayBinning_ShaderBinning_Mixed_WithFar` traces each ray
(the node test, unrolled traversal, alpha-tested leaves), takes a hit visible
on screen from the screen's light and bins the others by material (two
atomic counters; ray lists of pixels packed `x | y << 16`). `CS_RayMiss`
shades the rays that hit nothing (the sky probe, alpha 0) into the
reflection image at their pixel; each material's resolve would shade its bin
into the same image (a 2-D store at its table's dword 168), found the same
way (bin by group Y, count, offset, pixel). `sr_denoising`
(`CS_SpatialFilter`, `CS_TemporalResolve2_Water`, `CS_BilateralBlur`,
`CS_UpdateHistory`) filter and keep it. The screen probes' traces and the
probe gathers feed other variants of the same resolves (probe buffers, a 3-D
image).

`VICTORY_RT_HIT_FALLBACK` makes those traces report misses: they are
translated to read a host word (`USER_RT_MISS`) that turns every node test
into a miss (a box: no child; a triangle: `bvh::MISS`). Traversal then ends
at its first node and the title's own miss path shades every ray, with the
trace's other outputs (hit distance, bin counters, the denoiser's inputs) as
the title writes them for a miss. The resolves' bins are empty.

| variable | does |
|---|---|
| `VICTORY_RT_HIT_FALLBACK=1` (`reflect`) | the reflection traces (`CS_RaytraceVBuffer_*`) miss (off by default; flippable: `VICTORY_FLIP=rt_hit_fallback`, side B unset is `1`) |
| `VICTORY_RT_HIT_FALLBACK=all` | and the screen probes' traces and the probe gathers |
| `VICTORY_HIT_DROP_LOG=1` | diagnostics builds: each dropped hit-shading or builder program once, with its dispatch (groups, or indirect arguments as the CPU's copy holds them), its views and root views |

Never while hits are shaded (`VICTORY_RT_RESOLVE=1`, `VICTORY_BVH_BUILDER=1`).
What it costs in looks: the sky where a boat or the shore would be
reflected, as everywhere else on the water; hits the trace would have taken
from the screen go too.

## Where to look

- `crates/victory-shader/src/bvh.rs`: the reference for the node test.
- `crates/victory-shader/src/emit/lower.rs`: the lowering of the two
  instructions and of memory by address (`Lower::memory`).
- `crates/victory-shader/src/resource.rs`: address tracking for descriptors
  and raw addresses.
- `crates/victory-gpu/src/pipeline.rs`, `draw.rs`: the builder rule and the
  host side of root views and title memory.
